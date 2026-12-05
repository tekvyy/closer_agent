pub mod queries;
pub mod schema;
pub mod seed;

use rusqlite::{Connection, Result as SqliteResult};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub use queries::*;
pub use schema::*;

/// Database state managed by Tauri
/// Uses Arc<Mutex<Connection>> for safe sharing across async tasks
pub struct DbState {
    pub conn: Arc<Mutex<Connection>>,
}

impl DbState {
    pub fn new(db_path: PathBuf) -> SqliteResult<Self> {
        // Ensure parent directory exists
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).ok();
        }

        let conn = Connection::open(&db_path)?;

        // Enable WAL mode for better concurrency
        conn.pragma_update(None, "journal_mode", "WAL")?;

        // Initialize schema
        init_schema(&conn)?;

        // Seed default data (idempotent)
        seed::seed_defaults(&conn)?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }
}

/// Initialize the database schema
pub(crate) fn init_schema(conn: &Connection) -> SqliteResult<()> {
    // Create tables first
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS leads (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            company_name TEXT NOT NULL,
            website TEXT,
            industry TEXT,
            sub_industry TEXT,
            employees INTEGER,
            employee_range TEXT,
            revenue REAL,
            revenue_range TEXT,
            company_linkedin_url TEXT,
            city TEXT,
            state TEXT,
            country TEXT,
            research_status TEXT DEFAULT 'pending',
            researched_at INTEGER,
            user_status TEXT DEFAULT 'new',
            created_at INTEGER NOT NULL,
            company_profile TEXT,
            notes TEXT,
            email_pattern TEXT,
            email_examples TEXT
        );

        CREATE TABLE IF NOT EXISTS people (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            lead_id INTEGER REFERENCES leads(id) ON DELETE SET NULL,
            first_name TEXT NOT NULL,
            last_name TEXT NOT NULL,
            email TEXT,
            title TEXT,
            management_level TEXT,
            linkedin_url TEXT,
            year_joined INTEGER,
            person_profile TEXT,
            research_status TEXT DEFAULT 'pending',
            researched_at INTEGER,
            user_status TEXT DEFAULT 'new',
            conversation_topics TEXT,
            conversation_generated_at INTEGER,
            created_at INTEGER NOT NULL,
            email_source TEXT
        );

        CREATE TABLE IF NOT EXISTS prompts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            type TEXT NOT NULL DEFAULT 'company',
            content TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS scoring_config (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL DEFAULT 'default',
            is_active INTEGER NOT NULL DEFAULT 1,
            required_characteristics TEXT NOT NULL,
            demand_signifiers TEXT NOT NULL,
            tier_hot_min INTEGER NOT NULL DEFAULT 80,
            tier_warm_min INTEGER NOT NULL DEFAULT 50,
            tier_nurture_min INTEGER NOT NULL DEFAULT 30,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS lead_scores (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            lead_id INTEGER NOT NULL REFERENCES leads(id) ON DELETE CASCADE,
            config_id INTEGER NOT NULL REFERENCES scoring_config(id),
            passes_requirements INTEGER NOT NULL,
            requirement_results TEXT NOT NULL,
            total_score INTEGER NOT NULL,
            score_breakdown TEXT NOT NULL,
            tier TEXT NOT NULL,
            scoring_notes TEXT,
            scored_at INTEGER,
            created_at INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_people_lead_id ON people(lead_id);
        CREATE INDEX IF NOT EXISTS idx_lead_scores_lead_id ON lead_scores(lead_id);
        CREATE INDEX IF NOT EXISTS idx_prompts_type ON prompts(type);

        -- Jobs table for persisting streaming job state
        CREATE TABLE IF NOT EXISTS jobs (
            id TEXT PRIMARY KEY,
            job_type TEXT NOT NULL,
            entity_id INTEGER NOT NULL,
            entity_label TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'queued',
            prompt TEXT NOT NULL,
            model TEXT,
            working_dir TEXT NOT NULL,
            output_path TEXT,
            exit_code INTEGER,
            error_message TEXT,
            created_at INTEGER NOT NULL,
            started_at INTEGER,
            completed_at INTEGER,
            pid INTEGER,
            claude_session_id TEXT,
            claude_model TEXT,
            last_event_index INTEGER DEFAULT 0,
            stdout_truncated INTEGER DEFAULT 0,
            stderr_truncated INTEGER DEFAULT 0,
            total_stdout_bytes INTEGER DEFAULT 0,
            total_stderr_bytes INTEGER DEFAULT 0,
            completion_state TEXT DEFAULT NULL
        );

        -- Job logs table for persisting stream output
        CREATE TABLE IF NOT EXISTS job_logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
            log_type TEXT NOT NULL,
            content TEXT NOT NULL,
            tool_name TEXT,
            timestamp INTEGER NOT NULL,
            sequence INTEGER NOT NULL,
            source TEXT NOT NULL DEFAULT 'stdout'
        );

        CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status);
        CREATE INDEX IF NOT EXISTS idx_jobs_created ON jobs(created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_job_logs_job_id ON job_logs(job_id);
        CREATE INDEX IF NOT EXISTS idx_job_logs_sequence ON job_logs(job_id, sequence);

        -- App settings table (single row)
        CREATE TABLE IF NOT EXISTS settings (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            model TEXT NOT NULL DEFAULT 'claude-sonnet-5-5',
            use_chrome INTEGER NOT NULL DEFAULT 0,
            auto_research INTEGER NOT NULL DEFAULT 1,
            updated_at INTEGER NOT NULL
        );

        -- Insert default settings if not exists
        INSERT OR IGNORE INTO settings (id, model, use_chrome, updated_at)
        VALUES (1, 'claude-sonnet-5-5', 0, strftime('%s', 'now') * 1000);

        UPDATE settings SET model = 'claude-sonnet-5-5' WHERE model IN ('sonnet', 'claude-sonnet-5');
        UPDATE settings SET model = 'claude-opus-5-5' WHERE model IN ('opus', 'claude-opus-4-8');
        UPDATE settings SET model = 'claude-fable-5-1' WHERE model = 'claude-fable-5';
        UPDATE settings SET model = 'claude-haiku-5-5' WHERE model = 'claude-haiku-4-5';
        "#,
    )?;

    let configured_model: String =
        conn.query_row("SELECT model FROM settings WHERE id = 1", [], |row| {
            row.get(0)
        })?;
    // Research always runs on the account's research model; the saved model only says
    // which account (Claude or ChatGPT) to use
    let research_model = if crate::model_config::is_supported_model(&configured_model) {
        crate::model_config::research_model(crate::model_config::provider_for(&configured_model))
    } else {
        crate::model_config::default_model()
    };
    if configured_model != research_model {
        conn.execute(
            "UPDATE settings SET model = ?1 WHERE id = 1",
            [research_model],
        )?;
    }

    // Run migrations for new columns
    run_migrations(conn)?;

    Ok(())
}

/// Run database migrations for new columns
fn run_migrations(conn: &Connection) -> SqliteResult<()> {
    fn column_exists(conn: &Connection, table: &str, column: &str) -> bool {
        let query = format!("PRAGMA table_info({table})");
        conn.prepare(&query)
            .and_then(|mut stmt| {
                stmt.query_map([], |row| row.get::<_, String>(1))?
                    .collect::<SqliteResult<Vec<_>>>()
            })
            .map(|columns| columns.iter().any(|name| name == column))
            .unwrap_or(false)
    }

    crate::crm::create_table(conn)?;

    if !column_exists(conn, "leads", "notes") {
        conn.execute("ALTER TABLE leads ADD COLUMN notes TEXT", [])?;
    }

    // The company's email pattern, kept so that every email search there can use it
    if !column_exists(conn, "leads", "email_pattern") {
        conn.execute("ALTER TABLE leads ADD COLUMN email_pattern TEXT", [])?;
    }
    if !column_exists(conn, "leads", "email_examples") {
        conn.execute("ALTER TABLE leads ADD COLUMN email_examples TEXT", [])?;
    }

    // Databases from before autopilot; new ones get the column from CREATE TABLE
    if column_exists(conn, "settings", "id") && !column_exists(conn, "settings", "auto_research") {
        conn.execute(
            "ALTER TABLE settings ADD COLUMN auto_research INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }

    // Helper to check if a column has NOT NULL constraint
    fn column_has_notnull(conn: &Connection, table: &str, column: &str) -> bool {
        let query = format!("PRAGMA table_info({})", table);
        if let Ok(mut stmt) = conn.prepare(&query) {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?, // column name at index 1
                    row.get::<_, i64>(3)?,    // notnull flag at index 3
                ))
            }) {
                for result in rows.flatten() {
                    if result.0 == column {
                        return result.1 != 0;
                    }
                }
            }
        }
        false
    }

    // Migration: Fix people.lead_id NOT NULL constraint
    // SQLite doesn't support ALTER TABLE to drop constraints, so we recreate the table
    if column_has_notnull(conn, "people", "lead_id") {
        eprintln!("[db] Migrating people table to remove NOT NULL constraint on lead_id");
        conn.execute_batch(
            r#"
            BEGIN;

            -- Left behind if an earlier attempt stopped half way
            DROP TABLE IF EXISTS people_new;

            -- Create new table with correct schema
            CREATE TABLE people_new (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                lead_id INTEGER REFERENCES leads(id) ON DELETE SET NULL,
                first_name TEXT NOT NULL,
                last_name TEXT NOT NULL,
                email TEXT,
                title TEXT,
                management_level TEXT,
                linkedin_url TEXT,
                year_joined INTEGER,
                person_profile TEXT,
                research_status TEXT DEFAULT 'pending',
                researched_at INTEGER,
                user_status TEXT DEFAULT 'new',
                conversation_topics TEXT,
                conversation_generated_at INTEGER,
                created_at INTEGER NOT NULL
            );

            -- Copy existing data, by name: the old table may have fewer or more columns
            INSERT INTO people_new (id, lead_id, first_name, last_name, email, title,
                management_level, linkedin_url, year_joined, person_profile, research_status,
                researched_at, user_status, conversation_topics, conversation_generated_at,
                created_at)
            SELECT id, lead_id, first_name, last_name, email, title,
                management_level, linkedin_url, year_joined, person_profile, research_status,
                researched_at, user_status, conversation_topics, conversation_generated_at,
                created_at
            FROM people;

            -- Drop old table
            DROP TABLE people;

            -- Rename new table
            ALTER TABLE people_new RENAME TO people;

            -- Recreate index
            CREATE INDEX IF NOT EXISTS idx_people_lead_id ON people(lead_id);

            COMMIT;
            "#,
        )?;
        eprintln!("[db] Migration complete: people table updated");
    }

    // Databases from before emails recorded how they were found. After the rebuild above,
    // which makes the table without this column.
    if column_exists(conn, "people", "id") && !column_exists(conn, "people", "email_source") {
        conn.execute("ALTER TABLE people ADD COLUMN email_source TEXT", [])?;
    }

    if column_exists(conn, "people", "email_source") {
        clear_role_mailboxes(conn)?;
    }

    Ok(())
}

/// Research used to give a named person the role's mailbox it found next to their name in a
/// filing (CEO.India@, compliance.officer@). Those addresses are taken back so the person can
/// be searched for again. Only addresses research found are touched, never one typed in.
fn clear_role_mailboxes(conn: &Connection) -> SqliteResult<()> {
    let rows: Vec<(i64, String, i64)> = conn
        .prepare(
            "SELECT p.id, p.email,
                    (SELECT COUNT(*) FROM people o WHERE o.lead_id = p.lead_id)
             FROM people p
             WHERE p.email_source IN ('published', 'pattern', 'guess') AND NULLIF(TRIM(p.email), '') IS NOT NULL",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<SqliteResult<_>>()?;
    for (id, email, colleagues) in rows {
        if crate::jobs::found_people::is_shared_mailbox(&email, colleagues <= 2) {
            conn.execute(
                "UPDATE people SET email = NULL, email_source = NULL, research_status = 'pending',
                    person_profile = ?2
                 WHERE id = ?1",
                rusqlite::params![
                    id,
                    format!(
                        "## Email\n\nNot found\n\n{email} was found, but it is a shared mailbox \
                         for the role or a team, not this person's own address.\n"
                    )
                ],
            )?;
        }
    }
    Ok(())
}

/// Get the default database path
pub fn get_db_path() -> PathBuf {
    let data_dir = dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("qual");

    data_dir.join("data.db")
}

#[cfg(test)]
mod tests {
    use super::{init_schema, run_migrations};
    use crate::db::{get_lead, insert_lead, update_lead_notes, NewLead};
    use rusqlite::Connection;

    #[test]
    fn lead_notes_round_trip_and_can_be_cleared() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let lead_id = insert_lead(
            &conn,
            &NewLead {
                company_name: "Acme".to_string(),
                website: None,
                city: None,
                state: None,
                country: None,
            },
        )
        .unwrap();

        update_lead_notes(&conn, lead_id, "Follow up next Tuesday").unwrap();
        assert_eq!(
            get_lead(&conn, lead_id).unwrap().unwrap().notes.as_deref(),
            Some("Follow up next Tuesday")
        );

        update_lead_notes(&conn, lead_id, "").unwrap();
        assert_eq!(get_lead(&conn, lead_id).unwrap().unwrap().notes, None);
    }

    #[test]
    fn oldest_people_table_is_rebuilt_and_gets_email_source() {
        // Before v0.3.1: lead_id NOT NULL, and none of the later columns' order guaranteed
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE leads (id INTEGER PRIMARY KEY, company_name TEXT NOT NULL);
             CREATE TABLE people (
                id INTEGER PRIMARY KEY AUTOINCREMENT, lead_id INTEGER NOT NULL,
                first_name TEXT NOT NULL, last_name TEXT NOT NULL, email TEXT, title TEXT,
                management_level TEXT, linkedin_url TEXT, year_joined INTEGER,
                person_profile TEXT, research_status TEXT DEFAULT 'pending',
                researched_at INTEGER, user_status TEXT DEFAULT 'new',
                conversation_topics TEXT, conversation_generated_at INTEGER,
                created_at INTEGER NOT NULL);
             INSERT INTO leads VALUES (1, 'Acme');
             INSERT INTO people (lead_id, first_name, last_name, email, created_at)
             VALUES (1, 'Jane', 'Doe', 'jane@acme.org', 5);
             -- what a failed earlier attempt would have left
             CREATE TABLE people_new (id INTEGER);",
        )
        .unwrap();

        run_migrations(&conn).unwrap();
        // A second launch finds nothing left to do
        run_migrations(&conn).unwrap();

        let (email, source): (String, Option<String>) = conn
            .query_row("SELECT email, email_source FROM people", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!((email.as_str(), source), ("jane@acme.org", None));
        conn.execute(
            "INSERT INTO people (first_name, last_name, created_at) VALUES ('No', 'Company', 1)",
            [],
        )
        .expect("lead_id is optional after the rebuild");
    }

    #[test]
    fn existing_leads_table_gets_notes_column() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE leads (id INTEGER PRIMARY KEY, company_name TEXT NOT NULL)",
            [],
        )
        .unwrap();

        run_migrations(&conn).unwrap();

        let has_notes = conn
            .prepare("PRAGMA table_info(leads)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .flatten()
            .any(|column| column == "notes");
        assert!(has_notes);
    }
}
