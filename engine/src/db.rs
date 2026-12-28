use crate::core::{fail, Res};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Mutex;

pub struct Db {
    link: Mutex<Connection>,
}

fn broken(error: rusqlite::Error) -> crate::core::Fail {
    fail(format!("The AEMU database reported: {error}"))
}

impl Db {
    pub fn open(file: Option<&Path>) -> Db {
        let link = match file {
            Some(path) => {
                if let Some(folder) = path.parent() {
                    let _ = std::fs::create_dir_all(folder);
                }
                Connection::open(path).unwrap_or_else(|_| Connection::open_in_memory().expect("could not open a database"))
            }
            None => Connection::open_in_memory().expect("could not open a database"),
        };
        let _ = link.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS docs (kind TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL, changed INTEGER NOT NULL, PRIMARY KEY (kind, id));
             CREATE TABLE IF NOT EXISTS settings (name TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS history (id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, task TEXT NOT NULL, repo TEXT NOT NULL, ok INTEGER NOT NULL, body TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS history_task ON history (task, at);
             CREATE TABLE IF NOT EXISTS stats (day TEXT NOT NULL, repo TEXT NOT NULL, name TEXT NOT NULL, amount INTEGER NOT NULL, PRIMARY KEY (day, repo, name));",
        );
        Db { link: Mutex::new(link) }
    }

    pub fn list(&self, kind: &str) -> Vec<Value> {
        let link = self.link.lock().unwrap();
        let Ok(mut query) = link.prepare("SELECT body FROM docs WHERE kind = ?1 ORDER BY changed, id") else { return Vec::new() };
        let rows = query.query_map(params![kind], |row| row.get::<_, String>(0));
        match rows {
            Ok(found) => found.filter_map(|row| row.ok()).filter_map(|body| serde_json::from_str(&body).ok()).collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn get(&self, kind: &str, id: &str) -> Option<Value> {
        let link = self.link.lock().unwrap();
        link.query_row("SELECT body FROM docs WHERE kind = ?1 AND id = ?2", params![kind, id], |row| row.get::<_, String>(0))
            .ok()
            .and_then(|body| serde_json::from_str(&body).ok())
    }

    pub fn put(&self, kind: &str, id: &str, body: &Value) -> Res<()> {
        let link = self.link.lock().unwrap();
        link.execute(
            "INSERT INTO docs (kind, id, body, changed) VALUES (?1, ?2, ?3, COALESCE((SELECT changed FROM docs WHERE kind = ?1 AND id = ?2), ?4))
             ON CONFLICT (kind, id) DO UPDATE SET body = excluded.body",
            params![kind, id, body.to_string(), chrono::Utc::now().timestamp_millis()],
        )
        .map(|_| ())
        .map_err(broken)
    }

    pub fn remove(&self, kind: &str, id: &str) -> Res<()> {
        let link = self.link.lock().unwrap();
        link.execute("DELETE FROM docs WHERE kind = ?1 AND id = ?2", params![kind, id]).map(|_| ()).map_err(broken)
    }

    pub fn setting(&self, name: &str) -> Option<Value> {
        let link = self.link.lock().unwrap();
        link.query_row("SELECT value FROM settings WHERE name = ?1", params![name], |row| row.get::<_, String>(0))
            .ok()
            .and_then(|value| serde_json::from_str(&value).ok())
    }

    pub fn set_setting(&self, name: &str, value: &Value) -> Res<()> {
        let link = self.link.lock().unwrap();
        link.execute(
            "INSERT INTO settings (name, value) VALUES (?1, ?2) ON CONFLICT (name) DO UPDATE SET value = excluded.value",
            params![name, value.to_string()],
        )
        .map(|_| ())
        .map_err(broken)
    }

    pub fn add_history(&self, at: i64, task: &str, repo: &str, ok: bool, body: &Value) {
        let link = self.link.lock().unwrap();
        let _ = link.execute(
            "INSERT INTO history (at, task, repo, ok, body) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![at, task, repo, ok as i64, body.to_string()],
        );
        let _ = link.execute("DELETE FROM history WHERE id NOT IN (SELECT id FROM history ORDER BY id DESC LIMIT 5000)", []);
    }

    pub fn history(&self, task: &str, limit: i64) -> Vec<Value> {
        let link = self.link.lock().unwrap();
        let text = if task.is_empty() {
            "SELECT id, at, task, repo, ok, body FROM history WHERE ?1 = ?1 ORDER BY id DESC LIMIT ?2"
        } else {
            "SELECT id, at, task, repo, ok, body FROM history WHERE task = ?1 ORDER BY id DESC LIMIT ?2"
        };
        let Ok(mut query) = link.prepare(text) else { return Vec::new() };
        let rows = query.query_map(params![task, limit], |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "at": row.get::<_, i64>(1)?,
                "task": row.get::<_, String>(2)?,
                "repo": row.get::<_, String>(3)?,
                "ok": row.get::<_, i64>(4)? != 0,
                "body": serde_json::from_str::<Value>(&row.get::<_, String>(5)?).unwrap_or(Value::Null)
            }))
        });
        match rows {
            Ok(found) => found.filter_map(|row| row.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn count(&self, repo: &str, name: &str) {
        let day = chrono::Local::now().format("%Y-%m-%d").to_string();
        let link = self.link.lock().unwrap();
        let _ = link.execute(
            "INSERT INTO stats (day, repo, name, amount) VALUES (?1, ?2, ?3, 1) ON CONFLICT (day, repo, name) DO UPDATE SET amount = amount + 1",
            params![day, repo, name],
        );
    }

    pub fn stats(&self, days: i64) -> Vec<Value> {
        let since = (chrono::Local::now() - chrono::Duration::days(days)).format("%Y-%m-%d").to_string();
        let link = self.link.lock().unwrap();
        let Ok(mut query) = link.prepare("SELECT day, repo, name, amount FROM stats WHERE day >= ?1 ORDER BY day DESC, repo, name") else {
            return Vec::new();
        };
        let rows = query.query_map(params![since], |row| {
            Ok(json!({ "day": row.get::<_, String>(0)?, "repo": row.get::<_, String>(1)?, "name": row.get::<_, String>(2)?, "amount": row.get::<_, i64>(3)? }))
        });
        match rows {
            Ok(found) => found.filter_map(|row| row.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }
}
