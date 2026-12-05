//! Turns the people a company research session wrote into rows we can trust.
//!
//! Two things are decided here rather than left to the AI, because it got both wrong in
//! testing: a shared mailbox (membership@, info@) handed to a named person, and a company
//! email pattern that was plainly there but not applied to the people still missing an
//! address.

use super::enrichment::{clean_email, clean_email_source, LeadEnrichment};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// One person from company research, ready to store
#[derive(Debug, Clone, PartialEq)]
pub struct FoundPerson {
    pub first_name: String,
    pub last_name: String,
    pub title: Option<String>,
    pub linkedin_url: Option<String>,
    pub management_level: Option<String>,
    pub year_joined: Option<i64>,
    pub email: Option<String>,
    /// "published" or "pattern"; only set next to an email
    pub email_source: Option<&'static str>,
    pub email_evidence: Option<String>,
}

/// Ways a company builds addresses from a name, as the research prompt names them
pub const PATTERNS: [&str; 12] = [
    "first.last",
    "first_last",
    "firstlast",
    "flast",
    "f.last",
    "first",
    "firstl",
    "last",
    "last.first",
    "first.l",
    "f_last",
    "lastf",
];

/// The front-door mailbox. In a business of one or two people it is the owner's own inbox;
/// anywhere larger, a personal email sent there reaches the wrong reader.
const GENERAL_MAILBOXES: [&str; 14] = [
    "admin",
    "contact",
    "contactus",
    "email",
    "enquiries",
    "general",
    "hello",
    "hi",
    "info",
    "information",
    "inquiries",
    "mail",
    "office",
    "welcome",
];

/// A department's mailbox, which is never one person's address whatever the size
const TEAM_MAILBOXES: [&str; 26] = [
    "admissions",
    "billing",
    "careers",
    "communications",
    "development",
    "donate",
    "donations",
    "events",
    "finance",
    "giving",
    "help",
    "hr",
    "jobs",
    "marketing",
    "media",
    "membership",
    "news",
    "partnerships",
    "press",
    "programs",
    "sales",
    "staff",
    "support",
    "team",
    "training",
    "volunteer",
];

/// Personal mail providers. An address there says nothing about how a company writes its own.
const FREE_MAIL: [&str; 16] = [
    "aol.com",
    "att.net",
    "bellsouth.net",
    "comcast.net",
    "gmail.com",
    "googlemail.com",
    "hotmail.com",
    "icloud.com",
    "live.com",
    "me.com",
    "msn.com",
    "outlook.com",
    "proton.me",
    "protonmail.com",
    "verizon.net",
    "yahoo.com",
];

/// `site_domain` is the company's website domain ("acme.org"), when known. A pattern is only
/// learned from, and only builds, addresses that belong to the company.
pub fn finalize_people(
    people: &[Value],
    enrichment: Option<&LeadEnrichment>,
    site_domain: Option<&str>,
) -> Vec<FoundPerson> {
    let mut found: Vec<FoundPerson> = people.iter().map(read_person).collect();
    drop_shared_mailboxes(&mut found);
    if let Some((pattern, domain, examples)) = company_pattern(&found, enrichment, site_domain) {
        apply_pattern(&mut found, pattern, &domain, &examples);
    }
    found
}

/// "covenanthousega.org" and "covenanthouse.org" are the same organisation; "bigbank.com" on
/// a nonprofit's board page is somebody's day job
fn same_organisation(domain: &str, site: &str) -> bool {
    if domain == site
        || domain.ends_with(&format!(".{site}"))
        || site.ends_with(&format!(".{domain}"))
    {
        return true;
    }
    let name = |d: &str| d.split('.').next().unwrap_or_default().to_string();
    let (a, b) = (name(domain), name(site));
    a.len().min(b.len()) >= 5 && (a.starts_with(&b) || b.starts_with(&a))
}

/// Whether `examples` real addresses at `domain` are enough to build more with `pattern`
fn enough_evidence(pattern: &str, domain: &str, examples: usize, site: Option<&str>) -> bool {
    if FREE_MAIL.contains(&domain) {
        return false;
    }
    // A lone greg@ or smith@ is often the owner's alias rather than the rule
    let needed = if matches!(pattern, "first" | "last") {
        2
    } else {
        1
    };
    if examples < needed {
        return false;
    }
    // Off the company's own domain, one address could be anyone's other job
    site.is_none_or(|site| same_organisation(domain, site)) || examples >= 2
}

fn read_person(p: &Value) -> FoundPerson {
    let text = |key: &str| {
        p.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(String::from)
    };
    let (first_name, last_name) = match (text("firstName"), text("lastName")) {
        (Some(first), last) => (first, last.unwrap_or_default()),
        (None, last) => match text("name") {
            Some(name) => {
                let mut parts = name.split_whitespace();
                let first = parts.next().unwrap_or("Unknown").to_string();
                (first, parts.collect::<Vec<_>>().join(" "))
            }
            None => ("Unknown".to_string(), last.unwrap_or_default()),
        },
    };
    // Research reports an address only as something it saw: the words around it, copied from
    // the page, must contain it. An address it built from a pattern ("pattern", "inferred",
    // "guess") is dropped here; Closer builds those itself from the named examples, so every
    // one is checked against a real colleague's name.
    let email = clean_email(text("email").as_deref())
        .filter(|_| {
            text("emailSource").is_none_or(|s| clean_email_source(Some(&s)) == Some("published"))
        })
        .filter(|email| quoted_in(email, text("emailSnippet").as_deref()));
    let email_source = email.as_ref().map(|_| "published");
    let email_evidence = email.as_ref().and_then(|_| text("emailEvidence"));
    FoundPerson {
        first_name,
        last_name,
        title: text("title"),
        linkedin_url: text("linkedinUrl"),
        management_level: text("managementLevel"),
        year_joined: p.get("yearJoined").and_then(|v| v.as_i64()),
        email,
        email_source,
        email_evidence,
    }
}

fn split_email(email: &str) -> Option<(&str, &str)> {
    email.split_once('@')
}

/// Whether the words research copied from a page contain the address it says it saw there.
/// An address that isn't in its own quote was not read off the page.
pub fn quoted_in(email: &str, snippet: Option<&str>) -> bool {
    snippet.is_some_and(|snippet| snippet.to_lowercase().contains(&email.to_lowercase()))
}

/// An example as research wrote it, "Jane Doe <jane.doe@acme.org>" or a bare address:
/// the name, when given, and the address
fn example_parts(example: &str) -> (Option<&str>, Option<String>) {
    match example.split_once('<') {
        Some((name, rest)) => {
            let name = name.trim().trim_matches('"').trim();
            let email = clean_email(Some(rest.trim_end().trim_end_matches('>')));
            ((!name.is_empty()).then_some(name), email)
        }
        None => (None, clean_email(Some(example))),
    }
}

/// Whether `email` is how `pattern` writes the named person's address. Only the first and
/// last words of the name are used, as most mailboxes do.
fn fits_name(pattern: &str, name: &str, email: &str) -> bool {
    let words: Vec<&str> = name.split_whitespace().collect();
    let (Some(first), Some(last)) = (words.first(), words.last()) else {
        return false;
    };
    let (Some(first), Some(last)) = (simple_name(first), simple_name(last)) else {
        return false;
    };
    let local = split_email(email).map(|(local, _)| local);
    words.len() >= 2 && build_local(pattern, &first, &last).as_deref() == local
}

/// Words that make an address a role's or a desk's rather than a person's, wherever they
/// appear in it: CEO.India@, compliance.officer@, investor.relations@. In testing, research
/// handed exactly these, found in regulatory filings, to the named people holding the role.
const ROLE_WORDS: [&str; 39] = [
    "ceo",
    "cfo",
    "coo",
    "cto",
    "cmo",
    "cio",
    "ciso",
    "chro",
    "chairman",
    "chairperson",
    "compliance",
    "investor",
    "investors",
    "ir",
    "legal",
    "secretarial",
    "secretary",
    "grievance",
    "grievances",
    "nodal",
    "privacy",
    "dpo",
    "gdpr",
    "officer",
    "desk",
    "helpdesk",
    "care",
    "customercare",
    "customerservice",
    "noreply",
    "donotreply",
    "feedback",
    "enquiry",
    "brsr",
    "rta",
    "kmp",
    "shareholder",
    "shareholders",
    "ombudsman",
];

/// Short role names that are also how some people's names are written ("Md." for Mohammed),
/// so they count only as the whole mailbox: md@, cs@
const WHOLE_ROLE_MAILBOXES: [&str; 6] = ["md", "cs", "mdoffice", "csoffice", "mdceo", "ceooffice"];

/// Whether `email` is a shared mailbox rather than one person's own. A department or role
/// mailbox always is; the front door (info@, hello@) is too unless the organisation is
/// `small`, one or two people, where it is often the owner's own inbox.
pub fn is_shared_mailbox(email: &str, small: bool) -> bool {
    let Some((local, _)) = split_email(email) else {
        return false;
    };
    let local = local.to_lowercase();
    let whole = local.replace(['-', '_', '.'], "");
    let whole = whole.as_str();
    // "ceo.india", "compliance.officer", "hr-india", "complianceofficer"
    let words: Vec<&str> = local
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|word| !word.is_empty())
        .collect();
    let role = |word: &str| ROLE_WORDS.contains(&word) || TEAM_MAILBOXES.contains(&word);
    let joined_role = ["complianceofficer", "investorrelations", "companysecretary"]
        .iter()
        .any(|joined| whole.starts_with(joined));
    if role(whole)
        || joined_role
        || WHOLE_ROLE_MAILBOXES.contains(&whole)
        || words.iter().any(|word| role(word))
    {
        return true;
    }
    !small
        && (GENERAL_MAILBOXES.contains(&whole)
            || words.iter().any(|word| GENERAL_MAILBOXES.contains(word)))
}

/// Takes away addresses that aren't the person's own: a department or role mailbox always,
/// and the front-door mailbox or an address given to two people once the list is longer than
/// two (a one or two person business often does run on info@).
fn drop_shared_mailboxes(people: &mut [FoundPerson]) {
    let small = people.len() <= 2;
    let mut uses: HashMap<String, usize> = HashMap::new();
    for email in people.iter().filter_map(|person| person.email.clone()) {
        *uses.entry(email).or_default() += 1;
    }
    for person in people.iter_mut() {
        let Some(email) = person.email.as_deref() else {
            continue;
        };
        let shared = is_shared_mailbox(email, small)
            || (!small && uses.get(email).copied().unwrap_or(0) > 1);
        if shared {
            person.email = None;
            person.email_source = None;
            person.email_evidence = None;
        }
    }
}

/// A name part we can safely build an address from: plain letters only, so "Williams-Neal",
/// "de la Cruz" and "O'Brien" are left alone rather than guessed at, and more than an initial
/// ("Satkeerthi M"), which is how the name was written, not how the mailbox is
fn simple_name(name: &str) -> Option<String> {
    let name = name.trim().trim_end_matches('.').to_lowercase();
    (name.len() >= 2 && name.chars().all(|c| c.is_ascii_lowercase())).then_some(name)
}

fn build_local(pattern: &str, first: &str, last: &str) -> Option<String> {
    let f = first.chars().next()?;
    let l = last.chars().next()?;
    Some(match pattern {
        "first.last" => format!("{first}.{last}"),
        "first_last" => format!("{first}_{last}"),
        "firstlast" => format!("{first}{last}"),
        "flast" => format!("{f}{last}"),
        "f.last" => format!("{f}.{last}"),
        "first" => first.to_string(),
        "firstl" => format!("{first}{l}"),
        "last" => last.to_string(),
        "last.first" => format!("{last}.{first}"),
        "first.l" => format!("{first}.{l}"),
        "f_last" => format!("{f}_{last}"),
        "lastf" => format!("{last}{f}"),
        _ => return None,
    })
}

/// The pattern this person's published address follows, if it follows one
fn pattern_of(person: &FoundPerson) -> Option<(&'static str, String)> {
    if person.email_source != Some("published") {
        return None;
    }
    let (local, domain) = split_email(person.email.as_deref()?)?;
    let first = simple_name(&person.first_name)?;
    let last = simple_name(&person.last_name)?;
    PATTERNS
        .iter()
        .find(|pattern| build_local(pattern, &first, &last).as_deref() == Some(local))
        .map(|pattern| (*pattern, domain.to_string()))
}

/// The company's pattern, its domain and the real addresses that show it. The published
/// addresses in the list decide when they all agree. Otherwise we take the pattern research
/// reported, which it may have seen on people outside the list; an example given with its
/// person's name must be that name written in the pattern. Addresses built from two or more
/// examples are marked "pattern" (likely), from one "guess": a single address is right far
/// less often than two that agree.
pub fn company_pattern(
    people: &[FoundPerson],
    enrichment: Option<&LeadEnrichment>,
    site_domain: Option<&str>,
) -> Option<(&'static str, String, Vec<String>)> {
    let shown: Vec<(&'static str, String, String)> = people
        .iter()
        .filter_map(|person| {
            let (pattern, domain) = pattern_of(person)?;
            Some((pattern, domain, person.email.clone()?))
        })
        .filter(|(_, domain, _)| !FREE_MAIL.contains(&domain.as_str()))
        .collect();
    if let Some((pattern, domain, _)) = shown.first() {
        // The list itself shows two patterns or two domains, so no single one can be applied
        let agree = shown.iter().all(|(p, d, _)| p == pattern && d == domain);
        if !agree || !enough_evidence(pattern, domain, shown.len(), site_domain) {
            return None;
        }
        let examples = shown.iter().map(|(_, _, email)| email.clone()).collect();
        return Some((*pattern, domain.clone(), examples));
    }

    let enrichment = enrichment?;
    let reported = enrichment.email_pattern.as_deref()?.trim().to_lowercase();
    let pattern = PATTERNS.iter().find(|pattern| **pattern == reported)?;
    let examples: Vec<String> = enrichment
        .email_examples
        .iter()
        .flatten()
        .filter_map(|example| match example_parts(example) {
            (Some(name), Some(email)) => fits_name(pattern, name, &email).then_some(email),
            (None, email) => email,
            (Some(_), None) => None,
        })
        .collect();
    let domain = split_email(examples.first()?)?.1.to_string();
    let one_domain = examples
        .iter()
        .all(|example| split_email(example).is_some_and(|(_, d)| d == domain));
    (one_domain && enough_evidence(pattern, &domain, examples.len(), site_domain))
        .then_some((*pattern, domain, examples))
}

/// "pattern" for an address built from two or more real examples, "guess" for one
pub fn pattern_confidence(examples: &[String]) -> &'static str {
    if examples.len() >= 2 {
        "pattern"
    } else {
        "guess"
    }
}

pub fn apply_pattern(people: &mut [FoundPerson], pattern: &str, domain: &str, examples: &[String]) {
    // Two J. Smiths can't both be jsmith@: the second one built is left without an address
    let mut taken: HashSet<String> = people.iter().filter_map(|p| p.email.clone()).collect();
    for person in people.iter_mut().filter(|person| person.email.is_none()) {
        let (Some(first), Some(last)) = (
            simple_name(&person.first_name),
            simple_name(&person.last_name),
        ) else {
            continue;
        };
        let Some(local) = build_local(pattern, &first, &last) else {
            continue;
        };
        let address = format!("{local}@{domain}");
        if !taken.insert(address.clone()) {
            continue;
        }
        person.email = Some(address);
        person.email_source = Some(pattern_confidence(examples));
        person.email_evidence = Some(examples.join(", "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn emails(people: &[FoundPerson]) -> Vec<Option<&str>> {
        people.iter().map(|p| p.email.as_deref()).collect()
    }

    #[test]
    fn applies_a_pattern_two_published_addresses_agree_on() {
        // What research returned for a real legal-aid nonprofit: three flast@ addresses
        // published, the two most senior people left without one
        let people = [
            json!({"firstName": "Michael", "lastName": "Lucas", "title": "Executive Director"}),
            json!({"firstName": "Crystal", "lastName": "Redd"}),
            json!({"firstName": "Kizzy", "lastName": "Lewis", "email": "klewis@avlf.org", "emailSnippet": "Contact: klewis@avlf.org", "emailSource": "published", "emailEvidence": "staff page"}),
            json!({"firstName": "Libby", "lastName": "Rother", "email": "lrother@avlf.org", "emailSnippet": "Contact: lrother@avlf.org", "emailSource": "published"}),
        ];
        let found = finalize_people(&people, None, None);
        assert_eq!(
            emails(&found),
            [
                Some("mlucas@avlf.org"),
                Some("credd@avlf.org"),
                Some("klewis@avlf.org"),
                Some("lrother@avlf.org")
            ]
        );
        assert_eq!(found[0].email_source, Some("pattern"));
        assert_eq!(
            found[0].email_evidence.as_deref(),
            Some("klewis@avlf.org, lrother@avlf.org")
        );
        assert_eq!(found[2].email_source, Some("published"));
        assert_eq!(found[2].email_evidence.as_deref(), Some("staff page"));
    }

    #[test]
    fn one_published_address_is_enough_but_two_that_disagree_prove_nothing() {
        let one = [
            json!({"firstName": "Nicki", "lastName": "Brown", "email": "nbrown@hoa.org", "emailSnippet": "Contact: nbrown@hoa.org", "emailSource": "published"}),
            json!({"firstName": "Naomi", "lastName": "Green"}),
            // Built by research from a pattern: no evidence of one, and Closer builds it again
            json!({"firstName": "Bo", "lastName": "Li", "email": "bo.li@hoa.org", "emailSource": "pattern"}),
        ];
        let found = finalize_people(&one, None, None);
        assert_eq!(found[1].email.as_deref(), Some("ngreen@hoa.org"));
        // One example is a guess; two that agree make it likely
        assert_eq!(found[1].email_source, Some("guess"));
        assert_eq!(found[2].email.as_deref(), Some("bli@hoa.org"));

        let mixed = [
            json!({"firstName": "Greg", "lastName": "Levine", "email": "greg@trees.org", "emailSnippet": "Contact: greg@trees.org", "emailSource": "published"}),
            json!({"firstName": "Suzie", "lastName": "Sloan", "email": "ssloan@trees.org", "emailSnippet": "Contact: ssloan@trees.org", "emailSource": "published"}),
            json!({"firstName": "Ann", "lastName": "Poe"}),
        ];
        // Even a reported pattern loses to a list that visibly uses two
        let reported = LeadEnrichment {
            email_pattern: Some("first".into()),
            email_examples: Some(vec!["greg@trees.org".into()]),
            ..Default::default()
        };
        assert_eq!(
            emails(&finalize_people(&mixed, Some(&reported), None))[2],
            None
        );
    }

    #[test]
    fn uses_the_pattern_research_reported_with_its_examples() {
        let people = [
            json!({"firstName": "Naomi", "lastName": "Green"}),
            json!({"firstName": "Jim", "lastName": "Williams-Neal"}),
            json!({"firstName": "Ann", "lastName": "Poe"}),
        ];
        let reported = LeadEnrichment {
            email_pattern: Some(" First.Last ".into()),
            email_examples: Some(vec!["Bob.Lee@hoa.org".into(), "not an email".into()]),
            ..Default::default()
        };
        let found = finalize_people(&people, Some(&reported), None);
        assert_eq!(found[0].email.as_deref(), Some("naomi.green@hoa.org"));
        assert_eq!(found[0].email_evidence.as_deref(), Some("bob.lee@hoa.org"));
        // A double-barrelled surname could be written several ways, so it isn't guessed
        assert_eq!(found[1].email, None);

        // No examples, an unknown pattern, or examples from two domains: nothing is applied
        for bad in [
            LeadEnrichment {
                email_pattern: Some("first.last".into()),
                ..Default::default()
            },
            LeadEnrichment {
                email_pattern: Some("initials".into()),
                email_examples: Some(vec!["bl@hoa.org".into()]),
                ..Default::default()
            },
            LeadEnrichment {
                email_pattern: Some("first.last".into()),
                email_examples: Some(vec!["bob.lee@hoa.org".into(), "al.ray@other.org".into()]),
                ..Default::default()
            },
        ] {
            assert_eq!(finalize_people(&people, Some(&bad), None)[0].email, None);
        }
    }

    #[test]
    fn a_team_mailbox_is_nobodys_address_in_a_larger_organisation() {
        let people = [
            json!({"firstName": "Karen", "lastName": "Beavor", "email": "info@gcn.org", "emailSnippet": "Contact: info@gcn.org", "emailSource": "published"}),
            json!({"firstName": "Reggie", "lastName": "Seay", "email": "membership@gcn.org", "emailSnippet": "Contact: membership@gcn.org", "emailSource": "published"}),
            json!({"firstName": "Al", "lastName": "Ray", "email": "shared@gcn.org", "emailSnippet": "Contact: shared@gcn.org", "emailSource": "published"}),
            json!({"firstName": "Bo", "lastName": "Li", "email": "shared@gcn.org", "emailSnippet": "Contact: shared@gcn.org", "emailSource": "published"}),
            json!({"firstName": "Cy", "lastName": "Orr", "email": "cyrus.o@gcn.org", "emailSnippet": "Contact: cyrus.o@gcn.org", "emailSource": "published"}),
        ];
        let found = finalize_people(&people, None, None);
        assert_eq!(
            emails(&found),
            [None, None, None, None, Some("cyrus.o@gcn.org")]
        );
        assert_eq!(found[0].email_source, None);

        // A department mailbox is nobody's own even when only two people were listed, which
        // is what research returned for a real association
        let two = [
            json!({"firstName": "Karen", "lastName": "Beavor"}),
            json!({"firstName": "Reggie", "lastName": "Seay", "email": "membership@gcn.org", "emailSnippet": "Contact: membership@gcn.org", "emailSource": "published"}),
        ];
        assert_eq!(emails(&finalize_people(&two, None, None)), [None, None]);

        // A one or two person business often does run on info@, and info@ shows no pattern
        let small = [
            json!({"firstName": "Dee", "lastName": "Fox", "email": "info@deefox.com", "emailSnippet": "Contact: info@deefox.com", "emailSource": "published"}),
        ];
        assert_eq!(
            emails(&finalize_people(&small, None, None)),
            [Some("info@deefox.com")]
        );
    }

    #[test]
    fn a_pattern_is_only_learned_from_the_companys_own_addresses() {
        let board = |email: &str| {
            [
                json!({"firstName": "John", "lastName": "Smith", "email": email, "emailSnippet": email, "emailSource": "published"}),
                json!({"firstName": "Ann", "lastName": "Poe"}),
                json!({"firstName": "Bo", "lastName": "Li"}),
            ]
        };
        let second = |people: &[Value], site| finalize_people(people, None, site)[1].email.clone();
        // A personal mailbox or somebody's day job proves nothing about the nonprofit
        assert_eq!(second(&board("jsmith@gmail.com"), Some("acme.org")), None);
        assert_eq!(second(&board("jsmith@gmail.com"), None), None);
        assert_eq!(second(&board("jsmith@bigbank.com"), Some("acme.org")), None);
        // Its own domain does, and so does the parent's (covenanthousega.org writes from
        // covenanthouse.org) or a subdomain's
        assert_eq!(
            second(&board("jsmith@acme.org"), Some("acme.org")).as_deref(),
            Some("apoe@acme.org")
        );
        assert_eq!(
            second(
                &board("jsmith@covenanthouse.org"),
                Some("covenanthousega.org")
            )
            .as_deref(),
            Some("apoe@covenanthouse.org")
        );
        assert_eq!(
            second(&board("jsmith@mail.acme.org"), Some("acme.org")).as_deref(),
            Some("apoe@mail.acme.org")
        );

        // A lone first-name address is often the owner's alias: it takes two
        assert_eq!(second(&board("john@acme.org"), Some("acme.org")), None);
        let two_first = [
            json!({"firstName": "John", "lastName": "Smith", "email": "john@acme.org", "emailSnippet": "Contact: john@acme.org", "emailSource": "published"}),
            json!({"firstName": "Ann", "lastName": "Poe"}),
            json!({"firstName": "Bo", "lastName": "Li", "email": "bo@acme.org", "emailSnippet": "Contact: bo@acme.org", "emailSource": "published"}),
        ];
        assert_eq!(
            second(&two_first, Some("acme.org")).as_deref(),
            Some("ann@acme.org")
        );
    }

    #[test]
    fn a_built_address_is_never_given_to_two_people() {
        let people = [
            json!({"firstName": "Jane", "lastName": "Smith", "email": "jsmith@acme.org", "emailSnippet": "Contact: jsmith@acme.org", "emailSource": "published"}),
            json!({"firstName": "John", "lastName": "Smith"}),
            json!({"firstName": "Amy", "lastName": "Poe"}),
            json!({"firstName": "Al", "lastName": "Poe"}),
        ];
        let found = finalize_people(&people, None, Some("acme.org"));
        assert_eq!(
            emails(&found),
            [Some("jsmith@acme.org"), None, Some("apoe@acme.org"), None]
        );
    }

    #[test]
    fn reads_names_and_tidies_what_research_wrote() {
        let people = [
            json!({"name": "Mary Ann Smith", "email": "Mary@X.org", "emailSnippet": "Contact: Mary@X.org", "emailSource": "guess", "emailEvidence": " page "}),
            json!({"firstName": " Al ", "title": " ", "email": "Not found", "emailSnippet": "Contact: Not found", "emailSource": "published"}),
        ];
        let found = finalize_people(&people, None, None);
        assert_eq!(found[0].first_name, "Mary");
        assert_eq!(found[0].last_name, "Ann Smith");
        // Anything research says it didn't see published is not taken
        assert_eq!(found[0].email, None);
        assert_eq!(found[0].email_source, None);
        assert_eq!(found[1].first_name, "Al");
        assert_eq!(found[1].last_name, "");
        assert_eq!(found[1].title, None);
        assert_eq!(
            (found[1].email.clone(), found[1].email_source),
            (None, None)
        );
    }

    #[test]
    fn role_and_desk_mailboxes_are_never_a_persons() {
        // All handed to named people by research in testing, from regulatory filings
        for email in [
            "CEO.India@airtel.com",
            "cfo.india@airtel.com",
            "compliance.officer@bharti.in",
            "complianceofficer@pbfintech.in",
            "investor.relations@pbfintech.in",
            "hr-india@acme.com",
            "press@acme.com",
            "md@acme.co.in",
            "cs@acme.co.in",
            "brsr@acme.co.in",
            "rta.helpdesk@acme.co.in",
        ] {
            assert!(is_shared_mailbox(email, false), "{email}");
            assert!(is_shared_mailbox(email, true), "{email}");
        }
        for email in [
            "gopal.vittal@airtel.com",
            "alok1.shukla@airtel.com",
            "yashish@policybazaar.com",
            "s.chopra@airtel.in",
            "md.rahman@acme.com",
        ] {
            assert!(!is_shared_mailbox(email, false), "{email}");
        }
        // A bare initial for a surname is not something to build an address from
        let initial = [
            json!({"firstName": "Gopal", "lastName": "Vittal", "email": "gopal.vittal@airtel.com", "emailSnippet": "Contact: gopal.vittal@airtel.com", "emailSource": "published"}),
            json!({"firstName": "Satkeerthi", "lastName": "M"}),
        ];
        assert_eq!(emails(&finalize_people(&initial, None, None))[1], None);

        // The front door is the owner's own inbox only in a tiny organisation
        assert!(is_shared_mailbox("info@acme.com", false));
        assert!(is_shared_mailbox("info.india@acme.com", false));
        assert!(!is_shared_mailbox("info@acme.com", true));

        let people = [
            json!({"firstName": "Akhil", "lastName": "Garg", "email": "CFO.India@airtel.com", "emailSnippet": "Contact: CFO.India@airtel.com", "emailSource": "published"}),
            json!({"firstName": "Gopal", "lastName": "Vittal", "email": "gopal.vittal@airtel.com", "emailSnippet": "Contact: gopal.vittal@airtel.com", "emailSource": "published"}),
            json!({"firstName": "Sunil", "lastName": "Mittal"}),
        ];
        let found = finalize_people(&people, None, Some("airtel.in"));
        assert_eq!(
            emails(&found),
            [
                Some("akhil.garg@airtel.com"),
                Some("gopal.vittal@airtel.com"),
                Some("sunil.mittal@airtel.com")
            ]
        );
        assert_eq!(found[0].email_source, Some("guess"));
    }

    #[test]
    fn an_address_must_be_in_the_text_quoted_for_it() {
        let people = [
            json!({"firstName": "Jane", "lastName": "Doe", "email": "jane.doe@acme.org", "emailSnippet": "Press: Jane Doe, JANE.DOE@acme.org"}),
            json!({"firstName": "Raj", "lastName": "Rao", "email": "raj.rao@acme.org", "emailSnippet": "Raj Rao, Head of Sales"}),
            json!({"firstName": "Li", "lastName": "Wu", "email": "li.wu@acme.org"}),
        ];
        let found = finalize_people(&people, None, None);
        assert_eq!(found[0].email.as_deref(), Some("jane.doe@acme.org"));
        assert_eq!(found[0].email_source, Some("published"));
        // Raj's address isn't in his quote, Li has none: both get Jane's pattern, as a guess
        assert_eq!(found[1].email.as_deref(), Some("raj.rao@acme.org"));
        assert_eq!(found[1].email_source, Some("guess"));
        assert_eq!(found[2].email.as_deref(), Some("li.wu@acme.org"));
    }

    #[test]
    fn named_examples_must_be_their_names_written_in_the_pattern() {
        let people = [json!({"firstName": "Ann", "lastName": "Poe"})];
        let reported = |examples: Vec<&str>| LeadEnrichment {
            email_pattern: Some("first.last".into()),
            email_examples: Some(examples.into_iter().map(String::from).collect()),
            ..Default::default()
        };
        let built = |e: LeadEnrichment| {
            let found = finalize_people(&people, Some(&e), None);
            (found[0].email.clone(), found[0].email_source)
        };
        // Two that fit their names: likely
        assert_eq!(
            built(reported(vec![
                "Nicole Cassis <nicole.cassis@newfold.com>",
                "Anamika Dey <anamika.dey@newfold.com>"
            ])),
            (Some("ann.poe@newfold.com".into()), Some("pattern"))
        );
        // A role mailbox or someone else's address doesn't show first.last
        assert_eq!(
            built(reported(vec!["Shashwat Sharma <ceo.india@newfold.com>"])),
            (None, None)
        );
        // The new patterns
        assert_eq!(
            build_local("last.first", "ann", "poe").as_deref(),
            Some("poe.ann")
        );
        assert_eq!(build_local("lastf", "ann", "poe").as_deref(), Some("poea"));
    }
}
