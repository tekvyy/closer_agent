use crate::db::{self, DbState};
use crate::events::{emit_lead_updated, emit_person_updated};
use crate::jobs::{EntityContext, EntityType, JobMetadata, JobQueue, JobType, StreamEvent};
use crate::prompts::get_default_prompt;
use std::fs;
use std::path::PathBuf;
use tauri::{ipc::Channel, AppHandle, Manager, State};

// ============================================================================
// Research Commands
// ============================================================================

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResearchResult {
    pub job_id: String,
    pub status: String,
}

#[tauri::command]
pub async fn start_research(
    app: AppHandle,
    lead_id: i64,
    custom_prompt: Option<String>,
    on_event: Channel<StreamEvent>,
) -> Result<ResearchResult, String> {
    queue_company_research(app, lead_id, custom_prompt, on_event, false).await
}

/// Research a company and find its key people
pub async fn queue_company_research(
    app: AppHandle,
    lead_id: i64,
    custom_prompt: Option<String>,
    on_event: Channel<StreamEvent>,
    background: bool,
) -> Result<ResearchResult, String> {
    let state = app.state::<DbState>();
    let queue = app.state::<JobQueue>();
    // Check for existing active job and cancel it if found
    let existing_job_id = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        db::get_active_job_for_entity(&conn, lead_id, "company_research")
            .map_err(|e| e.to_string())?
            .map(|job| job.id)
    };
    if let Some(job_id) = existing_job_id {
        // Autopilot never interrupts work already under way for this entity
        if background {
            return Ok(ResearchResult {
                job_id,
                status: "already_running".to_string(),
            });
        }
        eprintln!(
            "[research] Cancelling existing job {} for lead {}",
            job_id, lead_id
        );
        let _ = queue.replace_job(&job_id).await;
    }

    // Get lead
    let lead = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        db::get_lead(&conn, lead_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Lead not found".to_string())?
    };

    // Update status to in_progress
    {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE leads SET research_status = 'in_progress' WHERE id = ?1",
            rusqlite::params![lead_id],
        )
        .map_err(|e| e.to_string())?;
    }

    // Emit event so frontend updates immediately
    emit_lead_updated(&app, lead_id);

    // What we sell decides who is worth contacting
    let company_overview = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        db::get_prompt_by_type(&conn, "company_overview").map_err(|e| e.to_string())?
    };

    // Set up output directory
    let data_dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."));
    let output_dir = data_dir.join("research");
    fs::create_dir_all(&output_dir).ok();

    let company_slug = lead
        .company_name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect::<String>();
    let lead_dir = output_dir.join(format!("company_{}_{}", lead_id, company_slug));
    fs::create_dir_all(&lead_dir).ok();

    let profile_path = lead_dir.join("company_profile.md");
    let people_path = lead_dir.join("people.json");
    let enrichment_path = lead_dir.join("enrichment.json");

    // Build prompt with file paths
    let full_prompt = build_research_prompt(
        custom_prompt.as_deref(),
        &lead,
        &profile_path,
        &people_path,
        &enrichment_path,
        company_overview.as_ref().map(|p| p.content.as_str()),
    );

    // Send initial event (job_id is "pending" as actual job hasn't been created yet)
    let _ = on_event.send(StreamEvent {
        job_id: "pending".to_string(),
        event_type: "info".to_string(),
        content: format!("Starting research for {}...", lead.company_name),
        timestamp: chrono::Utc::now().timestamp_millis(),
    });

    // Start job with callback
    let working_dir = std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".to_string());

    let metadata = JobMetadata {
        job_type: JobType::CompanyResearch,
        entity_id: lead_id,
        primary_output_path: profile_path,
        secondary_output_path: Some(people_path),
        enrichment_output_path: Some(enrichment_path),
        background,
    };

    // Clone the app handle for the callback
    let entity_label = lead.company_name.clone();

    // Create entity context for status rollback on early failure
    let entity_context = EntityContext {
        entity_type: EntityType::Lead,
        entity_id: lead_id,
        rollback_status: "pending".to_string(),
    };

    // Note: CompletionHandler in queue.rs handles all database updates and file cleanup
    // The callback is now just for any additional custom logic
    let job_id = queue
        .start_job_with_callback(
            app.app_handle().clone(),
            full_prompt,
            working_dir,
            on_event.clone(),
            metadata,
            entity_label,
            Some(entity_context),
            move |_meta, _output, _success| {
                // CompletionHandler handles all completion logic
            },
        )
        .await?;

    Ok(ResearchResult {
        job_id,
        status: "started".to_string(),
    })
}

#[tauri::command]
pub async fn start_person_research(
    app: AppHandle,
    person_id: i64,
    custom_prompt: Option<String>,
    on_event: Channel<StreamEvent>,
) -> Result<ResearchResult, String> {
    queue_person_research(app, person_id, custom_prompt, on_event, false).await
}

pub async fn queue_person_research(
    app: AppHandle,
    person_id: i64,
    custom_prompt: Option<String>,
    on_event: Channel<StreamEvent>,
    background: bool,
) -> Result<ResearchResult, String> {
    let state = app.state::<DbState>();
    let queue = app.state::<JobQueue>();
    // Check for existing active job and cancel it if found
    let existing_job_id = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        db::get_active_job_for_entity(&conn, person_id, "person_research")
            .map_err(|e| e.to_string())?
            .map(|job| job.id)
    };
    if let Some(job_id) = existing_job_id {
        // Autopilot never interrupts work already under way for this entity
        if background {
            return Ok(ResearchResult {
                job_id,
                status: "already_running".to_string(),
            });
        }
        eprintln!(
            "[research] Cancelling existing job {} for person {}",
            job_id, person_id
        );
        let _ = queue.replace_job(&job_id).await;
    }

    // Get person and optionally lead
    let (person, lead) = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        let p = db::get_person_raw(&conn, person_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Person not found".to_string())?;
        let l = if let Some(lead_id) = p.lead_id {
            db::get_lead(&conn, lead_id).map_err(|e| e.to_string())?
        } else {
            None
        };
        (p, l)
    };

    // Person research only looks for an email, so there's nothing to do when we have one
    if custom_prompt.is_none() && has_email(&person) && !has_built_email(&person) {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE people SET research_status = 'completed',
                    researched_at = COALESCE(researched_at, ?1),
                    person_profile = COALESCE(NULLIF(TRIM(person_profile), ''), ?3)
             WHERE id = ?2",
            rusqlite::params![
                chrono::Utc::now().timestamp(),
                person_id,
                format!(
                    "## Email\n\n{}\n\nAlready on file, so no search was needed.\n",
                    person.email.as_deref().unwrap_or_default().trim()
                )
            ],
        )
        .map_err(|e| e.to_string())?;
        drop(conn);
        emit_person_updated(&app, person_id, person.lead_id);
        return Ok(ResearchResult {
            job_id: String::new(),
            status: "skipped".to_string(),
        });
    }

    // Update status to in_progress
    {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE people SET research_status = 'in_progress' WHERE id = ?1",
            rusqlite::params![person_id],
        )
        .map_err(|e| e.to_string())?;
    }

    // Emit event so frontend updates immediately
    emit_person_updated(&app, person_id, person.lead_id);

    let (company_overview, known_addresses) = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        let overview =
            db::get_prompt_by_type(&conn, "company_overview").map_err(|e| e.to_string())?;
        let known = match person.lead_id {
            Some(lead_id) => {
                let pattern =
                    db::get_lead_email_pattern(&conn, lead_id).map_err(|e| e.to_string())?;
                let colleagues = db::published_colleague_emails(&conn, lead_id, person_id)
                    .map_err(|e| e.to_string())?;
                known_addresses_section(pattern.as_ref(), &colleagues)
            }
            None => None,
        };
        (overview, known)
    };

    // Set up output directory
    let data_dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."));
    let output_dir = data_dir.join("research");
    fs::create_dir_all(&output_dir).ok();

    let person_slug = format!("{}_{}", person.first_name, person.last_name)
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect::<String>();
    let person_dir = output_dir.join(format!("person_{}_{}", person_id, person_slug));
    fs::create_dir_all(&person_dir).ok();

    let profile_path = person_dir.join("person_profile.md");
    let enrichment_path = person_dir.join("enrichment.json");

    // Build prompt with file path
    let full_prompt = build_person_research_prompt(
        custom_prompt.as_deref(),
        &person,
        lead.as_ref(),
        known_addresses.as_deref(),
        &profile_path,
        &enrichment_path,
        company_overview.as_ref().map(|p| p.content.as_str()),
    );

    let full_name = format!("{} {}", person.first_name, person.last_name);

    // Send initial event (job_id is "pending" as actual job hasn't been created yet)
    let _ = on_event.send(StreamEvent {
        job_id: "pending".to_string(),
        event_type: "info".to_string(),
        content: format!("Looking for {}'s email...", full_name),
        timestamp: chrono::Utc::now().timestamp_millis(),
    });

    // Start job with callback
    let working_dir = std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".to_string());

    let metadata = JobMetadata {
        job_type: JobType::PersonResearch,
        entity_id: person_id,
        primary_output_path: profile_path,
        secondary_output_path: None,
        enrichment_output_path: Some(enrichment_path),
        background,
    };

    let entity_label = full_name.clone();

    // Create entity context for status rollback on early failure
    let entity_context = EntityContext {
        entity_type: EntityType::Person,
        entity_id: person_id,
        rollback_status: "pending".to_string(),
    };

    // Note: CompletionHandler in queue.rs handles all database updates and file cleanup
    let job_id = queue
        .start_job_with_callback(
            app.app_handle().clone(),
            full_prompt,
            working_dir,
            on_event.clone(),
            metadata,
            entity_label,
            Some(entity_context),
            move |_meta, _output, _success| {
                // CompletionHandler handles all completion logic
            },
        )
        .await?;

    Ok(ResearchResult {
        job_id,
        status: "started".to_string(),
    })
}

#[tauri::command]
pub async fn kill_job(
    queue: State<'_, JobQueue>,
    db_state: State<'_, crate::db::DbState>,
    app: AppHandle,
    job_id: String,
) -> Result<(), String> {
    // Try in-memory cancellation first
    match queue.kill_job(&job_id).await {
        Ok(()) => Ok(()),
        Err(_) => {
            // Job not in active_jobs — it may be a stuck/orphaned job.
            // Try to kill the process by PID from the database, then mark it cancelled.
            eprintln!(
                "[kill_job] job_id={} not in active_jobs, attempting DB cleanup",
                job_id
            );
            let conn = db_state.conn.lock().map_err(|e| e.to_string())?;
            if let Ok(Some(job)) = crate::db::get_job(&conn, &job_id) {
                // Kill the process if we have a PID and it's still "running"
                if let Some(pid) = job.pid {
                    #[cfg(unix)]
                    {
                        use nix::sys::signal::{kill, Signal};
                        use nix::unistd::Pid;
                        let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM);
                    }
                    #[cfg(windows)]
                    crate::cli_tools::kill_process_tree(pid as u32);
                }
                // Update DB status to cancelled
                let _ = crate::db::update_job_status(
                    &conn,
                    &job_id,
                    "cancelled",
                    None,
                    Some("Force-cancelled stuck job"),
                );
                // Reset entity status based on job type
                let rollback_status = "pending";
                match job.job_type.as_str() {
                    "company_research" | "scoring" | "lead_finder" => {
                        let _ = conn.execute(
                            "UPDATE leads SET research_status = ?1 WHERE id = ?2",
                            rusqlite::params![rollback_status, job.entity_id],
                        );
                        crate::events::emit_lead_updated(&app, job.entity_id);
                    }
                    "person_research" | "conversation" => {
                        let _ = conn.execute(
                            "UPDATE people SET research_status = ?1 WHERE id = ?2",
                            rusqlite::params![rollback_status, job.entity_id],
                        );
                        if let Ok(Some(person)) = crate::db::get_person_raw(&conn, job.entity_id) {
                            crate::events::emit_person_updated(&app, job.entity_id, person.lead_id);
                        }
                    }
                    _ => {}
                }
                crate::events::emit_job_status_changed(&app, job_id, "cancelled".to_string(), None);
                return Ok(());
            }
            Err("Job not found".to_string())
        }
    }
}

#[tauri::command]
pub async fn get_active_jobs(queue: State<'_, JobQueue>) -> Result<Vec<String>, String> {
    Ok(queue.get_active_jobs().await)
}

// ============================================================================
// Prompt Builders
// ============================================================================

/// The whole of company research: who to contact and their emails, in one session. Each
/// company used to cost a long profile plus two more sessions per person; the company's
/// email pattern is the same for everyone there, so it is found once, here.
const CONTACTS_TASK: &str = r#"# Task: find who to contact at this organisation, and their email addresses

The result we need is a short list of real people at this organisation with an email address
for each. Keep the work small: read the organisation's own website first, search only for what
the website doesn't give you, and stop as soon as the output files can be written. Do not write
a long report."#;

const CONTACTS_STEPS: &str = r#"
## Step 1: people

Find the 3-6 people who would decide on or champion buying what we offer (see About us, if
given): the founder, owner, CEO or executive director for a small organisation, and the
relevant department heads for a larger one. Use the website's team, staff, leadership, about
and board pages first. Only include people you found evidence for who still work there.

## Step 2: emails

1. While on the website, note every email address published at the organisation's domain
   (team, staff, contact, press and footer pages, and linked PDFs).
2. Run one web search for the domain in quotes with filetype:pdf (for example "company.org"
   filetype:pdf; search engines ignore the "@" sign) to see more published addresses. For an
   Indian listed company, its annual report, BRSR report and key managerial personnel contact
   filing; for a US public company, SEC EDGAR full-text search and press release media
   contacts. An email-format site's "first.last 85%" and a PR agency's address are not
   evidence of the pattern.
3. From the addresses of real named people, work out the organisation's email pattern
   (for example jane.doe@, jdoe@ or jane@) and report it with those people's names and
   addresses (emailPattern and emailExamples below). Two examples that agree are much better
   than one.
4. For each person from step 1: give their address only if you saw it published, with the
   words around it copied exactly from the page (emailSnippet). Do not build anyone's address
   from the pattern yourself: Closer does that from the examples you report. If you have no
   pattern yet, run at most one search for that person's name with the domain.
5. A shared mailbox (info@, hello@, contact@, membership@ and the like) is not a person's
   address: never give it as someone's email. Nor is a role's mailbox that a filing lists next
   to a name (CEO.India@, cfo@, md@, cs@, compliance.officer@, investor.relations@). The one
   exception is an organisation of one or two people, where the contact address on their own
   website counts as the owner's.
6. Never invent an address. No email is better than a wrong one."#;

const PEOPLE_JSON_SCHEMA: &str = r#"
An array of objects (an empty array if you found nobody reliable):
- firstName (string)
- lastName (string)
- title (string)
- email (string, optional): only an address you saw published for this person
- emailSnippet (string, required with email): up to 300 characters copied exactly from the
  page or search result, containing the address
- emailEvidence (string, required with email): the URL where you saw it
- linkedinUrl (string, optional, only if you came across it)
- managementLevel (string, optional): one of C-Level, VP, Director, Manager, IC"#;

const LEAD_ENRICHMENT_SCHEMA: &str = r#"Only the fields you found reliable data for:
```json
{
  "website": "https://company.com",
  "industry": "Technology",
  "subIndustry": "Enterprise Software",
  "employees": 500,
  "employeeRange": "201-500",
  "companyLinkedinUrl": "https://linkedin.com/company/...",
  "city": "San Francisco",
  "state": "California",
  "country": "United States",
  "emailPattern": "first.last",
  "emailExamples": [
    {"name": "Jane Doe", "email": "jane.doe@company.com"},
    {"name": "Sam Lee", "email": "sam.lee@company.com"}
  ]
}
```
emailPattern is how the organisation builds addresses from names, one of: first.last, first_last,
firstlast, flast, f.last, first, firstl, last, last.first, first.l, f_last, lastf. Give it only
with emailExamples: the names and real published addresses of people at the organisation
(anyone there, not only the people above) that show it. Leave both out if you saw no personal
address or the addresses don't share one pattern."#;

const COMPANY_SUMMARY: &str = "At most 120 words: what the organisation does, who it serves, its size and location, the \
email pattern you found (or that no personal address was published), and its general contact address.";

/// Person research: one person's email, for people company research found no address for
const FIND_EMAIL_TASK: &str = r#"# Task: find this person's email address

The only result we need is this person's work email address. Keep the work small: use at most
eight searches or page visits, and stop as soon as you have the address. Do not write a profile.

1. Look for it published. Search engines ignore the "@" sign, so search their name with the
   domain in quotes (for example "Jane Doe" "company.com"), and once more with filetype:pdf.
   Read search result snippets before opening pages: they often show the address already. Open
   a page only when the snippet is cut off or doesn't make clear whose address it is; when a
   page won't load, try another copy of the same document. The best sources by company type:
   - Indian listed company: annual report, BRSR report, AGM notice and the stock exchange
     filing of key managerial personnel's contact details (snippets and the company's own
     copy work when NSE/BSE pages won't load)
   - US public company: SEC EDGAR full-text search (efts.sec.gov/LATEST/search-index?q=)
     for the domain, and press releases (the media contact at the end)
   - Engineers: a GitHub commit of theirs, with .patch added to its URL, shows the author's
     address on the "From:" line (not a users.noreply.github.com one)
   Their own website, speaker and author pages, and the company's team, contact and press
   pages count too.
2. Whether or not you find theirs, note the company's email pattern. When "Addresses already
   found at this company" are listed below, the pattern is known: don't search for more
   examples. Otherwise look for other real people's addresses published at the same domain
   (press release media contacts, filings, event and university PDFs, the searches above) and
   report the pattern with those people's names and addresses. Two examples that agree are much
   better than one. Not evidence of the pattern: an email-format site (RocketReach, LeadIQ,
   Hunter, ContactOut) saying "first.last 85%", a PR agency's contact at its own domain, and
   addresses at another company's domain. Big companies often have more than one domain
   (airtel.com and airtel.in, a group or brand domain): use the one the examples are at.
3. Do not build this person's address from the pattern yourself. Closer builds it from the
   examples you report and checks them against their names.
4. A mailbox for a role or a team is not this person's address, even when a filing lists it
   next to their name: CEO.India@, cfo@, md@, cs@, compliance.officer@, investor.relations@,
   ir@, info@, press@. For a business of one or two people, the contact address on their own
   website counts as the owner's (info@ or hello@ included).
5. Never invent an address. "Not found" is better than a wrong address."#;

const PERSON_ENRICHMENT_SCHEMA: &str = r#"```json
{
  "email": "jane.doe@company.com",
  "emailSnippet": "Media contact: Jane Doe, jane.doe@company.com, +1 555 0100",
  "emailEvidence": "https://company.com/news/2026-launch",
  "emailPattern": "first.last",
  "emailExamples": [{"name": "Sam Lee", "email": "sam.lee@company.com"}]
}
```
Give email only for an address you saw published for this person, with emailSnippet: up to 300
characters copied exactly from the page or search result, containing the address, and
emailEvidence: its URL. Give emailPattern whenever you found the company's pattern, one of:
first.last, first_last, firstlast, flast, f.last, first, firstl, last, last.first, first.l,
f_last, lastf, with emailExamples: the names and real published addresses of other people there
that show it. You may also add "title" and "linkedinUrl" if you came across them and they were
missing above. Write {} if you found nothing."#;

const PERSON_EMAIL_NOTE: &str = "Start with an \"## Email\" heading, then the address (or \"Not found\"), then one line on how \
you know it: \"Published\" with the page where you saw it. If not found, give the company's pattern \
and its examples if you found it, and list what you searched. Nothing else.";

fn has_email(person: &db::Person) -> bool {
    person
        .email
        .as_deref()
        .is_some_and(|email| !email.trim().is_empty())
}

/// An email worked out from the company's pattern rather than seen: a search can still find
/// the person's real address, which replaces it
fn has_built_email(person: &db::Person) -> bool {
    has_email(person) && matches!(person.email_source.as_deref(), Some("pattern" | "guess"))
}

fn push_about_us(prompt: &mut String, company_overview: Option<&str>) {
    if let Some(overview) = company_overview.filter(|text| !text.trim().is_empty()) {
        prompt.push_str(&format!("# About us\n\n{}\n\n---\n\n", overview.trim()));
    }
}

fn build_research_prompt(
    custom_task: Option<&str>,
    lead: &db::Lead,
    profile_path: &std::path::Path,
    people_path: &std::path::Path,
    enrichment_path: &std::path::Path,
    company_overview: Option<&str>,
) -> String {
    let mut full_prompt = String::new();
    push_about_us(&mut full_prompt, company_overview);

    full_prompt.push_str(custom_task.unwrap_or(CONTACTS_TASK));
    full_prompt.push_str(&format!(
        "\n\n# Company Information\n\nCompany Name: {}\n",
        lead.company_name
    ));

    if let Some(website) = &lead.website {
        full_prompt.push_str(&format!("Website: {}\n", website));
    }
    if let Some(industry) = &lead.industry {
        full_prompt.push_str(&format!("Industry: {}\n", industry));
    }
    if let Some(city) = &lead.city {
        full_prompt.push_str(&format!("City: {}\n", city));
    }
    if let Some(state) = &lead.state {
        full_prompt.push_str(&format!("State: {}\n", state));
    }
    if let Some(country) = &lead.country {
        full_prompt.push_str(&format!("Country: {}\n", country));
    }

    full_prompt.push_str(CONTACTS_STEPS);

    full_prompt.push_str(&format!(
        "\n\n# Output Files\n\nWrite the people JSON to: {}\n{}\n\n\
         Write structured company data as JSON to: {}\n{}\n\n\
         Write the company summary to: {}\n{}\n",
        people_path.display(),
        PEOPLE_JSON_SCHEMA,
        enrichment_path.display(),
        LEAD_ENRICHMENT_SCHEMA,
        profile_path.display(),
        COMPANY_SUMMARY,
    ));

    full_prompt
}

/// What is already known about how a company writes its addresses, for the email search of
/// one more person there: the pattern found before and colleagues' published addresses.
fn known_addresses_section(
    pattern: Option<&(String, Vec<String>)>,
    colleagues: &[(String, String)],
) -> Option<String> {
    if pattern.is_none() && colleagues.is_empty() {
        return None;
    }
    let mut text = String::from("\n# Addresses already found at this company\n\n");
    for (name, email) in colleagues.iter().take(8) {
        text.push_str(&format!("- {name}: {email} (published)\n"));
    }
    if let Some((pattern, examples)) = pattern {
        text.push_str(&format!(
            "\nThe company's email pattern is {pattern}, shown by: {}\n",
            examples.join(", ")
        ));
    }
    text.push_str(
        "\nCloser builds this person's address from the pattern, so only look for their own \
         published address (it is worth more), and stop after three searches if there is none.\n",
    );
    Some(text)
}

fn build_person_research_prompt(
    custom_task: Option<&str>,
    person: &db::Person,
    lead: Option<&db::Lead>,
    known_addresses: Option<&str>,
    profile_path: &std::path::Path,
    enrichment_path: &std::path::Path,
    company_overview: Option<&str>,
) -> String {
    let mut full_prompt = String::new();
    push_about_us(&mut full_prompt, company_overview);

    full_prompt.push_str(custom_task.unwrap_or(FIND_EMAIL_TASK));
    full_prompt.push_str(&format!(
        "\n\n# Person Information\n\nName: {} {}\n",
        person.first_name, person.last_name
    ));

    if let Some(title) = &person.title {
        full_prompt.push_str(&format!("Title: {}\n", title));
    }
    if has_email(person) {
        full_prompt.push_str(&format!(
            "Email on file: {}{}\n",
            person.email.as_deref().unwrap_or_default().trim(),
            if has_built_email(person) {
                " (built from the company's pattern, not seen published: look for their own)"
            } else {
                ""
            }
        ));
    }
    if let Some(linkedin) = &person.linkedin_url {
        full_prompt.push_str(&format!("LinkedIn: {}\n", linkedin));
    }

    if let Some(l) = lead {
        full_prompt.push_str(&format!("Company: {}\n", l.company_name));
        if let Some(website) = &l.website {
            full_prompt.push_str(&format!("Company website: {}\n", website));
        }
    }
    if let Some(known) = known_addresses {
        full_prompt.push_str(known);
    }

    full_prompt.push_str(&format!(
        "\n# Output Files\n\nWrite a short note to: {}\n{}\n\n\
         Write structured data as JSON to: {}\n{}\n",
        profile_path.display(),
        PERSON_EMAIL_NOTE,
        enrichment_path.display(),
        PERSON_ENRICHMENT_SCHEMA,
    ));

    full_prompt
}

// ============================================================================
// Find Leads Commands
// ============================================================================

#[tauri::command]
pub async fn start_find_leads(
    app: AppHandle,
    state: State<'_, DbState>,
    queue: State<'_, JobQueue>,
    icp_description: String,
    on_event: Channel<StreamEvent>,
) -> Result<ResearchResult, String> {
    // Get company overview for context, and the companies we already have so the search
    // spends its time on new ones
    let (company_overview, existing_companies) = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        let overview =
            db::get_prompt_by_type(&conn, "company_overview").map_err(|e| e.to_string())?;
        let existing = conn
            .prepare("SELECT company_name FROM leads ORDER BY created_at DESC LIMIT 300")
            .and_then(|mut stmt| {
                stmt.query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|e| e.to_string())?;
        (overview, existing)
    };

    // Set up output directory
    let data_dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."));
    let output_dir = data_dir.join("lead_finder");
    fs::create_dir_all(&output_dir).ok();

    let timestamp = chrono::Utc::now().timestamp();
    let leads_path = output_dir.join(format!("leads_{}.json", timestamp));

    // Build prompt
    let full_prompt = build_find_leads_prompt(
        &icp_description,
        &leads_path,
        company_overview.as_ref().map(|p| p.content.as_str()),
        &existing_companies,
    );

    // Send initial event
    let _ = on_event.send(StreamEvent {
        job_id: "pending".to_string(),
        event_type: "info".to_string(),
        content: format!("Finding leads matching: {}...", icp_description),
        timestamp: chrono::Utc::now().timestamp_millis(),
    });

    // Start job
    let working_dir = std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".to_string());

    let metadata = JobMetadata {
        job_type: JobType::LeadFinder,
        entity_id: 0,
        primary_output_path: leads_path,
        secondary_output_path: None,
        enrichment_output_path: None,
        background: false,
    };

    let entity_label = format!(
        "Find Leads: {}",
        if icp_description.len() > 50 {
            format!("{}...", &icp_description[..50])
        } else {
            icp_description.clone()
        }
    );

    let job_id = queue
        .start_job_with_callback(
            app.app_handle().clone(),
            full_prompt,
            working_dir,
            on_event.clone(),
            metadata,
            entity_label,
            None, // No entity status to rollback
            move |_meta, _output, _success| {
                // CompletionHandler handles all completion logic
            },
        )
        .await?;

    Ok(ResearchResult {
        job_id,
        status: "started".to_string(),
    })
}

fn build_find_leads_prompt(
    icp_description: &str,
    output_path: &std::path::Path,
    company_overview: Option<&str>,
    existing_companies: &[String],
) -> String {
    let mut prompt = String::new();

    if let Some(overview) = company_overview {
        prompt.push_str(&format!("# About Our Company\n\n{}\n\n---\n\n", overview));
    }

    prompt.push_str(&format!(
        r#"# Task: Find Companies Matching an Ideal Customer Profile

## ICP Description
{icp_description}

## Instructions
1. Search the web to find 10-20 real companies or organisations that match the ICP description above.
2. For each one, gather: company name, website, city, state, country, and industry.
3. Only include real ones that you can verify exist and that have their own website, because
   the next step reads that website to find people and their email addresses.
4. Stay inside the area the description names. If it names no country or area, keep to one
   country: the one "About Our Company" points to, otherwise the United States.
5. Keep the work small: a handful of searches is enough. Don't research each company in depth.
6. Write the results as a JSON array to: {output_path}

## Output Format
Write ONLY a valid JSON array to the output file, with no additional text. Each element should have this structure:
```json
[
  {{
    "companyName": "Acme Corp",
    "website": "https://acme.com",
    "city": "San Francisco",
    "state": "California",
    "country": "United States",
    "industry": "Enterprise Software"
  }}
]
```

Fields:
- companyName (required): The company's name
- website (optional): The company's website URL
- city (optional): City where the company is headquartered
- state (optional): State/province
- country (optional): Country
- industry (optional): The company's primary industry

IMPORTANT: Write ONLY valid JSON to the output file. No markdown, no explanation, just the JSON array."#,
        icp_description = icp_description,
        output_path = output_path.display(),
    ));

    if !existing_companies.is_empty() {
        prompt.push_str(
            "\n\n## Already in Our List\n\nThese companies are already in our list. Don't include them; find different ones:\n",
        );
        for name in existing_companies {
            prompt.push_str(&format!("- {name}\n"));
        }
    }

    prompt
}

// ============================================================================
// Scoring Commands
// ============================================================================

#[tauri::command]
pub async fn start_scoring(
    app: AppHandle,
    lead_id: i64,
    on_event: Channel<StreamEvent>,
) -> Result<ResearchResult, String> {
    queue_scoring(app, lead_id, on_event, false).await
}

pub async fn queue_scoring(
    app: AppHandle,
    lead_id: i64,
    on_event: Channel<StreamEvent>,
    background: bool,
) -> Result<ResearchResult, String> {
    let state = app.state::<DbState>();
    let queue = app.state::<JobQueue>();
    // Check for existing active job and cancel it if found
    let existing_job_id = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        db::get_active_job_for_entity(&conn, lead_id, "scoring")
            .map_err(|e| e.to_string())?
            .map(|job| job.id)
    };
    if let Some(job_id) = existing_job_id {
        // Autopilot never interrupts work already under way for this entity
        if background {
            return Ok(ResearchResult {
                job_id,
                status: "already_running".to_string(),
            });
        }
        eprintln!(
            "[research] Cancelling existing scoring job {} for lead {}",
            job_id, lead_id
        );
        let _ = queue.replace_job(&job_id).await;
    }

    // Get lead with people
    let (lead, people) = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        let l = db::get_lead(&conn, lead_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Lead not found".to_string())?;
        let p = db::get_people_for_lead(&conn, lead_id).map_err(|e| e.to_string())?;
        (l, p)
    };

    // Get active scoring config
    let config = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        db::get_active_scoring_config(&conn)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "No active scoring configuration found".to_string())?
    };

    // Set up output directory
    let data_dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."));
    let output_dir = data_dir.join("scoring");
    fs::create_dir_all(&output_dir).ok();

    let company_slug = lead
        .company_name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect::<String>();
    let score_path = output_dir.join(format!("score_{}_{}.json", lead_id, company_slug));

    // Build scoring prompt
    let full_prompt = build_scoring_prompt(&lead, &people, &config, &score_path);

    // Send initial event (job_id is "pending" as actual job hasn't been created yet)
    let _ = on_event.send(StreamEvent {
        job_id: "pending".to_string(),
        event_type: "info".to_string(),
        content: format!("Starting scoring for {}...", lead.company_name),
        timestamp: chrono::Utc::now().timestamp_millis(),
    });

    // Start job with callback
    let working_dir = std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".to_string());

    let metadata = JobMetadata {
        job_type: JobType::Scoring,
        entity_id: lead_id,
        primary_output_path: score_path,
        secondary_output_path: None,
        enrichment_output_path: None,
        background,
    };

    let entity_label = format!("{} (Scoring)", lead.company_name);

    // Note: Scoring jobs don't have a research_status to reset, so no entity context needed
    // Note: CompletionHandler in queue.rs handles all database updates and file cleanup
    let job_id = queue
        .start_job_with_callback(
            app.app_handle().clone(),
            full_prompt,
            working_dir,
            on_event.clone(),
            metadata,
            entity_label,
            None, // No entity status to rollback for scoring
            move |_meta, _output, _success| {
                // CompletionHandler handles all completion logic
            },
        )
        .await?;

    Ok(ResearchResult {
        job_id,
        status: "started".to_string(),
    })
}

// ============================================================================
// Conversation Generation Commands
// ============================================================================

#[tauri::command]
pub async fn start_conversation_generation(
    app: AppHandle,
    person_id: i64,
    on_event: Channel<StreamEvent>,
) -> Result<ResearchResult, String> {
    queue_conversation(app, person_id, on_event, false).await
}

pub async fn queue_conversation(
    app: AppHandle,
    person_id: i64,
    on_event: Channel<StreamEvent>,
    background: bool,
) -> Result<ResearchResult, String> {
    let state = app.state::<DbState>();
    let queue = app.state::<JobQueue>();
    // Check for existing active job and cancel it if found
    let existing_job_id = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        db::get_active_job_for_entity(&conn, person_id, "conversation")
            .map_err(|e| e.to_string())?
            .map(|job| job.id)
    };
    if let Some(job_id) = existing_job_id {
        // Autopilot never interrupts work already under way for this entity
        if background {
            return Ok(ResearchResult {
                job_id,
                status: "already_running".to_string(),
            });
        }
        eprintln!(
            "[research] Cancelling existing conversation job {} for person {}",
            job_id, person_id
        );
        let _ = queue.replace_job(&job_id).await;
    }

    // Get person and optionally lead
    let (person, lead) = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        let p = db::get_person_raw(&conn, person_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Person not found".to_string())?;
        let l = if let Some(lead_id) = p.lead_id {
            db::get_lead(&conn, lead_id).map_err(|e| e.to_string())?
        } else {
            None
        };
        (p, l)
    };

    // Get prompts (with fallback to defaults)
    let (conversation_prompt_content, company_overview) = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        let cp = db::get_prompt_by_type(&conn, "conversation_topics").map_err(|e| e.to_string())?;
        let co = db::get_prompt_by_type(&conn, "company_overview").map_err(|e| e.to_string())?;

        // Use DB prompt or fall back to default
        let content = cp
            .map(|p| p.content)
            .or_else(|| get_default_prompt("conversation_topics").map(String::from));
        (content, co)
    };

    let prompt_content = conversation_prompt_content
        .ok_or_else(|| "No conversation topics prompt configured".to_string())?;

    // Set up output directory
    let data_dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."));
    let output_dir = data_dir.join("conversations");
    fs::create_dir_all(&output_dir).ok();

    let person_slug = format!("{}_{}", person.first_name, person.last_name)
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect::<String>();
    let conversation_path =
        output_dir.join(format!("conversation_{}_{}.md", person_id, person_slug));

    // Build conversation prompt
    let full_prompt = build_conversation_prompt(
        &prompt_content,
        &person,
        lead.as_ref(),
        &conversation_path,
        company_overview.as_ref().map(|p| p.content.as_str()),
    );

    let full_name = format!("{} {}", person.first_name, person.last_name);

    // Send initial event (job_id is "pending" as actual job hasn't been created yet)
    let _ = on_event.send(StreamEvent {
        job_id: "pending".to_string(),
        event_type: "info".to_string(),
        content: format!("Generating conversation topics for {}...", full_name),
        timestamp: chrono::Utc::now().timestamp_millis(),
    });

    // Start job with callback
    let working_dir = std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".to_string());

    let metadata = JobMetadata {
        job_type: JobType::Conversation,
        entity_id: person_id,
        primary_output_path: conversation_path,
        secondary_output_path: None,
        enrichment_output_path: None,
        background,
    };

    let entity_label = format!("{} (Conversation)", full_name);

    // Note: Conversation jobs don't have a research_status to reset, so no entity context needed
    // Note: CompletionHandler in queue.rs handles all database updates and file cleanup
    let job_id = queue
        .start_job_with_callback(
            app.app_handle().clone(),
            full_prompt,
            working_dir,
            on_event.clone(),
            metadata,
            entity_label,
            None, // No entity status to rollback for conversation
            move |_meta, _output, _success| {
                // CompletionHandler handles all completion logic
            },
        )
        .await?;

    Ok(ResearchResult {
        job_id,
        status: "started".to_string(),
    })
}

// ============================================================================
// Scoring Prompt Builder
// ============================================================================

fn build_scoring_prompt(
    lead: &db::Lead,
    people: &[db::Person],
    config: &db::ParsedScoringConfig,
    output_path: &std::path::Path,
) -> String {
    // Parse required characteristics and demand signifiers from JSON
    let required_chars: Vec<serde_json::Value> = config
        .required_characteristics
        .as_array()
        .cloned()
        .unwrap_or_default();
    let demand_sigs: Vec<serde_json::Value> = config
        .demand_signifiers
        .as_array()
        .cloned()
        .unwrap_or_default();

    // Filter enabled items
    let enabled_reqs: Vec<_> = required_chars
        .iter()
        .filter(|c| c.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false))
        .collect();
    let enabled_sigs: Vec<_> = demand_sigs
        .iter()
        .filter(|s| s.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false))
        .collect();

    // Calculate total weight
    let total_weight: f64 = enabled_sigs
        .iter()
        .map(|s| s.get("weight").and_then(|v| v.as_f64()).unwrap_or(0.0))
        .sum();

    // Format lead context
    let lead_context = format_lead_context(lead, people);

    // Format required characteristics
    let req_formatted = if enabled_reqs.is_empty() {
        "No required characteristics defined.".to_string()
    } else {
        enabled_reqs
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("Unknown");
                let desc = c.get("description").and_then(|v| v.as_str()).unwrap_or("");
                format!("{}. {}\n   - {}", i + 1, name, desc)
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    // Format demand signifiers
    let sig_formatted = if enabled_sigs.is_empty() {
        "No demand signifiers defined.".to_string()
    } else {
        enabled_sigs
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let name = s.get("name").and_then(|v| v.as_str()).unwrap_or("Unknown");
                let desc = s.get("description").and_then(|v| v.as_str()).unwrap_or("");
                let weight = s.get("weight").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let percentage = if total_weight > 0.0 {
                    ((weight / total_weight) * 100.0).round() as i32
                } else {
                    0
                };
                format!(
                    "{}. {} (Weight: {}/10, {}% of total score)\n   - {}",
                    i + 1,
                    name,
                    weight as i32,
                    percentage,
                    desc
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    // Get IDs for JSON example
    let req_ids: Vec<String> = enabled_reqs
        .iter()
        .filter_map(|c| c.get("id").and_then(|v| v.as_str()).map(String::from))
        .collect();
    let sig_ids: Vec<String> = enabled_sigs
        .iter()
        .filter_map(|s| s.get("id").and_then(|v| v.as_str()).map(String::from))
        .collect();

    // Example values for JSON
    let example_req = enabled_reqs.first();
    let example_sig = enabled_sigs.first();

    let example_req_id = example_req
        .and_then(|r| r.get("id").and_then(|v| v.as_str()))
        .unwrap_or("req-id");
    let example_req_name = example_req
        .and_then(|r| r.get("name").and_then(|v| v.as_str()))
        .unwrap_or("Requirement Name");

    let example_sig_id = example_sig
        .and_then(|s| s.get("id").and_then(|v| v.as_str()))
        .unwrap_or("sig-id");
    let example_sig_name = example_sig
        .and_then(|s| s.get("name").and_then(|v| v.as_str()))
        .unwrap_or("Signifier Name");
    let example_sig_weight = example_sig
        .and_then(|s| s.get("weight").and_then(|v| v.as_i64()))
        .unwrap_or(5);

    let example_weighted_score = if total_weight > 0.0 {
        ((80.0 * example_sig_weight as f64) / total_weight).round() as i32
    } else {
        0
    };

    format!(
        r#"You are a lead scoring analyst. Your task is to evaluate the following company as a sales lead and provide a detailed scoring assessment.

COMPANY INFORMATION:
{lead_context}

SCORING CRITERIA:

## Required Characteristics (Pass/Fail)
These are gates that must be passed for a lead to be considered qualified. If ANY required characteristic fails, the lead will be classified as "disqualified" regardless of the demand signifier scores.

{req_formatted}

## Demand Signifiers (Weighted Scoring)
Evaluate each of the following factors on a scale of 0-100. The final score is calculated as a weighted average.

{sig_formatted}

## Tier Thresholds
- Hot: {}+ (highest priority leads)
- Warm: {}-{} (good potential)
- Nurture: {}-{} (needs development)
- Disqualified: Below {} OR fails any required characteristic

INSTRUCTIONS:

1. First, evaluate each Required Characteristic:
   - Research the company if needed using web search
   - Determine if each requirement is PASSED or FAILED
   - Provide a brief reason for each decision

2. If all requirements pass, score each Demand Signifier:
   - Research thoroughly to find evidence for each factor
   - Assign a score from 0-100 based on the evidence
   - Provide reasoning for each score

3. Calculate the total weighted score using this formula:
   Total Score = Sum of (signifier_score * weight) / total_weight

4. Determine the tier based on:
   - If any requirement fails: tier = "disqualified"
   - Otherwise: based on total score and tier thresholds

5. Write your complete assessment to the output file.

OUTPUT FORMAT:
Write a JSON file to: {}

The JSON must have this exact structure:
{{
  "passesRequirements": true/false,
  "requirementResults": [
    {{
      "id": "{}",
      "name": "{}",
      "passed": true/false,
      "reason": "Explanation of why this passed or failed"
    }}
  ],
  "totalScore": 75,
  "scoreBreakdown": [
    {{
      "id": "{}",
      "name": "{}",
      "weight": {},
      "score": 80,
      "weightedScore": {},
      "reason": "Explanation of the score"
    }}
  ],
  "tier": "hot" | "warm" | "nurture" | "disqualified",
  "scoringNotes": "Overall summary and key observations about this lead"
}}

IMPORTANT NOTES:
- Be thorough in your research - use web search if company profile doesn't have enough information
- Be objective and evidence-based in your scoring
- The requirementResults array must include an entry for each enabled requirement: {}
- The scoreBreakdown array must include an entry for each enabled signifier: {}
- Calculate weightedScore as: (score * weight) / {}
- If requirements fail, still include scoreBreakdown but totalScore should reflect the disqualified status
- Write ONLY valid JSON to the output file, no additional text

Begin your analysis now."#,
        config.tier_hot_min,
        config.tier_warm_min,
        config.tier_hot_min - 1,
        config.tier_nurture_min,
        config.tier_warm_min - 1,
        config.tier_nurture_min,
        output_path.display(),
        example_req_id,
        example_req_name,
        example_sig_id,
        example_sig_name,
        example_sig_weight,
        example_weighted_score,
        req_ids.join(", "),
        sig_ids.join(", "),
        total_weight as i32
    )
}

// ============================================================================
// Conversation Prompt Builder
// ============================================================================

fn build_conversation_prompt(
    conversation_prompt: &str,
    person: &db::Person,
    lead: Option<&db::Lead>,
    output_path: &std::path::Path,
    company_overview: Option<&str>,
) -> String {
    // Format what we do section
    let what_we_do = if let Some(overview) = company_overview {
        format!("<WhatWeDo>\n{}\n</WhatWeDo>\n\n", overview)
    } else {
        String::new()
    };

    // Format person context
    let person_context =
        format!(
        "Name: {} {}\nTitle: {}\nEmail: {}\nLinkedIn: {}\nManagement Level: {}\nYear Joined: {}",
        person.first_name,
        person.last_name,
        person.title.as_deref().unwrap_or("N/A"),
        person.email.as_deref().unwrap_or("N/A"),
        person.linkedin_url.as_deref().unwrap_or("N/A"),
        person.management_level.as_deref().unwrap_or("N/A"),
        person.year_joined.map(|y| y.to_string()).unwrap_or_else(|| "N/A".to_string())
    );

    // Format lead context (handle optional lead)
    let (lead_context, company_profile) = if let Some(l) = lead {
        let context = format!(
            "Company Name: {}\nWebsite: {}\nIndustry: {}\nSub-Industry: {}\nEmployees: {}\nEmployee Range: {}\nRevenue: {}\nRevenue Range: {}\nLinkedIn: {}\nCity: {}\nState: {}\nCountry: {}",
            l.company_name,
            l.website.as_deref().unwrap_or("N/A"),
            l.industry.as_deref().unwrap_or("N/A"),
            l.sub_industry.as_deref().unwrap_or("N/A"),
            l.employees.map(|e| e.to_string()).unwrap_or_else(|| "N/A".to_string()),
            l.employee_range.as_deref().unwrap_or("N/A"),
            l.revenue.map(|r| r.to_string()).unwrap_or_else(|| "N/A".to_string()),
            l.revenue_range.as_deref().unwrap_or("N/A"),
            l.company_linkedin_url.as_deref().unwrap_or("N/A"),
            l.city.as_deref().unwrap_or("N/A"),
            l.state.as_deref().unwrap_or("N/A"),
            l.country.as_deref().unwrap_or("N/A")
        );
        let profile = if let Some(profile) = &l.company_profile {
            format!("\n\nCompany Research Profile:\n{}", profile)
        } else {
            String::new()
        };
        (context, profile)
    } else {
        ("No company associated".to_string(), String::new())
    };

    // Add person profile if available
    let person_profile = if let Some(profile) = &person.person_profile {
        format!("\n\nPerson Research Profile:\n{}", profile)
    } else {
        String::new()
    };

    format!(
        r#"{}<TargetPerson>
{}{}
</TargetPerson>

<TargetCompany>
{}{}
</TargetCompany>

<ConversationInstructions>
{}
</ConversationInstructions>

<OutputRequirements>
Save conversation topics to: {}
Format: Markdown document with talking points and engagement strategies.
</OutputRequirements>
"#,
        what_we_do,
        person_context,
        person_profile,
        lead_context,
        company_profile,
        conversation_prompt,
        output_path.display()
    )
}

// ============================================================================
// Lead Context Formatter
// ============================================================================

fn format_lead_context(lead: &db::Lead, people: &[db::Person]) -> String {
    let mut parts = vec![
        format!("Company Name: {}", lead.company_name),
        format!("Website: {}", lead.website.as_deref().unwrap_or("N/A")),
        format!("Industry: {}", lead.industry.as_deref().unwrap_or("N/A")),
        format!(
            "Sub-Industry: {}",
            lead.sub_industry.as_deref().unwrap_or("N/A")
        ),
        format!(
            "Employees: {}",
            lead.employees
                .map(|e| e.to_string())
                .unwrap_or_else(|| "N/A".to_string())
        ),
        format!(
            "Employee Range: {}",
            lead.employee_range.as_deref().unwrap_or("N/A")
        ),
        format!(
            "Revenue: {}",
            lead.revenue
                .map(|r| r.to_string())
                .unwrap_or_else(|| "N/A".to_string())
        ),
        format!(
            "Revenue Range: {}",
            lead.revenue_range.as_deref().unwrap_or("N/A")
        ),
        format!(
            "LinkedIn: {}",
            lead.company_linkedin_url.as_deref().unwrap_or("N/A")
        ),
        format!("City: {}", lead.city.as_deref().unwrap_or("N/A")),
        format!("State: {}", lead.state.as_deref().unwrap_or("N/A")),
        format!("Country: {}", lead.country.as_deref().unwrap_or("N/A")),
    ];

    // Add company profile if available
    if let Some(profile) = &lead.company_profile {
        parts.push(format!("\nCompany Research Profile:\n{}", profile));
    }

    // Add people
    if !people.is_empty() {
        parts.push(format!("\nKey People ({}):", people.len()));
        for person in people {
            let name = format!("{} {}", person.first_name, person.last_name);
            let title = person.title.as_deref().unwrap_or("Unknown title");
            let email = person.email.as_deref().unwrap_or("No email");
            let linkedin = person.linkedin_url.as_deref().unwrap_or("No LinkedIn");
            parts.push(format!("  - {}, {} ({}, {})", name, title, email, linkedin));
            if let Some(profile) = &person.person_profile {
                let truncated = if profile.len() > 200 {
                    format!("{}...", &profile[..200])
                } else {
                    profile.clone()
                };
                parts.push(format!("    Profile: {}", truncated));
            }
        }
    }

    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn person(email: Option<&str>) -> db::Person {
        db::Person {
            id: 1,
            lead_id: None,
            first_name: "Jane".into(),
            last_name: "Doe".into(),
            email: email.map(String::from),
            title: None,
            management_level: None,
            linkedin_url: None,
            year_joined: None,
            person_profile: None,
            research_status: "pending".into(),
            researched_at: None,
            user_status: "new".into(),
            conversation_topics: None,
            conversation_generated_at: None,
            created_at: 0,
            email_source: None,
        }
    }

    fn prompt_for(email: Option<&str>) -> String {
        build_person_research_prompt(
            None,
            &person(email),
            None,
            None,
            Path::new("p.md"),
            Path::new("e.json"),
            None,
        )
    }

    fn lead() -> db::Lead {
        db::Lead {
            id: 1,
            company_name: "Acme Relief".into(),
            website: Some("https://acmerelief.org".into()),
            industry: None,
            sub_industry: None,
            employees: None,
            employee_range: None,
            revenue: None,
            revenue_range: None,
            company_linkedin_url: None,
            city: None,
            state: None,
            country: Some("United States".into()),
            research_status: "pending".into(),
            researched_at: None,
            user_status: "new".into(),
            created_at: 0,
            company_profile: None,
            notes: None,
        }
    }

    #[test]
    fn email_search_is_told_what_colleagues_addresses_show() {
        assert_eq!(known_addresses_section(None, &[]), None);
        let pattern = (
            "first.last".to_string(),
            vec!["nicole.cassis@newfold.com".to_string()],
        );
        let colleagues = [(
            "Gopal Vittal".to_string(),
            "gopal.vittal@newfold.com".to_string(),
        )];
        let known = known_addresses_section(Some(&pattern), &colleagues).unwrap();
        assert!(known.contains("- Gopal Vittal: gopal.vittal@newfold.com (published)"));
        assert!(known.contains("pattern is first.last, shown by: nicole.cassis@newfold.com"));

        let prompt = build_person_research_prompt(
            None,
            &person(None),
            None,
            Some(&known),
            Path::new("p.md"),
            Path::new("e.json"),
            None,
        );
        let section = prompt.find("# Addresses already found").unwrap();
        assert!(section < prompt.find("# Output Files").unwrap());
        assert!(prompt.contains("emailPattern"));
    }

    #[test]
    fn person_research_only_looks_for_the_email() {
        for missing in [None, Some(""), Some("  ")] {
            let prompt = prompt_for(missing);
            assert!(prompt.contains("# Task: find this person's email address"));
            assert!(prompt.contains("Do not write a profile"));
            assert!(prompt.contains("\"emailSnippet\""));
            assert!(!prompt.contains("Email on file"));
        }
    }

    #[test]
    fn has_email_ignores_blank_addresses() {
        assert!(has_email(&person(Some("jane@example.com"))));
        assert!(!has_email(&person(Some("  "))));
        assert!(!has_email(&person(None)));
    }

    #[test]
    fn company_research_asks_for_people_and_emails_not_a_report() {
        let prompt = build_research_prompt(
            None,
            &lead(),
            Path::new("profile.md"),
            Path::new("people.json"),
            Path::new("enrichment.json"),
            Some("We coach nonprofit leaders."),
        );
        assert!(prompt.starts_with("# About us\n\nWe coach nonprofit leaders."));
        assert!(prompt.contains("Website: https://acmerelief.org"));
        assert!(prompt.contains("emailSnippet"));
        assert!(prompt.contains("Do not build anyone's address"));
        assert!(prompt.contains("Write the people JSON to: people.json"));
        assert!(prompt.contains("At most 120 words"));
        // The old report sections cost most of the tokens and weren't used
        for dropped in [
            "Technology Stack",
            "Company Culture",
            "competitors",
            "revenue",
        ] {
            assert!(!prompt.contains(dropped), "{dropped} is back in the prompt");
        }
        assert!(prompt.find("# Company Information").unwrap() < prompt.find("## Step 1").unwrap());
    }

    #[test]
    fn find_leads_keeps_to_one_country_and_to_companies_with_a_website() {
        let prompt = build_find_leads_prompt("nonprofits", Path::new("leads.json"), None, &[]);
        assert!(prompt.contains("have their own website"));
        assert!(prompt.contains("otherwise the United States"));
    }
}
