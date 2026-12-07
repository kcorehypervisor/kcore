//! MailServer rows: one Stalwart deployment on a kcoreOS node.

use rusqlite::{params, OptionalExtension, Row};

use super::Database;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailServerRow {
    pub name: String,
    pub generation: i64,
    pub spec_json: String,
    pub admin_secret_set: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MailServerStatusRow {
    pub name: String,
    pub observed_generation: i64,
    /// `pending`, `applying`, `ready`, `degraded` or `failed`.
    pub phase: String,
    pub message: String,
    pub stalwart_active: bool,
    pub nginx_active: bool,
    pub last_push_error: String,
}

pub const MAIL_TABLES: &str = "CREATE TABLE IF NOT EXISTS mail_servers (
        name TEXT PRIMARY KEY,
        generation INTEGER NOT NULL DEFAULT 1,
        spec_json TEXT NOT NULL,
        admin_secret_set INTEGER NOT NULL DEFAULT 0,
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        updated_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    CREATE TABLE IF NOT EXISTS mail_server_status (
        name TEXT PRIMARY KEY REFERENCES mail_servers(name) ON DELETE CASCADE,
        observed_generation INTEGER NOT NULL DEFAULT 0,
        phase TEXT NOT NULL DEFAULT 'pending',
        message TEXT NOT NULL DEFAULT '',
        stalwart_active INTEGER NOT NULL DEFAULT 0,
        nginx_active INTEGER NOT NULL DEFAULT 0,
        last_push_error TEXT NOT NULL DEFAULT ''
    );";

pub const MAIL_TABLES_DOWN: &str = "DROP TABLE IF EXISTS mail_server_status;
DROP TABLE IF EXISTS mail_servers;";

fn server_row(r: &Row<'_>) -> rusqlite::Result<MailServerRow> {
    Ok(MailServerRow {
        name: r.get(0)?,
        generation: r.get(1)?,
        spec_json: r.get(2)?,
        admin_secret_set: r.get::<_, i64>(3)? != 0,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
    })
}

const SERVER_COLS: &str = "name, generation, spec_json, admin_secret_set, created_at, updated_at";

impl Database {
    pub fn upsert_mail_server(&self, row: &MailServerRow) -> Result<(), rusqlite::Error> {
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT INTO mail_servers (name, generation, spec_json, admin_secret_set, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, COALESCE(NULLIF(?5, ''), datetime('now')), datetime('now'))
             ON CONFLICT(name) DO UPDATE SET
               generation = excluded.generation,
               spec_json = excluded.spec_json,
               admin_secret_set = excluded.admin_secret_set,
               updated_at = datetime('now')",
            params![
                row.name,
                row.generation,
                row.spec_json,
                if row.admin_secret_set { 1 } else { 0 },
                row.created_at
            ],
        )?;
        Ok(())
    }

    pub fn mark_mail_admin_secret_set(&self, name: &str) -> Result<(), rusqlite::Error> {
        let conn = self.lock_conn()?;
        conn.execute(
            "UPDATE mail_servers SET admin_secret_set = 1, updated_at = datetime('now') WHERE name = ?1",
            params![name],
        )?;
        Ok(())
    }

    pub fn get_mail_server(&self, name: &str) -> Result<Option<MailServerRow>, rusqlite::Error> {
        let conn = self.lock_conn()?;
        conn.query_row(
            &format!("SELECT {SERVER_COLS} FROM mail_servers WHERE name = ?1"),
            params![name],
            server_row,
        )
        .optional()
    }

    pub fn get_mail_server_by_node(
        &self,
        node: &str,
    ) -> Result<Option<MailServerRow>, rusqlite::Error> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(&format!("SELECT {SERVER_COLS} FROM mail_servers"))?;
        let rows = stmt.query_map([], server_row)?;
        for row in rows {
            let row = row?;
            if let Ok(spec) = crate::mail_spec::parse_mail_server(&row.spec_json) {
                if spec.node == node {
                    return Ok(Some(row));
                }
            }
        }
        Ok(None)
    }

    pub fn list_mail_servers(&self) -> Result<Vec<MailServerRow>, rusqlite::Error> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {SERVER_COLS} FROM mail_servers ORDER BY name"
        ))?;
        let rows = stmt.query_map([], server_row)?;
        rows.collect()
    }

    pub fn delete_mail_server(&self, name: &str) -> Result<bool, rusqlite::Error> {
        let conn = self.lock_conn()?;
        Ok(conn.execute("DELETE FROM mail_servers WHERE name = ?1", params![name])? > 0)
    }

    pub fn upsert_mail_server_status(
        &self,
        row: &MailServerStatusRow,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT INTO mail_server_status
               (name, observed_generation, phase, message, stalwart_active, nginx_active, last_push_error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(name) DO UPDATE SET
               observed_generation = excluded.observed_generation,
               phase = excluded.phase,
               message = excluded.message,
               stalwart_active = excluded.stalwart_active,
               nginx_active = excluded.nginx_active,
               last_push_error = excluded.last_push_error",
            params![
                row.name,
                row.observed_generation,
                row.phase,
                row.message,
                if row.stalwart_active { 1 } else { 0 },
                if row.nginx_active { 1 } else { 0 },
                row.last_push_error
            ],
        )?;
        Ok(())
    }

    pub fn get_mail_server_status(
        &self,
        name: &str,
    ) -> Result<Option<MailServerStatusRow>, rusqlite::Error> {
        let conn = self.lock_conn()?;
        conn.query_row(
            "SELECT name, observed_generation, phase, message, stalwart_active, nginx_active, last_push_error
             FROM mail_server_status WHERE name = ?1",
            params![name],
            |r| {
                Ok(MailServerStatusRow {
                    name: r.get(0)?,
                    observed_generation: r.get(1)?,
                    phase: r.get(2)?,
                    message: r.get(3)?,
                    stalwart_active: r.get::<_, i64>(4)? != 0,
                    nginx_active: r.get::<_, i64>(5)? != 0,
                    last_push_error: r.get(6)?,
                })
            },
        )
        .optional()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    #[test]
    fn upsert_get_and_secret_flag() {
        let db = Database::open(":memory:").expect("in-memory db");
        let row = MailServerRow {
            name: "mx".into(),
            generation: 1,
            spec_json:
                r#"{"node":"node-a","hostname":"mail.example.com","acme":{"email":"a@b.c"}}"#.into(),
            admin_secret_set: false,
            created_at: String::new(),
            updated_at: String::new(),
        };
        db.upsert_mail_server(&row).unwrap();
        let got = db.get_mail_server("mx").unwrap().unwrap();
        assert!(!got.admin_secret_set);
        assert_eq!(got.generation, 1);
        db.mark_mail_admin_secret_set("mx").unwrap();
        assert!(db.get_mail_server("mx").unwrap().unwrap().admin_secret_set);
        let by_node = db.get_mail_server_by_node("node-a").unwrap().unwrap();
        assert_eq!(by_node.name, "mx");
        assert!(db.delete_mail_server("mx").unwrap());
        assert!(db.get_mail_server("mx").unwrap().is_none());
    }
}
