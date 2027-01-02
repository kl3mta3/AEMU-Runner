use crate::core::{fail, home, items, need_repo, notepad_plus, random_hex, text, Core, Res, SESSION_WORKFLOW};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike};
use reqwest::Method;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

const EVENT_KINDS: [&str; 9] = ["session", "repo", "script", "wait", "saved", "notify", "runner", "hook", "hookout"];
const SETTINGS: [(&str, &str); 8] = [
    ("missed", "\"skip\""),
    ("editor", "\"default\""),
    ("autostart", "false"),
    ("startMinimized", "false"),
    ("downloadsDir", "\"\""),
    ("fps", "\"10\""),
    ("quality", "\"720\""),
    ("keepDays", "0"),
];

pub fn owns(name: &str) -> bool {
    ["task", "saved", "notify", "settings", "device", "history", "stats", "script", "job", "hook", "ntfy"].iter().any(|prefix| name.starts_with(prefix))
}

fn stamp() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn parse_when(when: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(when, "%Y-%m-%dT%H:%M").or_else(|_| NaiveDateTime::parse_from_str(when, "%Y-%m-%dT%H:%M:%S")).ok()
}

fn month_days(year: i32, month: u32) -> u32 {
    let next = if month == 12 { NaiveDate::from_ymd_opt(year + 1, 1, 1) } else { NaiveDate::from_ymd_opt(year, month + 1, 1) };
    next.and_then(|first| first.pred_opt()).map(|last| last.day()).unwrap_or(28)
}

fn runs_on(task: &Value, start: NaiveDate, day: NaiveDate) -> bool {
    if day < start {
        return false;
    }
    if task["repeat"]["on"] != true {
        return day == start;
    }
    match text(&task["repeat"], "kind") {
        "weekly" => day.weekday() == start.weekday(),
        "monthly" => day.day() == start.day().min(month_days(day.year(), day.month())),
        "days" => {
            let today = day.weekday().num_days_from_sunday() as u64;
            items(&task["repeat"], "days").iter().any(|each| each.as_u64() == Some(today))
        }
        _ => true,
    }
}

fn instant(task: &Value, wall: NaiveDateTime) -> Option<i64> {
    match text(task, "zone").parse::<chrono_tz::Tz>() {
        Ok(zone) => zone.from_local_datetime(&wall).earliest().map(|found| found.timestamp_millis()),
        Err(_) => Local.from_local_datetime(&wall).earliest().map(|found| found.timestamp_millis()),
    }
}

fn wall_date(task: &Value, at: DateTime<Local>) -> NaiveDate {
    match text(task, "zone").parse::<chrono_tz::Tz>() {
        Ok(zone) => at.with_timezone(&zone).date_naive(),
        Err(_) => at.date_naive(),
    }
}

pub fn next_after(task: &Value, after: DateTime<Local>) -> Option<i64> {
    if task["timed"] == false {
        return None;
    }
    let start = parse_when(text(task, "when"))?;
    let mut day = start.date().max(wall_date(task, after));
    for _ in 0..800 {
        if runs_on(task, start.date(), day) {
            if let Some(found) = instant(task, day.and_time(start.time())) {
                if found > after.timestamp_millis() {
                    return Some(found);
                }
            }
        }
        if task["repeat"]["on"] != true && day > start.date() {
            return None;
        }
        day = day.succ_opt()?;
    }
    None
}

fn clean_event(given: &Value) -> Option<Value> {
    let kind = text(given, "type");
    if !EVENT_KINDS.contains(&kind) || given.to_string().len() > 400_000 {
        return None;
    }
    let mut event = given.clone();
    let id = text(given, "id");
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        event["id"] = json!(random_hex(6));
    }
    if text(given, "onFail") != "continue" {
        event["onFail"] = json!("stop");
    }
    if !text(given, "repo").is_empty() && need_repo(given).is_err() {
        return None;
    }
    if !text(given, "branch").is_empty() && !crate::core::branch_ok(text(given, "branch")) {
        return None;
    }
    Some(event)
}

fn clock(event: &Value) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(text(event, "at"), "%H:%M").ok()
}

fn until_clock<Z: TimeZone>(now: DateTime<Z>, at: NaiveTime) -> u64 {
    if now.hour() == at.hour() && now.minute() == at.minute() {
        return 0;
    }
    let mut day = now.date_naive();
    for _ in 0..3 {
        if let Some(target) = now.timezone().from_local_datetime(&day.and_time(at)).earliest() {
            let left = target.signed_duration_since(now.clone()).num_milliseconds();
            if left > 0 {
                return left as u64;
            }
        }
        match day.succ_opt() {
            Some(next) => day = next,
            None => break,
        }
    }
    0
}

fn wait_length(task: &Value, event: &Value) -> Result<u64, String> {
    if text(event, "how") == "till" {
        let at = clock(event).ok_or_else(|| "The wait event has no time to wait till".to_string())?;
        return Ok(match text(task, "zone").parse::<chrono_tz::Tz>() {
            Ok(zone) => until_clock(chrono::Utc::now().with_timezone(&zone), at),
            Err(_) => until_clock(Local::now(), at),
        });
    }
    let amount = event["amount"].as_f64().unwrap_or(0.0).max(0.0);
    let scale = match text(event, "unit") {
        "ms" => 1.0,
        "sec" => 1000.0,
        "hour" => 3_600_000.0,
        _ => 60_000.0,
    };
    Ok((amount * scale).min(7.0 * 86_400_000.0) as u64)
}

fn place(event: &Value) -> String {
    let repo = text(event, "repo");
    let branch = text(event, "branch");
    match (repo.is_empty(), branch.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!(" on {branch}"),
        (false, true) => format!(" in {repo}"),
        (false, false) => format!(" in {repo} on {branch}"),
    }
}

fn event_label(event: &Value) -> String {
    let named: String = text(event, "title").chars().take(80).collect();
    if !named.is_empty() {
        return named;
    }
    match text(event, "type") {
        "session" => format!("Session: {}{}", text(event, "workflow"), place(event)),
        "repo" => format!("Repository: {}{}", text(event, "op"), place(event)),
        "script" => format!("Script: {}", std::path::Path::new(text(event, "path")).file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default()),
        "wait" if text(event, "how") == "till" => format!("Wait till {}", text(event, "at")),
        "wait" => format!("Wait {} {}", event["amount"], text(event, "unit")),
        "notify" => "Notify".to_string(),
        "saved" => "Saved Event".to_string(),
        "runner" => "Runner".to_string(),
        "hook" => "Webhook: wait for a call".to_string(),
        "hookout" => "Webhook: call another system".to_string(),
        other => other.to_string(),
    }
}

fn script_folder() -> std::path::PathBuf {
    home().join(".aemu").join("scripts")
}

impl Core {
    pub(crate) async fn extra(&self, name: &str, body: &Value) -> Res {
        match name {
            "taskList" => {
                let waiting: Vec<Value> = hooks().waiting.values().map(|held| json!({ "task": held["task"], "label": held["label"], "since": held["since"], "until": held["until"] })).collect();
                Ok(json!({ "tasks": self.db.list("task"), "running": self.running(), "waiting": waiting }))
            }
            "taskPass" => {
                hooks().pass.insert(text(body, "id").to_string());
                Ok(json!({}))
            }
            name if name.starts_with("hook") => self.hook_op(name, body).await,
            "ntfyPublish" | "ntfyTopic" => self.ntfy_op(name, body).await,
            "taskSave" => self.task_save(body),
            "taskDelete" => {
                self.db.remove("task", text(body, "id"))?;
                Ok(json!({}))
            }
            "taskCopy" => self.task_copy(body),
            "taskRun" => self.task_run(body),
            "taskStop" => {
                self.busy.lock().unwrap().insert(format!("stop:{}", text(body, "id")));
                Ok(json!({}))
            }
            "taskConfirm" => {
                let id = text(body, "id");
                let mut task = self.db.get("task", id).ok_or_else(|| fail("That task was removed"))?;
                task["confirmed"] = json!(true);
                self.db.put("task", id, &task)?;
                Ok(task)
            }
            "savedList" => Ok(Value::Array(self.db.list("saved"))),
            "savedSave" => self.saved_save(body),
            "savedDelete" => {
                self.db.remove("saved", text(body, "id"))?;
                Ok(json!({}))
            }
            "taskExport" => self.task_export(body).await,
            "taskImport" => self.task_import(body).await,
            "savedExport" => self.saved_export(body).await,
            "savedImport" => self.saved_import().await,
            "notifyList" => Ok(self.notify_list()),
            "notifySave" => self.notify_saved(body).await,
            "notifyDelete" => self.notify_delete(body),
            "notifyTest" => self.notify_test(body).await,
            "settingsGet" => Ok(self.settings()),
            "settingsSet" => self.settings_set(body),
            "settingsPickFolder" => self.pick_folder().await,
            "settingsPickEditor" => self.pick_file("Choose your editor").await,
            "deviceList" => Ok(Value::Array(self.db.list("device"))),
            "deviceRevoke" => {
                self.db.remove("device", text(body, "id"))?;
                Ok(json!({}))
            }
            "historyList" => Ok(Value::Array(self.db.history(text(body, "task"), body["limit"].as_i64().unwrap_or(200).clamp(1, 1000)))),
            "statsList" => Ok(Value::Array(self.db.stats(body["days"].as_i64().unwrap_or(30).clamp(1, 366)))),
            "scriptPick" => self.pick_file("Choose a script").await,
            "scriptSave" => self.script_save(body),
            "scriptRead" => self.script_read(body),
            "jobStart" => self.job_start(body),
            "jobStatus" => Ok(self.jobs.lock().unwrap().get(text(body, "job")).cloned().unwrap_or_else(|| json!({ "done": true, "ok": false, "text": "The runner lost track of that event. It may have restarted." }))),
            "jobStop" => {
                self.busy.lock().unwrap().insert(format!("stop:{}", text(body, "task")));
                Ok(json!({}))
            }
            _ => Err(crate::core::Fail { status: 404, message: "Not found".into() }),
        }
    }

    pub(crate) fn materialize(&self, mut event: Value) -> Value {
        if text(&event, "type") != "script" || !event["scriptBody"].is_string() {
            return event;
        }
        let given = text(&event, "scriptName");
        let safe: String = given.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' }).take(80).collect();
        let name = if safe.is_empty() || safe.starts_with('.') { format!("script-{}.sh", random_hex(4)) } else { safe };
        let target = script_folder().join(&name);
        let _ = std::fs::create_dir_all(script_folder());
        if std::fs::write(&target, event["scriptBody"].as_str().unwrap_or("")).is_ok() {
            event["path"] = json!(target.to_string_lossy());
        }
        if let Some(fields) = event.as_object_mut() {
            fields.remove("scriptBody");
        }
        event
    }

    fn job_start(&self, body: &Value) -> Res {
        let me = self.arc().ok_or_else(|| fail("The runner is still starting"))?;
        let task = body["task"].clone();
        need_repo(&task)?;
        let event = clean_event(&body["event"]).map(|event| self.materialize(event)).ok_or_else(|| fail("The runner does not know that kind of event"))?;
        if ["saved", "runner"].contains(&text(&event, "type")) {
            return Err(fail("That event cannot be sent to a runner"));
        }
        let job = random_hex(8);
        {
            let mut jobs = self.jobs.lock().unwrap();
            if jobs.len() > 500 {
                jobs.retain(|_, found| found["done"] != true);
            }
            let label = if text(&event, "title").is_empty() { event_label(&event) } else { text(&event, "title").to_string() };
            jobs.insert(job.clone(), json!({ "done": false, "task": text(&task, "id"), "name": text(&task, "name"), "label": label, "started": chrono::Utc::now().timestamp_millis() }));
        }
        let id = job.clone();
        tokio::spawn(async move {
            let outcome = me.run_event(&task, &event).await;
            let found = match outcome {
                Ok(said) => json!({ "done": true, "ok": true, "text": said }),
                Err(said) => json!({ "done": true, "ok": false, "text": said }),
            };
            me.jobs.lock().unwrap().insert(id, found);
            me.busy.lock().unwrap().remove(&format!("stop:{}", text(&task, "id")));
        });
        Ok(json!({ "job": job }))
    }

    pub(crate) async fn runner_copy(&self, repo: &str) -> Result<(), String> {
        if !self.is_runner() || self.clone_path(repo).is_some() {
            return Ok(());
        }
        let dest = home().join(".aemu").join("repos").join(repo.replace('/', "__"));
        if dest.join(".git").exists() {
            self.remember_clone(repo, &dest);
            return Ok(());
        }
        let _ = std::fs::create_dir_all(&dest);
        let ctx = self.git_ctx(dest.clone()).map_err(|error| error.message)?;
        let url = format!("https://github.com/{repo}.git");
        tokio::task::spawn_blocking(move || crate::git::clone(&ctx, &url))
            .await
            .map_err(|_| "The clone did not finish".to_string())?
            .map_err(|error| format!("The runner could not clone {repo}: {}", error.message))?;
        self.remember_clone(repo, &dest);
        Ok(())
    }

    fn running(&self) -> Vec<String> {
        self.busy.lock().unwrap().iter().filter(|id| !id.starts_with("stop:")).cloned().collect()
    }

    fn task_save(&self, body: &Value) -> Res {
        let given = body.get("task").cloned().unwrap_or(Value::Null);
        let repo = need_repo(&given)?;
        let name: String = text(&given, "name").chars().take(80).collect();
        if name.is_empty() {
            return Err(fail("Give the task a name"));
        }
        let when = text(&given, "when");
        let timed = given["timed"] != false;
        if timed && parse_when(when).is_none() {
            return Err(fail("Pick the date and time for the task"));
        }
        let watch = &given["watch"];
        let watch = json!({
            "on": watch["on"] == true,
            "what": if WATCH_KINDS.contains(&text(watch, "what")) { text(watch, "what") } else { "push" },
            "branch": if crate::core::branch_ok(text(watch, "branch")) { text(watch, "branch") } else { "" },
            "workflow": text(watch, "workflow").chars().filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c)).take(100).collect::<String>(),
            "result": if ["success", "failure"].contains(&text(watch, "result")) { text(watch, "result") } else { "any" }
        });
        let repeat_on = given["repeat"]["on"] == true;
        let kind = text(&given["repeat"], "kind");
        let days: Vec<u64> = items(&given["repeat"], "days").iter().filter_map(Value::as_u64).filter(|day| *day < 7).collect();
        if repeat_on && !["daily", "weekly", "monthly", "days"].contains(&kind) {
            return Err(fail("Choose how the task repeats"));
        }
        if repeat_on && kind == "days" && days.is_empty() {
            return Err(fail("Tick at least one day of the week"));
        }
        let events: Vec<Value> = items(&given, "events").iter().filter_map(clean_event).map(|event| self.materialize(event)).collect();
        if events.is_empty() {
            return Err(fail("Add at least one event to the task"));
        }
        let mut id = text(&given, "id").to_string();
        let before = if id.is_empty() { None } else { self.db.get("task", &id) };
        if before.is_none() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
            id = random_hex(8);
        }
        let origin = before.as_ref().map(|old| text(old, "origin").to_string()).filter(|old| !old.is_empty()).unwrap_or_else(|| "desktop".to_string());
        let mut task = json!({
            "id": id,
            "name": name,
            "repo": repo,
            "branch": text(&given, "branch"),
            "when": when,
            "timed": timed,
            "watch": watch,
            "zone": if text(&given, "zone").parse::<chrono_tz::Tz>().is_ok() { text(&given, "zone") } else { "" },
            "repeat": { "on": repeat_on, "kind": if repeat_on { kind } else { "" }, "days": days },
            "enabled": given["enabled"].as_bool().unwrap_or(true),
            "events": events,
            "origin": origin,
            "confirmed": before.as_ref().map(|old| old["confirmed"] == true).unwrap_or(true),
            "created": before.as_ref().and_then(|old| old["created"].as_i64()).unwrap_or_else(stamp),
            "last": before.as_ref().map(|old| old["last"].clone()).unwrap_or(Value::Null)
        });
        task["next"] = json!(next_after(&task, Local::now()).unwrap_or(0));
        self.db.put("task", &id, &task)?;
        Ok(task)
    }

    fn task_copy(&self, body: &Value) -> Res {
        let mut task = self.db.get("task", text(body, "id")).ok_or_else(|| fail("That task was removed"))?;
        let id = random_hex(8);
        task["id"] = json!(id);
        task["name"] = json!(format!("{} (copy)", text(&task, "name")).chars().take(80).collect::<String>());
        task["created"] = json!(stamp());
        task["last"] = Value::Null;
        task["origin"] = json!("desktop");
        task["confirmed"] = json!(true);
        task["next"] = json!(next_after(&task, Local::now()).unwrap_or(0));
        self.db.put("task", &id, &task)?;
        Ok(task)
    }

    fn task_run(&self, body: &Value) -> Res {
        let id = text(body, "id").to_string();
        let task = self.db.get("task", &id).ok_or_else(|| fail("That task was removed"))?;
        let me = self.arc().ok_or_else(|| fail("AEMU is still starting"))?;
        if !self.busy.lock().unwrap().insert(id) {
            return Err(fail("That task is already running"));
        }
        tokio::spawn(run_task(me, task, "Started by hand".to_string()));
        Ok(json!({}))
    }

    fn saved_save(&self, body: &Value) -> Res {
        let given = body.get("saved").cloned().unwrap_or(Value::Null);
        let event = clean_event(&given["event"]).ok_or_else(|| fail("That event cannot be saved"))?;
        if text(&event, "type") == "saved" {
            return Err(fail("A Saved Event cannot contain another Saved Event"));
        }
        let name: String = text(&given, "name").chars().take(80).collect();
        if name.is_empty() {
            return Err(fail("Give the Saved Event a name"));
        }
        let mut id = text(&given, "id").to_string();
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) || (body["copy"] == true) {
            id = random_hex(8);
        }
        let saved = json!({ "id": id, "name": name, "event": event });
        self.db.put("saved", &id, &saved)?;
        Ok(saved)
    }

    fn export_events(&self, events: Vec<Value>, notes: &mut Vec<String>) -> Vec<Value> {
        let mut made = Vec::new();
        for given in events {
            let mut event = if text(&given, "type") == "saved" {
                match self.db.get("saved", text(&given, "saved")) {
                    Some(saved) => {
                        let mut inner = saved["event"].clone();
                        inner["onFail"] = given["onFail"].clone();
                        if given["off"] == true {
                            inner["off"] = json!(true);
                        }
                        if text(&inner, "title").is_empty() {
                            inner["title"] = saved["name"].clone();
                        }
                        inner
                    }
                    None => {
                        notes.push("A Saved Event this task used was removed, so it is not in the file.".into());
                        continue;
                    }
                }
            } else {
                given
            };
            let label = event_label(&event);
            let mut fill: Vec<&str> = Vec::new();
            match text(&event, "type") {
                "script" => {
                    let path = std::path::PathBuf::from(text(&event, "path"));
                    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("script.sh").to_string();
                    match std::fs::read_to_string(&path) {
                        Ok(found) if found.len() <= 400_000 => event["scriptBody"] = json!(found),
                        _ => {
                            fill.push("script");
                            notes.push(format!("The script of \"{label}\" could not be read here, so the file has the event without its script."));
                        }
                    }
                    event["scriptName"] = json!(name);
                }
                "hookout" => {
                    if !text(&event, "headerValue").is_empty() {
                        fill.push("headerValue");
                    }
                }
                "hook" => {
                    if !items(&event, "keys").is_empty() {
                        fill.push("keys");
                    }
                }
                "notify" => {
                    let name = self.db.get("notify", text(&event, "dest")).map(|dest| if text(&dest, "name").is_empty() { text(&dest, "type").to_string() } else { text(&dest, "name").to_string() }).unwrap_or_default();
                    event["destName"] = json!(name);
                }
                "runner" => {
                    let name = self.db.get("runner", text(&event, "runner")).map(|runner| text(&runner, "name").to_string()).unwrap_or_default();
                    event["runnerName"] = json!(name);
                    let inner = self.export_events(items(&event, "events"), notes);
                    event["events"] = Value::Array(inner);
                }
                _ => {}
            }
            if let Some(fields) = event.as_object_mut() {
                for gone in ["id", "path", "headerValue", "keys", "dest", "runner", "collapsed", "env"] {
                    fields.remove(gone);
                }
                if !fill.is_empty() {
                    fields.insert("fill".into(), json!(fill));
                }
            }
            made.push(event);
        }
        made
    }

    async fn task_export(&self, body: &Value) -> Res {
        let task = if body["task"].is_object() { body["task"].clone() } else { self.db.get("task", text(body, "id")).ok_or_else(|| fail("That Scheduled Task was removed"))? };
        let mut notes = Vec::new();
        let events = self.export_events(items(&task, "events"), &mut notes);
        let mut kept = serde_json::Map::new();
        for field in ["name", "repo", "branch", "when", "timed", "repeat", "watch", "zone"] {
            if !task[field].is_null() {
                kept.insert(field.into(), task[field].clone());
            }
        }
        kept.insert("events".into(), Value::Array(events));
        let file = json!({ "aemu": "task", "version": 1, "exported": chrono::Utc::now().to_rfc3339(), "task": Value::Object(kept) });
        let written = serde_json::to_string_pretty(&file).unwrap_or_default();
        let safe: String = text(&task, "name").chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).take(60).collect();
        let name = format!("{}.aemu-task.json", if safe.is_empty() { "task".to_string() } else { safe });
        if self.dev || body["asText"] == true {
            return Ok(json!({ "text": written, "name": name, "notes": notes }));
        }
        let picked = crate::dialogs::save_file("Export this Scheduled Task", &name).await;
        let Some(target) = picked else { return Ok(json!({ "cancelled": true })) };
        std::fs::write(&target, written)?;
        Ok(json!({ "file": target.to_string_lossy(), "notes": notes }))
    }

    fn import_events(&self, given: Vec<Value>, notes: &mut Vec<String>, scripts: &mut usize, nested: bool) -> Res<Vec<Value>> {
        let mut made = Vec::new();
        for raw in given {
            let mut event = clean_event(&raw).ok_or_else(|| fail("The file has an event of a kind this copy of AEMU does not know. It may come from a newer version."))?;
            event["id"] = json!(random_hex(6));
            let label = event_label(&event);
            let fill: Vec<String> = items(&event, "fill").iter().filter_map(|each| each.as_str().map(String::from)).collect();
            match text(&event, "type") {
                "saved" => return Err(fail("The file refers to a Saved Event, which a task file cannot carry.")),
                "script" => {
                    let body = event["scriptBody"].as_str().map(String::from);
                    match body {
                        Some(found) if found.len() <= 400_000 => {
                            let given = text(&event, "scriptName");
                            let safe: String = given.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' }).take(80).collect();
                            let name = if safe.is_empty() || safe.starts_with('.') { format!("script-{}.sh", random_hex(4)) } else { safe };
                            let folder = script_folder();
                            let _ = std::fs::create_dir_all(&folder);
                            let mut target = folder.join(&name);
                            if target.exists() && std::fs::read_to_string(&target).map(|old| old != found).unwrap_or(true) {
                                let (stem, ending) = match name.rsplit_once('.') {
                                    Some((stem, ending)) => (stem.to_string(), format!(".{ending}")),
                                    None => (name.clone(), String::new()),
                                };
                                target = folder.join(format!("{stem}-imported-{}{ending}", random_hex(3)));
                            }
                            std::fs::write(&target, found)?;
                            event["path"] = json!(target.to_string_lossy());
                            *scripts += 1;
                        }
                        Some(_) => return Err(fail("A script in the file is too long.")),
                        None => notes.push(format!("\"{label}\" came without its script. Choose a script for it.")),
                    }
                }
                "hookout" => {
                    if fill.iter().any(|each| each == "headerValue") {
                        notes.push(format!("\"{label}\" sends a key or token with its call. It was left out of the file, so enter the header value again."));
                    }
                }
                "hook" => {
                    if fill.iter().any(|each| each == "keys") {
                        notes.push(format!("\"{label}\" was limited to certain webhook keys. Keys are not in the file, so it now accepts any allowed key. Choose keys again if you want that limit."));
                    }
                }
                "notify" => {
                    let wanted = text(&event, "destName").to_string();
                    let found = self.db.list("notify").into_iter().find(|dest| !wanted.is_empty() && (text(dest, "name") == wanted || (text(dest, "name").is_empty() && text(dest, "type") == wanted)));
                    match found {
                        Some(dest) => event["dest"] = dest["id"].clone(),
                        None => notes.push(format!("\"{label}\" used the notification \"{wanted}\", which is not set up here. Choose one for it.")),
                    }
                }
                "runner" => {
                    if nested {
                        return Err(fail("The file has a runner block inside a runner block."));
                    }
                    let wanted = text(&event, "runnerName").to_string();
                    match self.db.list("runner").into_iter().find(|runner| !wanted.is_empty() && text(runner, "name") == wanted) {
                        Some(runner) => event["runner"] = runner["id"].clone(),
                        None => notes.push(format!("A runner block used the runner \"{wanted}\", which is not added here. Choose a runner for it.")),
                    }
                    let inner = self.import_events(items(&event, "events"), notes, scripts, true)?;
                    event["events"] = Value::Array(inner);
                }
                _ => {}
            }
            if let Some(fields) = event.as_object_mut() {
                for gone in ["fill", "scriptBody", "scriptName", "destName", "runnerName", "headerValue", "keys", "env"] {
                    if gone == "scriptName" && !fields.contains_key("path") {
                        continue;
                    }
                    fields.remove(gone);
                }
            }
            made.push(event);
        }
        Ok(made)
    }

    async fn task_import(&self, body: &Value) -> Res {
        let written = match body["text"].as_str() {
            Some(given) => given.to_string(),
            None => {
                if self.dev {
                    return Err(fail("Importing from a file needs the desktop app"));
                }
                let picked = crate::dialogs::pick_file("Import a Scheduled Task", Some(("AEMU Scheduled Task", &["json"]))).await;
                let Some(file) = picked else { return Ok(json!({ "cancelled": true })) };
                if std::fs::metadata(&file).map(|found| found.len()).unwrap_or(0) > 2_000_000 {
                    return Err(fail("That file is too large to be an AEMU Scheduled Task"));
                }
                std::fs::read_to_string(&file)?
            }
        };
        if written.len() > 2_000_000 {
            return Err(fail("That file is too large to be an AEMU Scheduled Task"));
        }
        let found: Value = serde_json::from_str(&written).map_err(|_| fail("That file is not an AEMU Scheduled Task"))?;
        if found["aemu"] != "task" || !found["task"].is_object() {
            return Err(fail("That file is not an AEMU Scheduled Task"));
        }
        if found["version"].as_u64().unwrap_or(0) > 1 {
            return Err(fail("That file was made by a newer version of AEMU. Update AEMU to import it."));
        }
        let given = &found["task"];
        if items(given, "events").is_empty() {
            return Err(fail("The task in that file has no events"));
        }
        let mut notes = Vec::new();
        let mut scripts = 0usize;
        let events = self.import_events(items(given, "events"), &mut notes, &mut scripts, false)?;
        let mut kept = serde_json::Map::new();
        kept.insert("id".into(), json!(""));
        let name: String = text(given, "name").chars().take(80).collect();
        kept.insert("name".into(), json!(name));
        let repo = if need_repo(given).is_ok() { text(given, "repo") } else { "" };
        kept.insert("repo".into(), json!(repo));
        let branch = if crate::core::branch_ok(text(given, "branch")) { text(given, "branch") } else { "" };
        kept.insert("branch".into(), json!(branch));
        kept.insert("when".into(), json!(text(given, "when")));
        kept.insert("timed".into(), json!(given["timed"] != false));
        kept.insert("repeat".into(), if given["repeat"].is_object() { given["repeat"].clone() } else { json!({ "on": false, "kind": "daily", "days": [] }) });
        if given["watch"].is_object() {
            kept.insert("watch".into(), given["watch"].clone());
        }
        kept.insert("enabled".into(), json!(true));
        kept.insert("events".into(), Value::Array(events));
        Ok(json!({ "task": Value::Object(kept), "notes": notes, "scripts": scripts }))
    }

    async fn saved_export(&self, body: &Value) -> Res {
        let saved = self.db.get("saved", text(body, "id")).ok_or_else(|| fail("That Saved Event was removed"))?;
        if self.dev {
            return Ok(json!({ "text": serde_json::to_string_pretty(&saved).unwrap_or_default() }));
        }
        let safe: String = text(&saved, "name").chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
        let picked = crate::dialogs::save_file("Back up this Saved Event", &format!("{safe}.aemu-event.json")).await;
        let Some(file) = picked else { return Ok(json!({ "cancelled": true })) };
        std::fs::write(&file, serde_json::to_string_pretty(&saved).unwrap_or_default())?;
        Ok(json!({ "file": file.to_string_lossy() }))
    }

    async fn saved_import(&self) -> Res {
        if self.dev {
            return Err(fail("Restoring from a file needs the desktop app"));
        }
        let picked = crate::dialogs::pick_file("Restore a Saved Event", Some(("AEMU Saved Event", &["json"]))).await;
        let Some(file) = picked else { return Ok(json!({ "cancelled": true })) };
        let found: Value = serde_json::from_str(&std::fs::read_to_string(&file)?).map_err(|_| fail("That file is not an AEMU Saved Event"))?;
        self.saved_save(&json!({ "saved": { "name": text(&found, "name"), "event": found["event"] }, "copy": true }))
    }

    pub(crate) fn settings(&self) -> Value {
        let mut all = serde_json::Map::new();
        for (name, default) in SETTINGS {
            all.insert(name.to_string(), self.db.setting(name).unwrap_or_else(|| serde_json::from_str(default).unwrap_or(Value::Null)));
        }
        all.insert("secrets".into(), json!(self.store.kind()));
        all.insert("notepadPlus".into(), json!(notepad_plus().is_some()));
        all.insert("downloadsNow".into(), json!(self.downloads().to_string_lossy()));
        all.insert("notifyKinds".into(), json!(crate::notify::KINDS));
        all.insert("triggers".into(), json!(crate::notify::TRIGGERS));
        Value::Object(all)
    }

    fn settings_set(&self, body: &Value) -> Res {
        let Some(given) = body.as_object() else { return Err(fail("Nothing to change")) };
        for (name, value) in given {
            let allowed = match name.as_str() {
                "missed" => matches!(value.as_str(), Some("skip") | Some("run") | Some("notify")),
                "editor" | "downloadsDir" => value.as_str().map(|text| text.len() < 400).unwrap_or(false),
                "autostart" | "startMinimized" => value.is_boolean(),
                "fps" => matches!(value.as_str(), Some("1") | Some("2") | Some("5") | Some("8") | Some("10") | Some("12") | Some("15") | Some("18") | Some("20")),
                "quality" => matches!(value.as_str(), Some("360") | Some("480") | Some("720") | Some("1080")),
                "keepDays" => value.as_u64().map(|days| days <= 3650).unwrap_or(false),
                _ => false,
            };
            if !allowed {
                return Err(fail(format!("That is not a valid value for {name}")));
            }
            self.db.set_setting(name, value)?;
            if name == "autostart" && !self.dev {
                self.autostart(value == &json!(true))?;
            }
        }
        Ok(self.settings())
    }

    fn autostart(&self, on: bool) -> Res<()> {
        crate::dialogs::autostart(on).map_err(|error| fail(format!("Could not change the start-up setting: {error}")))
    }

    async fn pick_folder(&self) -> Res {
        if self.dev {
            return Err(fail("Choosing a folder needs the desktop app"));
        }
        match crate::dialogs::pick_folder("Choose a folder").await {
            Some(folder) => Ok(json!({ "path": folder.to_string_lossy() })),
            None => Ok(json!({ "cancelled": true })),
        }
    }

    async fn pick_file(&self, title: &str) -> Res {
        if self.dev {
            return Err(fail("Choosing a file needs the desktop app"));
        }
        match crate::dialogs::pick_file(title, None).await {
            Some(file) => Ok(json!({ "path": file.to_string_lossy() })),
            None => Ok(json!({ "cancelled": true })),
        }
    }

    fn script_save(&self, body: &Value) -> Res {
        let given = text(body, "name");
        let safe: String = given.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' }).take(80).collect();
        if safe.is_empty() || safe.starts_with('.') {
            return Err(fail("Give the script a file name, such as build.ps1"));
        }
        let content = body["text"].as_str().unwrap_or("");
        if content.len() > 400_000 {
            return Err(fail("That script is too long"));
        }
        let target = match body["path"].as_str().filter(|path| !path.is_empty()) {
            Some(path) => std::path::PathBuf::from(path),
            None => script_folder().join(&safe),
        };
        if !target.starts_with(script_folder()) {
            return Err(fail("AEMU only edits scripts in its own scripts folder"));
        }
        std::fs::create_dir_all(script_folder())?;
        std::fs::write(&target, content)?;
        Ok(json!({ "path": target.to_string_lossy() }))
    }

    fn script_read(&self, body: &Value) -> Res {
        let path = std::path::PathBuf::from(text(body, "path"));
        let size = std::fs::metadata(&path).map(|found| found.len()).map_err(|_| fail("That script file was not found"))?;
        if size > 400_000 {
            return Err(fail("That script is too long to edit here"));
        }
        Ok(json!({ "text": std::fs::read_to_string(&path)?, "editable": path.starts_with(script_folder()), "path": path.to_string_lossy() }))
    }

    fn live_inputs(&self, event: &Value, inputs: &mut serde_json::Map<String, Value>) {
        let supports: Vec<String> = items(event, "supports").iter().filter_map(|name| name.as_str().map(String::from)).collect();
        let has = |name: &str| supports.iter().any(|each| each == name);
        let video = event["video"] == true;
        let shots = event["shots"] == true;
        if has("mode") {
            inputs.insert("mode".into(), json!(if video || shots { "stream" } else { "headless" }));
        }
        if has("minutes") {
            inputs.insert("minutes".into(), json!(event["minutes"].as_u64().unwrap_or(1).clamp(1, 30).to_string()));
        }
        if has("fps") {
            inputs.insert("fps".into(), json!(text(event, "fps")));
        }
        if has("quality") {
            inputs.insert("quality".into(), json!(text(event, "quality")));
        }
        if has("shots") {
            inputs.insert("shots".into(), json!(if shots { text(event, "shotsEvery").to_string() } else { "0".to_string() }));
        }
        if has("record") {
            inputs.insert("record".into(), json!(if video { "1" } else { "0" }));
        }
        if has("aemu") {
            crate::core::live_pack(inputs);
        }
    }

    async fn session_event(&self, task: &Value, event: &Value) -> Result<String, String> {
        let repo = text(task, "repo").to_string();
        let workflow = text(event, "workflow").to_string();
        if workflow.is_empty() {
            return Err("No action was chosen for this session".into());
        }
        let branch = if text(task, "branch").is_empty() {
            let info = self.repo(&json!({ "repo": repo })).await.map_err(|error| error.message)?;
            info["defaultBranch"].as_str().unwrap_or("main").to_string()
        } else {
            text(task, "branch").to_string()
        };
        let mut note = String::new();
        if workflow == SESSION_WORKFLOW {
            let info = self.repo(&json!({ "repo": repo })).await.map_err(|error| error.message)?;
            if info["sessionInstalled"] != true {
                self.install(&json!({ "repo": repo })).await.map_err(|error| format!("Could not add the AEMU session action: {}", error.message))?;
                note = "AEMU updated its session action in the repository first. ".to_string();
                tokio::time::sleep(std::time::Duration::from_secs(6)).await;
            }
        }
        let mut inputs = event["inputs"].as_object().cloned().unwrap_or_default();
        self.live_inputs(event, &mut inputs);
        let since = chrono::Utc::now();
        let payload = json!({ "repo": repo, "workflow": workflow, "ref": branch, "inputs": inputs, "tracked": true });
        let mut started = Err("The action did not start".to_string());
        for _ in 0..6 {
            match self.start(&payload).await {
                Ok(_) => {
                    started = Ok(());
                    break;
                }
                Err(error) => {
                    started = Err(error.message);
                    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
                }
            }
        }
        started?;
        let limit = event["timeoutMin"].as_u64().unwrap_or(60).clamp(1, 360);
        let run = self.watch_run(&repo, &workflow, since, limit).await?;
        let name = run["name"].as_str().unwrap_or("The run").to_string();
        let mut saved = 0;
        if event["download"] == true {
            for artifact in items(&run, "artifacts") {
                if artifact["expired"] == true {
                    continue;
                }
                if self.download(&json!({ "repo": repo, "id": artifact["id"], "name": artifact["name"] })).await.is_ok() {
                    saved += 1;
                }
            }
        }
        let kept = if saved > 0 { format!(" {saved} build(s) downloaded.") } else { String::new() };
        if run["conclusion"] == "success" {
            Ok(format!("{note}{name} succeeded.{kept}"))
        } else {
            Err(format!("{note}{name} ended as {}.{kept}", run["conclusion"].as_str().unwrap_or("unknown")))
        }
    }

    pub(crate) async fn watch_run(&self, repo: &str, workflow: &str, since: DateTime<chrono::Utc>, limit_min: u64) -> Result<Value, String> {
        let list = format!("/repos/{repo}/actions/workflows/{workflow}/runs?event=workflow_dispatch&per_page=10");
        let mut id = 0u64;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            let Ok(found) = self.gh(Method::GET, &list, None).await else { continue };
            let mut fresh: Vec<(DateTime<chrono::Utc>, u64)> = items(&found, "workflow_runs")
                .iter()
                .filter_map(|run| {
                    let made = DateTime::parse_from_rfc3339(run["created_at"].as_str()?).ok()?.with_timezone(&chrono::Utc);
                    (made >= since - Duration::seconds(10)).then_some((made, run["id"].as_u64()?))
                })
                .collect();
            fresh.sort();
            if let Some((_, first)) = fresh.first() {
                id = *first;
                break;
            }
        }
        if id == 0 {
            return Err("The run did not appear on GitHub within two minutes".into());
        }
        let ends = std::time::Instant::now() + std::time::Duration::from_secs(limit_min * 60);
        loop {
            if let Ok(run) = self.gh(Method::GET, &format!("/repos/{repo}/actions/runs/{id}"), None).await {
                if run["status"] == "completed" {
                    let builds = self.gh(Method::GET, &format!("/repos/{repo}/actions/runs/{id}/artifacts?per_page=100"), None).await.unwrap_or(Value::Null);
                    let artifacts: Vec<Value> = items(&builds, "artifacts")
                        .into_iter()
                        .filter(|build| !build["name"].as_str().unwrap_or("").starts_with("aemu-answer-"))
                        .map(|build| json!({ "id": build["id"], "name": build["name"], "expired": build["expired"], "size": build["size_in_bytes"] }))
                        .collect();
                    let title = if run["display_title"].is_string() { run["display_title"].clone() } else { run["name"].clone() };
                    let name = title.as_str().unwrap_or("Run").to_string();
                    if run["conclusion"] == "success" {
                        self.fire("run_success", repo, "Run succeeded", &format!("{name} in {repo} succeeded."));
                        if !artifacts.is_empty() {
                            self.fire("build_success", repo, "Build ready", &format!("{name} in {repo} produced {} build(s).", artifacts.len()));
                        }
                        self.db.count(repo, "run_success");
                    } else {
                        self.fire("workflow_error", repo, "Run failed", &format!("{name} in {repo} ended as {}.", run["conclusion"].as_str().unwrap_or("unknown")));
                        self.db.count(repo, "run_failed");
                    }
                    return Ok(json!({ "id": id, "name": name, "conclusion": run["conclusion"], "url": run["html_url"], "artifacts": artifacts }));
                }
            }
            if std::time::Instant::now() > ends {
                return Err(format!("The run was still going after {limit_min} minutes, so the task stopped waiting"));
            }
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        }
    }

    async fn repo_event(&self, task: &Value, event: &Value) -> Result<String, String> {
        let repo = text(task, "repo").to_string();
        self.runner_copy(&repo).await?;
        if self.clone_path(&repo).is_none() {
            return Err(format!("{repo} is not on this PC. Clone it on the Repo tab first."));
        }
        let status = self.git("gitStatus", &json!({ "repo": repo })).await.map_err(|error| error.message)?;
        if status["busy"] == true {
            return Err("The repository is in the middle of a merge. Finish or abort it first.".into());
        }
        let want = text(event, "branch").to_string();
        let was = text(&status, "branch").to_string();
        if want.is_empty() || want == was {
            return self.repo_work(&repo, event, &status).await;
        }
        if !items(&status, "files").is_empty() {
            return Err(format!("The repository has changes that are not committed, so AEMU did not switch it to {want}."));
        }
        if was.is_empty() {
            return Err(format!("The repository is not on a branch, so AEMU did not switch it to {want}."));
        }
        let go = json!({ "repo": repo, "name": want });
        if self.git("gitCheckout", &go).await.is_err() {
            let _ = self.git("gitFetch", &json!({ "repo": repo })).await;
            self.git("gitCheckout", &go).await.map_err(|error| format!("Could not switch to {want}: {}", error.message))?;
        }
        let outcome = match self.git("gitStatus", &json!({ "repo": repo })).await {
            Ok(fresh) => self.repo_work(&repo, event, &fresh).await,
            Err(error) => Err(error.message),
        };
        let back = self.git("gitCheckout", &json!({ "repo": repo, "name": was })).await;
        let tail = match back {
            Ok(_) => format!(" Done on {want}; the repository is back on {was}."),
            Err(error) => format!(" The repository was left on {want} because it could not go back to {was}: {}", error.message),
        };
        match outcome {
            Ok(said) => Ok(format!("{said}{tail}")),
            Err(said) => Err(format!("{said}{tail}")),
        }
    }

    async fn repo_work(&self, repo: &str, event: &Value, status: &Value) -> Result<String, String> {
        let repo = repo.to_string();
        let op = text(event, "op");
        match op {
            "push" => {
                self.git("gitPush", &json!({ "repo": repo })).await.map_err(|error| error.message)?;
                Ok("Pushed to GitHub.".into())
            }
            "pull" | "merge" => {
                if !items(&status, "files").is_empty() {
                    return Err("The repository has changes that are not committed, so AEMU did not touch it.".into());
                }
                let from = text(event, "from");
                if op == "merge" && from.is_empty() {
                    return Err("No branch was chosen to merge from".into());
                }
                let result = if op == "pull" {
                    self.git("gitPull", &json!({ "repo": repo })).await
                } else {
                    self.git("gitMerge", &json!({ "repo": repo, "from": from })).await
                }
                .map_err(|error| error.message)?;
                if result["result"] == "conflicts" {
                    let files: Vec<String> = items(&result, "files").iter().filter_map(|file| file.as_str().map(String::from)).collect();
                    let _ = self.git("gitAbort", &json!({ "repo": repo })).await;
                    let message = format!("Conflicts in {}. AEMU undid the attempt and left the repository as it was.", files.join(", "));
                    self.fire("repo_error", &repo, "Repository conflict", &format!("{repo}: {message}"));
                    self.tray_note("AEMU: repository conflict", &format!("{repo}: {message}"));
                    return Err(message);
                }
                Ok(if result["result"] == "current" { "Already up to date.".into() } else if op == "pull" { "Pulled from GitHub.".into() } else { format!("Merged {from}.") })
            }
            "branch" => {
                let wanted = if text(event, "name").is_empty() { format!("aemu-{}", Local::now().format("%Y%m%d")) } else { text(event, "name").to_string() };
                let info = self.repo(&json!({ "repo": repo })).await.map_err(|error| error.message)?;
                let mut taken: Vec<String> = items(&status, "locals").iter().filter_map(|name| name.as_str().map(String::from)).collect();
                taken.extend(items(&info, "branches").iter().filter_map(|name| name.as_str().map(String::from)));
                let mut name = wanted.clone();
                let mut count = 1;
                while taken.iter().any(|each| each.eq_ignore_ascii_case(&name)) {
                    count += 1;
                    name = format!("{wanted}-{count}");
                }
                self.git("gitBranchNew", &json!({ "repo": repo, "name": name })).await.map_err(|error| error.message)?;
                Ok(format!("Created the branch {name}."))
            }
            _ => Err("That repository action is not known".into()),
        }
    }

    async fn script_event(&self, task: &Value, event: &Value) -> Result<String, String> {
        if text(task, "origin") != "desktop" && task["confirmed"] != true {
            return Err("This task was made on another device. Confirm it on the desktop before its scripts can run on this PC.".into());
        }
        let path = std::path::PathBuf::from(text(event, "path"));
        if !path.is_file() {
            return Err(format!("The script {} was not found", path.display()));
        }
        let ending = path.extension().map(|found| found.to_string_lossy().to_lowercase()).unwrap_or_default();
        let file = path.to_string_lossy().to_string();
        let mut command = match ending.as_str() {
            "ps1" => {
                let mut made = tokio::process::Command::new("powershell");
                made.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", &file]);
                made
            }
            "sh" | "bash" => {
                let mut made = tokio::process::Command::new("bash");
                made.arg(&file);
                made
            }
            "bat" | "cmd" => {
                let mut made = tokio::process::Command::new("cmd");
                made.args(["/C", &file]);
                made
            }
            "py" => {
                let mut made = tokio::process::Command::new(if cfg!(target_os = "windows") { "python" } else { "python3" });
                made.arg(&file);
                made
            }
            "js" | "mjs" => {
                let mut made = tokio::process::Command::new("node");
                made.arg(&file);
                made
            }
            _ => tokio::process::Command::new(&file),
        };
        let folder = self.clone_path(text(task, "repo")).or_else(|| path.parent().map(|found| found.to_path_buf()));
        if let Some(folder) = folder {
            command.current_dir(folder);
        }
        if let Some(given) = event["env"].as_object() {
            for (name, value) in given {
                command.env(name, value.as_str().unwrap_or(""));
            }
        }
        command
            .env("AEMU_REPO", text(task, "repo"))
            .env("AEMU_BRANCH", text(task, "branch"))
            .env("AEMU_TASK", text(task, "name"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let child = command.spawn().map_err(|error| format!("The script could not start: {error}"))?;
        let limit = event["timeoutMin"].as_u64().unwrap_or(30).clamp(1, 720);
        let done = tokio::time::timeout(std::time::Duration::from_secs(limit * 60), child.wait_with_output()).await;
        let output = match done {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => return Err(format!("The script failed: {error}")),
            Err(_) => return Err(format!("The script was stopped after {limit} minutes")),
        };
        let mut said = String::from_utf8_lossy(&output.stdout).to_string();
        said.push_str(&String::from_utf8_lossy(&output.stderr));
        let tail: String = said.trim().chars().rev().take(1500).collect::<Vec<char>>().into_iter().rev().collect();
        if output.status.success() {
            Ok(if tail.is_empty() { "The script finished.".into() } else { tail })
        } else {
            Err(format!("The script ended with code {}. {}", output.status.code().unwrap_or(-1), tail))
        }
    }

    async fn run_event(&self, task: &Value, event: &Value) -> Result<String, String> {
        let kind = text(event, "type");
        let mut scoped = task.clone();
        if ["session", "repo"].contains(&kind) && !text(event, "repo").is_empty() {
            need_repo(event).map_err(|error| error.message)?;
            scoped["repo"] = event["repo"].clone();
            scoped["branch"] = json!(text(event, "branch"));
        } else if kind == "session" && !text(event, "branch").is_empty() {
            scoped["branch"] = event["branch"].clone();
        }
        let task = &scoped;
        match kind {
            "session" => self.session_event(task, event).await,
            "repo" => self.repo_event(task, event).await,
            "script" => self.script_event(task, event).await,
            "wait" => {
                let total = wait_length(task, event)?;
                let ends = std::time::Instant::now() + std::time::Duration::from_millis(total);
                let id = format!("stop:{}", text(task, "id"));
                while std::time::Instant::now() < ends {
                    if self.busy.lock().unwrap().contains(&id) {
                        return Err("Stopped".into());
                    }
                    let left = ends.saturating_duration_since(std::time::Instant::now());
                    tokio::time::sleep(left.min(std::time::Duration::from_millis(500))).await;
                }
                if text(event, "how") == "till" {
                    Ok(format!("Waited till {}.", text(event, "at")))
                } else {
                    Ok(format!("Waited {} {}.", event["amount"], text(event, "unit")))
                }
            }
            "runner" => self.runner_event(task, event).await,
            "hookout" => self.hook_out(task, event).await,
            "hook" => Err("A webhook wait only works at the top level of a task, not inside a runner block or a Saved Event.".into()),
            "notify" => {
                let message = text(event, "text");
                if message.is_empty() {
                    return Err("The notify event has no message".into());
                }
                let dest = self.db.get("notify", text(event, "dest")).ok_or_else(|| "The chosen notification was removed".to_string())?;
                if dest["triggers"]["tasks"] != true {
                    return Err("That notification is not ticked for use in tasks".into());
                }
                if !crate::notify::repo_wanted(&dest, text(task, "repo")) {
                    return Ok("Not sent: that notification is set for other repositories.".into());
                }
                self.notify_to(text(event, "dest"), &format!("AEMU: {}", text(task, "name")), message).await?;
                Ok("Notification sent.".into())
            }
            _ => Err("That kind of event is not known".into()),
        }
    }
}

fn switched_on(events: Vec<Value>) -> Vec<Value> {
    events
        .into_iter()
        .filter(|event| event["off"] != true)
        .filter_map(|mut event| {
            if event["events"].is_array() {
                let had = items(&event, "events").len();
                let inner = switched_on(items(&event, "events"));
                if had > 0 && inner.is_empty() {
                    return None;
                }
                event["events"] = Value::Array(inner);
            }
            Some(event)
        })
        .collect()
}

fn first_on(task: &Value) -> Value {
    switched_on(items(task, "events")).into_iter().next().unwrap_or(Value::Null)
}

pub async fn run_task(core: Arc<Core>, task: Value, reason: String) {
    let id = text(&task, "id").to_string();
    let stop = format!("stop:{id}");
    core.busy.lock().unwrap().remove(&stop);
    let began = stamp();
    let scripts = switched_on(items(&task, "events")).iter().any(|each| text(each, "type") == "hook" && each["scripts"] == true);
    let mut steps: Vec<Value> = Vec::new();
    let mut ran = 0usize;
    let mut skipped = 0usize;
    let mut place = 0usize;
    let mut good = true;
    let mut summary = String::new();
    if !core.signed_in() {
        good = false;
        summary = "AEMU is not signed in to GitHub, so the task did not run.".to_string();
    } else {
        for given in items(&task, "events") {
            if core.busy.lock().unwrap().contains(&stop) {
                good = false;
                summary = "Stopped by hand.".to_string();
                break;
            }
            let kept = switched_on(vec![given.clone()]).into_iter().next();
            let Some(given) = kept else {
                skipped += 1;
                steps.push(json!({ "label": event_label(&given), "type": text(&given, "type"), "ok": true, "skipped": true, "text": "Switched off, so it was skipped.", "ms": 0 }));
                continue;
            };
            let index = place;
            place += 1;
            ran += 1;
            let event = if text(&given, "type") == "saved" {
                match core.db.get("saved", text(&given, "saved")) {
                    Some(saved) => {
                        let mut inner = saved["event"].clone();
                        inner["onFail"] = given["onFail"].clone();
                        if text(&inner, "title").is_empty() {
                            inner["title"] = saved["name"].clone();
                        }
                        inner
                    }
                    None => {
                        steps.push(json!({ "label": "Saved Event", "ok": false, "text": "The Saved Event was removed.", "ms": 0 }));
                        good = false;
                        if text(&given, "onFail") == "continue" {
                            continue;
                        }
                        summary = "A Saved Event this task uses was removed.".to_string();
                        break;
                    }
                }
            } else {
                given.clone()
            };
            let event = hook_fill(&id, event, scripts);
            let started = stamp();
            let outcome = if text(&given, "type") == "hook" { hook_wait(&core, &task, &event, index, began).await } else { core.run_event(&task, &event).await };
            let label = event_label(&event);
            match outcome {
                Ok(said) => {
                    let partly = text(&event, "type") == "runner" && said.contains("(failed) ");
                    if partly {
                        good = false;
                    }
                    steps.push(json!({ "label": label, "type": text(&event, "type"), "ok": !partly, "text": said, "ms": stamp() - started }));
                }
                Err(said) => {
                    steps.push(json!({ "label": label, "type": text(&event, "type"), "ok": false, "text": said, "ms": stamp() - started }));
                    good = false;
                    if text(&event, "onFail") != "continue" {
                        summary = format!("Stopped at \"{label}\": {said}");
                        break;
                    }
                }
            }
        }
    }
    if summary.is_empty() {
        summary = if !good {
            "Finished with errors.".to_string()
        } else if ran == 0 && skipped > 0 {
            "Every event is switched off, so nothing ran.".to_string()
        } else {
            format!("All {ran} event(s) finished.")
        };
    }
    if skipped > 0 && ran > 0 {
        summary = format!("{summary} {skipped} switched off and skipped.");
    }
    let repo = text(&task, "repo").to_string();
    let name = text(&task, "name").to_string();
    core.db.add_history(began, &id, &repo, good, &json!({ "kind": "task", "name": name, "reason": reason, "text": summary, "steps": steps, "ms": stamp() - began }));
    core.db.count(&repo, if good { "task_ok" } else { "task_failed" });
    if let Some(mut stored) = core.db.get("task", &id) {
        stored["last"] = json!({ "at": began, "ok": good, "text": summary });
        let _ = core.db.put("task", &id, &stored);
    }
    if !good {
        core.fire("fault", &repo, "Scheduled Task failed", &format!("{name} ({repo}): {summary}"));
        core.tray_note("AEMU: Scheduled Task failed", &format!("{name}: {summary}"));
    }
    {
        let mut state = hooks();
        state.values.remove(&id);
        state.waiting.remove(&id);
        state.pass.remove(&id);
    }
    let mut busy = core.busy.lock().unwrap();
    busy.remove(&id);
    busy.remove(&stop);
}

pub struct HookAsk {
    pub method: String,
    pub path: String,
    pub key: String,
    pub signature: String,
    pub event: String,
    pub body: Vec<u8>,
    pub from: String,
}

struct HookCall {
    seq: u64,
    at: i64,
    name: String,
    key: String,
    github: bool,
    repo: String,
    branch: String,
    values: serde_json::Map<String, Value>,
}

#[derive(Default)]
struct Hooks {
    seq: u64,
    calls: Vec<HookCall>,
    runs: HashMap<String, Value>,
    values: HashMap<String, serde_json::Map<String, Value>>,
    waiting: HashMap<String, Value>,
    pass: HashSet<String>,
    misses: HashMap<String, (u32, i64)>,
    watching: HashSet<String>,
}

fn hooks() -> std::sync::MutexGuard<'static, Hooks> {
    static HOOKS: OnceLock<Mutex<Hooks>> = OnceLock::new();
    HOOKS.get_or_init(|| Mutex::new(Hooks::default())).lock().unwrap()
}

const HOOK_MISSES: u32 = 10;
const HOOK_BLOCK_MS: i64 = 15 * 60_000;
const WATCH_KINDS: [&str; 6] = ["push", "release", "tag", "pr_opened", "pr_merged", "run_done"];

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.iter().map(|byte| byte ^ 0x36).collect::<Vec<u8>>());
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.iter().map(|byte| byte ^ 0x5c).collect::<Vec<u8>>());
    outer.update(inner.finalize());
    outer.finalize().to_vec()
}

fn same_text(left: &str, right: &str) -> bool {
    left.len() == right.len() && left.bytes().zip(right.bytes()).fold(0u8, |sum, (a, b)| sum | (a ^ b)) == 0
}

fn hook_names(given: &Value) -> Vec<String> {
    let list: Vec<String> = match given {
        Value::String(typed) => typed.split(',').map(|part| part.trim().to_string()).collect(),
        Value::Array(list) => list.iter().filter_map(|each| each.as_str().map(|part| part.trim().to_string())).collect(),
        _ => Vec::new(),
    };
    list.into_iter().filter(|name| !name.is_empty() && name.len() <= 80).take(50).collect()
}

fn hook_plain(given: &Value) -> Option<String> {
    let found = match given {
        Value::String(typed) => typed.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => return None,
    };
    Some(found.chars().take(2000).collect())
}

fn hook_reach(key: &Value, task: &Value) -> bool {
    if key["tasks"] == "all" {
        return true;
    }
    hook_names(&key["tasks"]).iter().any(|name| name == text(task, "id") || name.eq_ignore_ascii_case(text(task, "name")))
}

fn hook_match(core: &Core, task: &Value, node: &Value, call: &HookCall) -> bool {
    let Some(key) = core.db.get("hookkey", &call.key) else { return false };
    if !hook_reach(&key, task) {
        return false;
    }
    let allowed = hook_names(&node["keys"]);
    if !allowed.is_empty() && !allowed.contains(&call.key) {
        return false;
    }
    match text(node, "listen") {
        "name" => !call.github && call.name.eq_ignore_ascii_case(text(node, "name")),
        "github" => {
            let event = text(node, "ghEvent");
            let branch = text(node, "ghBranch");
            call.github
                && (event.is_empty() || event == "any" || event == call.name)
                && (branch.is_empty() || branch == call.branch)
                && (node["anyRepo"] == true || call.repo.eq_ignore_ascii_case(text(task, "repo")))
        }
        _ => true,
    }
}

fn hook_accept(node: &Value, call: &HookCall) -> serde_json::Map<String, Value> {
    if call.github {
        return call.values.clone();
    }
    let wanted = hook_names(&node["accept"]);
    call.values.iter().filter(|(name, _)| wanted.iter().any(|each| each == *name)).map(|(name, value)| (name.clone(), value.clone())).collect()
}

fn hook_given(body: &Value) -> serde_json::Map<String, Value> {
    let mut found = serde_json::Map::new();
    if let Some(given) = body["values"].as_object() {
        for (name, value) in given.iter().take(50) {
            let fine = !name.is_empty() && name.len() <= 40 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if let (true, Some(plain)) = (fine, hook_plain(value)) {
                found.insert(name.clone(), json!(plain));
            }
        }
    }
    found
}

fn hook_fill_text(given: &str, values: &serde_json::Map<String, Value>) -> String {
    let mut made = given.to_string();
    for (name, value) in values {
        let with = value.as_str().unwrap_or("");
        made = made.replace(&format!("{{{{{name}}}}}"), with).replace(&format!("{{{{ {name} }}}}"), with);
    }
    made
}

fn hook_fill(task: &str, mut event: Value, scripts: bool) -> Value {
    let Some(values) = hooks().values.get(task).cloned().filter(|values| !values.is_empty()) else { return event };
    let fields: &[&str] = match text(&event, "type") {
        "notify" => &["text"],
        "hookout" => &["message", "body"],
        _ => &[],
    };
    for field in fields {
        if let Some(found) = event[*field].as_str().map(|found| hook_fill_text(found, &values)) {
            event[*field] = json!(found);
        }
    }
    if text(&event, "type") == "session" {
        if let Some(inputs) = event["inputs"].as_object_mut() {
            for (_, value) in inputs.iter_mut() {
                if let Some(found) = value.as_str().map(|found| hook_fill_text(found, &values)) {
                    *value = json!(found);
                }
            }
        }
    }
    if text(&event, "type") == "script" && scripts {
        let env: serde_json::Map<String, Value> = values
            .iter()
            .map(|(name, value)| (format!("AEMU_VALUE_{}", name.to_uppercase().replace('-', "_")), value.clone()))
            .collect();
        event["env"] = Value::Object(env);
    }
    event
}

fn hook_spawn(core: &Arc<Core>, task: Value, reason: String, values: serde_json::Map<String, Value>) -> Option<String> {
    let id = text(&task, "id").to_string();
    if !core.busy.lock().unwrap().insert(id.clone()) {
        return None;
    }
    let run = random_hex(8);
    {
        let mut state = hooks();
        if state.runs.len() > 300 {
            state.runs.retain(|_, found| found["state"] != "done");
        }
        state.runs.insert(run.clone(), json!({ "run": run, "task": id, "name": text(&task, "name"), "state": "running", "began": stamp() }));
        state.values.insert(id.clone(), values);
    }
    let (me, made) = (core.clone(), run.clone());
    tokio::spawn(async move {
        run_task(me.clone(), task, reason).await;
        let last = me.db.history(&id, 1).into_iter().next().unwrap_or(Value::Null);
        if let Some(found) = hooks().runs.get_mut(&made) {
            found["state"] = json!("done");
            found["ok"] = json!(last["ok"] == true);
            found["text"] = last["body"]["text"].clone();
            found["ended"] = json!(stamp());
        }
    });
    Some(run)
}

fn hook_deliver(core: &Arc<Core>, mut call: HookCall) -> Value {
    let label = core.db.get("hookkey", &call.key).map(|key| text(&key, "label").to_string()).unwrap_or_default();
    let mut started = Vec::new();
    for task in core.db.list("task") {
        let first = first_on(&task);
        if task["enabled"] != true || text(&first, "type") != "hook" || !hook_match(core, &task, &first, &call) {
            continue;
        }
        let values = hook_accept(&first, &call);
        let name = text(&task, "name").to_string();
        if let Some(run) = hook_spawn(core, task, format!("Started by a webhook call ({label})"), values) {
            started.push(json!({ "run": run, "task": name }));
        }
    }
    let waiting: Vec<Value> = hooks().waiting.values().cloned().collect();
    let mut continued = Vec::new();
    for held in waiting {
        if let Some(task) = core.db.get("task", text(&held, "task")).or_else(|| held.get("whole").cloned()) {
            if hook_match(core, &task, &held["node"], &call) {
                continued.push(json!(text(&task, "name")));
            }
        }
    }
    let mut state = hooks();
    state.seq += 1;
    call.seq = state.seq;
    let old = stamp() - 86_400_000;
    state.calls.retain(|each| each.at > old);
    if state.calls.len() > 200 {
        state.calls.remove(0);
    }
    state.calls.push(call);
    json!({ "started": started, "continued": continued })
}

async fn hook_wait(core: &Arc<Core>, task: &Value, event: &Value, index: usize, began: i64) -> Result<String, String> {
    if index == 0 {
        return Ok("This is where a webhook call starts the task.".into());
    }
    let id = text(task, "id").to_string();
    let minutes = event["timeoutMin"].as_u64().unwrap_or(120).clamp(1, 10_080);
    let ends = stamp() + minutes as i64 * 60_000;
    let from = hooks().seq;
    let early = event["early"] == true;
    hooks().waiting.insert(id.clone(), json!({ "task": id, "node": event, "label": event_label(event), "since": stamp(), "until": ends, "whole": task }));
    let stop = format!("stop:{id}");
    let outcome = loop {
        if core.busy.lock().unwrap().contains(&stop) {
            break Err("Stopped".to_string());
        }
        if hooks().pass.remove(&id) {
            break Ok("Continued by hand.".to_string());
        }
        let found = {
            let state = hooks();
            state.calls.iter().find(|call| (if early { call.at >= began } else { call.seq > from }) && hook_match(core, task, event, call)).map(|call| hook_accept(event, call))
        };
        if let Some(values) = found {
            hooks().values.entry(id.clone()).or_default().extend(values);
            break Ok("Continued by a webhook call.".to_string());
        }
        if stamp() > ends {
            break Err(format!("No matching webhook call arrived within {minutes} minute(s)."));
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    };
    hooks().waiting.remove(&id);
    outcome
}

fn hook_clean_key(given: &Value, before: Option<&Value>) -> Value {
    let label: String = text(given, "label").chars().take(60).collect();
    let tasks = if given["tasks"] == "all" || given["tasks"].is_null() { json!("all") } else { json!(hook_names(&given["tasks"])) };
    json!({
        "label": if label.is_empty() { "Webhook key".to_string() } else { label },
        "github": before.map(|old| old["github"] == true).unwrap_or(given["github"] == true),
        "tasks": tasks,
        "send": given["send"] == true,
        "scripts": given["send"] == true && given["scripts"] == true,
        "created": before.and_then(|old| old["created"].as_i64()).unwrap_or_else(stamp),
        "last": before.map(|old| old["last"].clone()).unwrap_or(Value::Null),
        "lastFrom": before.map(|old| old["lastFrom"].clone()).unwrap_or(Value::Null)
    })
}

fn hook_public(doc: &Value) -> Value {
    let mut shown = doc.clone();
    if let Some(fields) = shown.as_object_mut() {
        fields.remove("hash");
    }
    shown
}

fn has_script(events: &[Value]) -> bool {
    events.iter().any(|event| text(event, "type") == "script" || has_script(&items(event, "events")))
}

impl Core {
    async fn hook_sync(&self, doc: &Value, gone: &[String]) -> Vec<String> {
        let id = text(doc, "id").to_string();
        let mut waiting = Vec::new();
        let mut sent = doc.clone();
        if let Some(fields) = sent.as_object_mut() {
            fields.remove("places");
        }
        if doc["github"] == true {
            sent["secret"] = json!(self.store.load(&format!("hook.{id}")).unwrap_or_default());
        }
        let wanted: Vec<String> = hook_names(&doc["places"]["runners"]);
        for runner in wanted.iter().chain(gone.iter()) {
            let put = wanted.contains(runner);
            let Some(found) = self.db.get("runner", runner) else { continue };
            let asked = if put { self.runner_call(runner, "hookKeyPut", json!({ "doc": sent })).await } else { self.runner_call(runner, "hookKeyDrop", json!({ "id": id })).await };
            let slot = format!("{runner}x{id}");
            match asked {
                Ok(_) => {
                    let _ = self.db.remove("hooksync", &slot);
                }
                Err(error) => {
                    let _ = self.db.put("hooksync", &slot, &json!({ "id": slot, "runner": runner, "runnerName": text(&found, "name"), "key": id, "label": text(doc, "label"), "put": put, "why": error.message, "at": stamp() }));
                    waiting.push(text(&found, "name").to_string());
                }
            }
        }
        waiting
    }

    pub(crate) async fn hook_flush(&self) {
        for waiting in self.db.list("hooksync") {
            let slot = text(&waiting, "id").to_string();
            let runner = text(&waiting, "runner").to_string();
            let key = text(&waiting, "key").to_string();
            if self.db.get("runner", &runner).is_none() {
                let _ = self.db.remove("hooksync", &slot);
                continue;
            }
            match self.db.get("hookkey", &key) {
                Some(doc) if hook_names(&doc["places"]["runners"]).contains(&runner) => {
                    self.hook_sync(&doc, &[]).await;
                }
                _ => {
                    if self.runner_call(&runner, "hookKeyDrop", json!({ "id": key })).await.is_ok() {
                        let _ = self.db.remove("hooksync", &slot);
                    }
                }
            }
        }
    }

    pub(crate) async fn hook_op(&self, name: &str, body: &Value) -> Res {
        match name {
            "hookKeyList" => Ok(json!({
                "keys": self.db.list("hookkey").iter().map(hook_public).collect::<Vec<_>>(),
                "waiting": self.db.list("hooksync"),
                "on": self.db.setting("hooksOn").map(|value| value == true).unwrap_or(false),
                "port": self.db.setting("hooksPort").and_then(|value| value.as_u64()).unwrap_or(4793)
            })),
            "hookSet" => {
                if let Some(on) = body["on"].as_bool() {
                    self.db.set_setting("hooksOn", &json!(on))?;
                }
                if let Some(port) = body["port"].as_u64() {
                    if !(1024..=65535).contains(&port) {
                        return Err(fail("Choose a port between 1024 and 65535"));
                    }
                    self.db.set_setting("hooksPort", &json!(port))?;
                }
                Ok(json!({}))
            }
            "hookKeyCreate" => {
                let id = random_hex(6);
                let key = format!("aemu_{}", random_hex(24));
                let mut doc = hook_clean_key(body, None);
                doc["id"] = json!(id);
                doc["hash"] = json!(crate::core::sha_hex(&key));
                doc["places"] = json!({ "pc": body["pc"] != false, "runners": hook_names(&body["runners"]) });
                if doc["github"] == true {
                    self.store.save(&format!("hook.{id}"), Some(&key));
                }
                self.db.put("hookkey", &id, &doc)?;
                let waiting = self.hook_sync(&doc, &[]).await;
                Ok(json!({ "key": key, "doc": hook_public(&doc), "waiting": waiting }))
            }
            "hookKeyUpdate" => {
                let id = text(body, "id").to_string();
                let before = self.db.get("hookkey", &id).ok_or_else(|| fail("That key was removed"))?;
                let mut doc = hook_clean_key(body, Some(&before));
                doc["id"] = json!(id);
                doc["hash"] = before["hash"].clone();
                doc["places"] = json!({ "pc": body["pc"] != false, "runners": hook_names(&body["runners"]) });
                self.db.put("hookkey", &id, &doc)?;
                let now = hook_names(&doc["places"]["runners"]);
                let gone: Vec<String> = hook_names(&before["places"]["runners"]).into_iter().filter(|runner| !now.contains(runner)).collect();
                let waiting = self.hook_sync(&doc, &gone).await;
                Ok(json!({ "doc": hook_public(&doc), "waiting": waiting }))
            }
            "hookKeyRevoke" => {
                let id = text(body, "id").to_string();
                let mut doc = self.db.get("hookkey", &id).ok_or_else(|| fail("That key was removed"))?;
                let gone = hook_names(&doc["places"]["runners"]);
                doc["places"] = json!({ "pc": false, "runners": [] });
                self.db.remove("hookkey", &id)?;
                self.store.save(&format!("hook.{id}"), None);
                let waiting = self.hook_sync(&doc, &gone).await;
                Ok(json!({ "waiting": waiting }))
            }
            "hookKeyPut" => {
                let given = &body["doc"];
                let id = text(given, "id").to_string();
                let hash = text(given, "hash");
                if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) || hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err(fail("That is not a webhook key"));
                }
                let before = self.db.get("hookkey", &id);
                let mut doc = hook_clean_key(given, None);
                doc["github"] = json!(given["github"] == true);
                doc["created"] = given["created"].clone();
                doc["last"] = before.as_ref().map(|old| old["last"].clone()).unwrap_or(Value::Null);
                doc["lastFrom"] = before.as_ref().map(|old| old["lastFrom"].clone()).unwrap_or(Value::Null);
                doc["id"] = json!(id);
                doc["hash"] = json!(hash);
                if doc["github"] == true {
                    let secret = text(given, "secret");
                    if secret.is_empty() {
                        return Err(fail("A key for GitHub needs its secret"));
                    }
                    self.store.save(&format!("hook.{id}"), Some(secret));
                }
                self.db.put("hookkey", &id, &doc)?;
                Ok(json!({}))
            }
            "hookKeyDrop" => {
                let id = text(body, "id");
                if id.chars().all(|c| c.is_ascii_alphanumeric()) {
                    let _ = self.db.remove("hookkey", id);
                    self.store.save(&format!("hook.{id}"), None);
                }
                Ok(json!({}))
            }
            "hookSyncFlush" => {
                self.hook_flush().await;
                Ok(json!({ "waiting": self.db.list("hooksync") }))
            }
            _ => Err(crate::core::Fail { status: 404, message: "Not found".into() }),
        }
    }

    async fn hook_out(&self, task: &Value, event: &Value) -> Result<String, String> {
        let address = text(event, "url");
        let found = reqwest::Url::parse(address).map_err(|_| "The webhook event has no valid address".to_string())?;
        if !["http", "https"].contains(&found.scheme()) || found.host_str().unwrap_or("").is_empty() {
            return Err("The webhook address must start with https:// or http://".into());
        }
        let message = text(event, "message");
        let body = match text(event, "format") {
            "slack" => json!({ "text": message }),
            "discord" => json!({ "content": message }),
            "custom" => serde_json::from_str::<Value>(text(event, "body")).map_err(|error| format!("The webhook body is not valid JSON: {error}"))?,
            _ => json!({ "task": text(task, "name"), "repo": text(task, "repo"), "branch": text(task, "branch"), "message": message, "at": chrono::Utc::now().to_rfc3339() }),
        };
        let mut request = self.http.post(found.clone()).timeout(std::time::Duration::from_secs(20)).json(&body);
        let header = text(event, "headerName");
        if !header.is_empty() {
            request = request.header(header, text(event, "headerValue"));
        }
        let response = request.send().await.map_err(|error| format!("Could not reach {}: {}", found.host_str().unwrap_or(""), error.without_url()))?;
        let status = response.status();
        if status.is_success() {
            Ok(format!("Called {}: {}.", found.host_str().unwrap_or(""), status.as_u16()))
        } else {
            let said: String = response.text().await.unwrap_or_default().chars().take(200).collect();
            Err(format!("{} answered {}. {said}", found.host_str().unwrap_or(""), status.as_u16()))
        }
    }

    async fn watch_look(&self, task: &Value) -> Result<(String, serde_json::Map<String, Value>), String> {
        let repo = text(task, "repo");
        let watch = &task["watch"];
        let branch = if text(watch, "branch").is_empty() { text(task, "branch") } else { text(watch, "branch") };
        let get = |path: String| async move { self.gh(Method::GET, &path, None).await.map_err(|error| error.message) };
        let mut values = serde_json::Map::new();
        let mut put = |name: &str, value: &Value| {
            if let Some(plain) = hook_plain(value) {
                values.insert(name.to_string(), json!(plain));
            }
        };
        let mark = match text(watch, "what") {
            "release" => {
                let found = get(format!("/repos/{repo}/releases?per_page=5")).await?;
                let Some(first) = found.as_array().and_then(|list| list.iter().find(|each| each["draft"] != true)).cloned() else { return Ok((String::new(), serde_json::Map::new())) };
                put("tag", &first["tag_name"]);
                put("name", &first["name"]);
                first["id"].to_string()
            }
            "tag" => {
                let found = get(format!("/repos/{repo}/tags?per_page=1")).await?;
                put("tag", &found[0]["name"]);
                put("sha", &found[0]["commit"]["sha"]);
                text(&found[0], "name").to_string()
            }
            "pr_opened" => {
                let found = get(format!("/repos/{repo}/pulls?state=open&sort=created&direction=desc&per_page=1")).await?;
                put("number", &found[0]["number"]);
                put("branch", &found[0]["head"]["ref"]);
                if found[0]["number"].is_null() { String::new() } else { found[0]["number"].to_string() }
            }
            "pr_merged" => {
                let found = get(format!("/repos/{repo}/pulls?state=closed&sort=updated&direction=desc&per_page=15")).await?;
                let Some(first) = found.as_array().and_then(|list| list.iter().find(|each| each["merged_at"].is_string())).cloned() else { return Ok((String::new(), serde_json::Map::new())) };
                put("number", &first["number"]);
                put("branch", &first["base"]["ref"]);
                format!("{}@{}", first["number"], text(&first, "merged_at"))
            }
            "run_done" => {
                let file = text(watch, "workflow");
                let path = if file.is_empty() { format!("/repos/{repo}/actions/runs?status=completed&per_page=15") } else { format!("/repos/{repo}/actions/workflows/{}/runs?status=completed&per_page=15", urlencoding::encode(file)) };
                let found = get(path).await?;
                let wanted = text(watch, "result");
                let Some(first) = items(&found, "workflow_runs").into_iter().find(|run| wanted.is_empty() || wanted == "any" || run["conclusion"] == wanted) else { return Ok((String::new(), serde_json::Map::new())) };
                put("run", &first["id"]);
                put("result", &first["conclusion"]);
                put("workflow", &first["name"]);
                put("branch", &first["head_branch"]);
                first["id"].to_string()
            }
            _ => {
                let path = if branch.is_empty() { format!("/repos/{repo}/commits?per_page=1") } else { format!("/repos/{repo}/commits?sha={}&per_page=1", urlencoding::encode(branch)) };
                let found = get(path).await?;
                put("sha", &found[0]["sha"]);
                put("branch", &json!(branch));
                text(&found[0], "sha").to_string()
            }
        };
        Ok((mark, values))
    }
}

async fn watch_tick(core: Arc<Core>, task: Value) {
    let id = text(&task, "id").to_string();
    let watch = &task["watch"];
    let sign = format!("{}|{}|{}|{}|{}|{}", text(&task, "repo"), text(&task, "branch"), text(watch, "what"), text(watch, "branch"), text(watch, "workflow"), text(watch, "result"));
    if let Ok((mark, values)) = core.watch_look(&task).await {
        let seen = core.db.get("watch", &id);
        let known = seen.as_ref().map(|seen| text(seen, "sign") == sign).unwrap_or(false);
        let fresh = known && !mark.is_empty() && seen.as_ref().map(|seen| text(seen, "mark") != mark).unwrap_or(false);
        let said = match text(watch, "what") {
            "release" => "a new release",
            "tag" => "a new tag",
            "pr_opened" => "a new pull request",
            "pr_merged" => "a merged pull request",
            "run_done" => "an action run finishing",
            _ => "a new commit",
        };
        if !known || (fresh && hook_spawn(&core, task.clone(), format!("Started by {said} on GitHub"), values).is_some()) {
            let _ = core.db.put("watch", &id, &json!({ "id": id, "sign": sign, "mark": mark, "at": stamp() }));
        }
    }
    hooks().watching.remove(&id);
}

fn hook_task(core: &Core, key: &Value, wanted: &str) -> Result<Value, (u16, String)> {
    if wanted.is_empty() {
        return Err((400, "Say which task: send \"task\" with its ID or its name.".into()));
    }
    let all = core.db.list("task");
    let found: Vec<&Value> = match all.iter().find(|task| text(task, "id") == wanted) {
        Some(exact) => vec![exact],
        None => all.iter().filter(|task| text(task, "name").eq_ignore_ascii_case(wanted)).collect(),
    };
    match found.as_slice() {
        [one] if hook_reach(key, one) => Ok((*one).clone()),
        [_] => Err((403, "This key may not use that task.".into())),
        [] => Err((404, "There is no task with that ID or name here.".into())),
        _ => Err((409, "More than one task has that name. Use the task's ID instead.".into())),
    }
}

pub async fn hook_http(core: &Arc<Core>, ask: HookAsk) -> (u16, Value) {
    let said = |status: u16, message: &str| (status, json!({ "error": message }));
    let now = stamp();
    if hooks().misses.get(&ask.from).map(|(_, until)| *until > now).unwrap_or(false) {
        return said(429, "Too many wrong keys from your address. Try again in 15 minutes.");
    }
    let keys = core.db.list("hookkey");
    let here = |key: &Value| core.is_runner() || key["places"]["pc"] != false;
    let path = ask.path.trim_end_matches('/').to_string();
    let found = if path == "/github" {
        let given = ask.signature.strip_prefix("sha256=").unwrap_or("").to_lowercase();
        keys.iter().filter(|key| key["github"] == true && here(key)).find(|key| {
            let secret = core.store.load(&format!("hook.{}", text(key, "id"))).unwrap_or_default();
            !secret.is_empty() && same_text(&hex(&hmac_sha256(secret.as_bytes(), &ask.body)), &given)
        })
    } else {
        let hash = crate::core::sha_hex(ask.key.trim());
        keys.iter().filter(|key| key["github"] != true && here(key)).find(|key| !ask.key.trim().is_empty() && same_text(text(key, "hash"), &hash))
    };
    let Some(key) = found.cloned() else {
        let mut state = hooks();
        if state.misses.len() > 5000 {
            state.misses.retain(|_, (_, until)| *until > now);
        }
        let seen = state.misses.entry(ask.from.clone()).or_insert((0, 0));
        seen.0 += 1;
        if seen.0 >= HOOK_MISSES {
            *seen = (0, now + HOOK_BLOCK_MS);
        }
        return said(401, if path == "/github" { "The signature does not match any GitHub key here." } else { "Send a valid key in the X-AEMU-Key header." });
    };
    hooks().misses.remove(&ask.from);
    let id = text(&key, "id").to_string();
    if now - key["last"].as_i64().unwrap_or(0) > 30_000 {
        let mut used = key.clone();
        used["last"] = json!(now);
        used["lastFrom"] = json!(ask.from);
        let _ = core.db.put("hookkey", &id, &used);
    }
    let body: Value = if ask.body.is_empty() { json!({}) } else { serde_json::from_slice(&ask.body).unwrap_or(Value::Null) };
    if body.is_null() {
        return said(400, "The body must be JSON.");
    }
    let method = ask.method.to_uppercase();
    match (method.as_str(), path.as_str()) {
        ("POST", "/github") => {
            if ask.event == "ping" {
                return (200, json!({ "ok": true, "text": "AEMU received GitHub's test call." }));
            }
            let named = |given: &str, lead: &str| given.strip_prefix(lead).unwrap_or("").to_string();
            let given = text(&body, "ref");
            let mut branch = named(given, "refs/heads/");
            let mut tag = named(given, "refs/tags/");
            if ask.event == "pull_request" {
                branch = text(&body["pull_request"]["base"], "ref").to_string();
            }
            if ask.event == "release" {
                tag = text(&body["release"], "tag_name").to_string();
                branch = text(&body["release"], "target_commitish").to_string();
            }
            if ask.event == "create" && body["ref_type"] == "tag" {
                tag = given.to_string();
            }
            let mut values = serde_json::Map::new();
            for (name, value) in [
                ("event", json!(ask.event)),
                ("repo", body["repository"]["full_name"].clone()),
                ("branch", json!(branch)),
                ("tag", json!(tag)),
                ("sha", if body["after"].is_string() { body["after"].clone() } else { body["pull_request"]["head"]["sha"].clone() }),
                ("action", body["action"].clone()),
                ("number", body["number"].clone()),
            ] {
                if let Some(plain) = hook_plain(&value).filter(|plain| !plain.is_empty()) {
                    values.insert(name.to_string(), json!(plain));
                }
            }
            let call = HookCall { seq: 0, at: now, name: ask.event.clone(), key: id, github: true, repo: text(&body["repository"], "full_name").to_string(), branch, values };
            (200, hook_deliver(core, call))
        }
        ("GET", "") => (200, json!({ "ok": true, "key": text(&key, "label") })),
        ("GET", "/tasks") => {
            let busy = core.busy.lock().unwrap().clone();
            let waiting: Vec<String> = hooks().waiting.keys().cloned().collect();
            let list: Vec<Value> = core
                .db
                .list("task")
                .iter()
                .filter(|task| hook_reach(&key, task))
                .map(|task| {
                    let id = text(task, "id");
                    json!({ "id": id, "name": text(task, "name"), "repo": text(task, "repo"), "enabled": task["enabled"] == true, "running": busy.contains(id), "waiting": waiting.iter().any(|each| each == id), "last": task["last"] })
                })
                .collect();
            (200, json!({ "tasks": list }))
        }
        ("POST", "/event") => {
            let name: String = text(&body, "event").chars().take(80).collect();
            if name.is_empty() {
                return said(400, "Send \"event\" with the name the tasks listen for.");
            }
            let call = HookCall { seq: 0, at: now, name, key: id, github: false, repo: String::new(), branch: String::new(), values: hook_given(&body) };
            (200, hook_deliver(core, call))
        }
        ("POST", "/run") => {
            let task = match hook_task(core, &key, text(&body, "task")) {
                Ok(task) => task,
                Err((status, message)) => return said(status, &message),
            };
            let first = first_on(&task);
            let wanted = if text(&first, "type") == "hook" { hook_names(&first["accept"]) } else { Vec::new() };
            let values: serde_json::Map<String, Value> = hook_given(&body).into_iter().filter(|(name, _)| wanted.contains(name)).collect();
            let name = text(&task, "name").to_string();
            match hook_spawn(core, task, format!("Started by a webhook call ({})", text(&key, "label")), values) {
                Some(run) => (202, json!({ "run": run, "task": name })),
                None => said(409, "That task is already running."),
            }
        }
        ("POST", "/stop") => {
            let wanted = match hooks().runs.get(text(&body, "run")) {
                Some(run) => text(run, "task").to_string(),
                None => text(&body, "task").to_string(),
            };
            let task = match hook_task(core, &key, &wanted) {
                Ok(task) => task,
                Err((status, message)) => return said(status, &message),
            };
            let task_id = text(&task, "id").to_string();
            let mut busy = core.busy.lock().unwrap();
            if !busy.contains(&task_id) {
                return said(409, "That task is not running.");
            }
            busy.insert(format!("stop:{task_id}"));
            (200, json!({ "stopping": text(&task, "name") }))
        }
        ("POST", "/enable") => {
            let mut task = match hook_task(core, &key, text(&body, "task")) {
                Ok(task) => task,
                Err((status, message)) => return said(status, &message),
            };
            let Some(on) = body["on"].as_bool() else { return said(400, "Send \"on\" as true or false.") };
            task["enabled"] = json!(on);
            task["next"] = json!(if on { next_after(&task, Local::now()).unwrap_or(0) } else { 0 });
            match core.db.put("task", text(&task, "id"), &task) {
                Ok(_) => (200, json!({ "task": text(&task, "name"), "enabled": on })),
                Err(error) => said(500, &error.message),
            }
        }
        ("POST", "/send") => {
            if key["send"] != true {
                return said(403, "This key may not send its own tasks. That is switched on for each key in AEMU's Settings, Webhooks.");
            }
            let given = &body["task"];
            let repo = match need_repo(given) {
                Ok(repo) => repo,
                Err(_) => return said(400, "The task needs \"repo\", such as owner/name."),
            };
            let events: Vec<Value> = items(given, "events").iter().filter_map(clean_event).collect();
            if events.is_empty() || events.len() != items(given, "events").len() {
                return said(400, "The task needs \"events\", and every one must be a kind AEMU knows.");
            }
            if has_script(&events) && key["scripts"] != true {
                return said(403, "This key may not send tasks that contain scripts.");
            }
            let events: Vec<Value> = events.into_iter().map(|event| core.materialize(event)).collect();
            let name: String = text(given, "name").chars().take(80).collect();
            let task_id = random_hex(8);
            let task = json!({
                "id": task_id,
                "name": if name.is_empty() { "Sent by webhook".to_string() } else { name },
                "repo": repo,
                "branch": if crate::core::branch_ok(text(given, "branch")) { text(given, "branch") } else { "" },
                "when": "",
                "timed": false,
                "zone": "",
                "repeat": { "on": false, "kind": "", "days": [] },
                "enabled": true,
                "events": events,
                "origin": if core.is_runner() { "webhook" } else { "desktop" },
                "confirmed": true,
                "created": now,
                "last": Value::Null,
                "next": 0
            });
            if body["save"] == true {
                if let Err(error) = core.db.put("task", &task_id, &task) {
                    return said(500, &error.message);
                }
            }
            let name = text(&task, "name").to_string();
            match hook_spawn(core, task, format!("Sent and started by a webhook call ({})", text(&key, "label")), hook_given(&body)) {
                Some(run) => (202, json!({ "run": run, "task": name, "id": task_id, "saved": body["save"] == true })),
                None => said(409, "That task is already running."),
            }
        }
        ("GET", other) if other.starts_with("/run/") => {
            let state = hooks();
            let Some(run) = state.runs.get(&other[5..]).cloned() else { return said(404, "There is no run with that number here. Runs are forgotten when AEMU restarts.") };
            let mut shown = run.clone();
            if run["state"] == "running" && state.waiting.contains_key(text(&run, "task")) {
                shown["state"] = json!("waiting");
            }
            (200, shown)
        }
        _ => said(404, "AEMU does not know that webhook address."),
    }
}

fn clean_downloads(core: &Core) {
    let days = core.db.setting("keepDays").and_then(|value| value.as_u64()).unwrap_or(0);
    if days == 0 {
        return;
    }
    let limit = std::time::Duration::from_secs(days * 86_400);
    let root = core.downloads();
    let Ok(folders) = std::fs::read_dir(&root) else { return };
    for folder in folders.flatten() {
        let Ok(files) = std::fs::read_dir(folder.path()) else { continue };
        for file in files.flatten() {
            let path = file.path();
            let old = file.metadata().ok().and_then(|found| found.modified().ok()).and_then(|made| made.elapsed().ok()).map(|age| age > limit).unwrap_or(false);
            if old && path.extension().map(|ending| ending == "zip").unwrap_or(false) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn catch_up(core: &Arc<Core>) {
    let policy = core.db.setting("missed").and_then(|value| value.as_str().map(String::from)).unwrap_or_else(|| "skip".to_string());
    let now = Local::now();
    for mut task in core.db.list("task") {
        let next = task["next"].as_i64().unwrap_or(0);
        if task["enabled"] != true || next == 0 || next > now.timestamp_millis() - 90_000 {
            continue;
        }
        let id = text(&task, "id").to_string();
        let name = text(&task, "name").to_string();
        let was = Local.timestamp_millis_opt(next).single().map(|when| when.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
        task["next"] = json!(next_after(&task, now).unwrap_or(0));
        match policy.as_str() {
            "run" => {
                let _ = core.db.put("task", &id, &task);
                if core.busy.lock().unwrap().insert(id) {
                    tokio::spawn(run_task(core.clone(), task, format!("Missed at {was} while AEMU was closed; run at launch")));
                }
            }
            other => {
                let note = format!("Missed at {was} while AEMU was closed.");
                task["last"] = json!({ "at": stamp(), "ok": false, "text": note, "missed": true });
                let _ = core.db.put("task", &id, &task);
                core.db.add_history(stamp(), &id, text(&task, "repo"), false, &json!({ "kind": "missed", "name": name, "text": note, "steps": [] }));
                if other == "notify" {
                    core.fire("fault", text(&task, "repo"), "Scheduled Task missed", &format!("{name}: {note}"));
                    core.tray_note("AEMU: Scheduled Task missed", &format!("{name}: {note}"));
                }
            }
        }
    }
}

pub async fn engine(core: Arc<Core>) {
    let mut caught = false;
    let mut ticks: u64 = 0;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        ticks += 1;
        if !caught {
            if !core.signed_in() && ticks < 20 {
                continue;
            }
            caught = true;
            catch_up(&core);
            clean_downloads(&core);
        }
        if ticks % 3600 == 0 {
            clean_downloads(&core);
        }
        if (ticks % 15 == 5 && !core.signed_in()) || ticks % 21600 == 600 || core.in_doubt() {
            let me = core.clone();
            tokio::spawn(async move {
                if me.signed_in() {
                    me.check_in().await;
                } else {
                    me.resume().await;
                    me.fall_back().await;
                }
            });
        }
        if ticks % 120 == 30 && !core.is_runner() && !core.db.list("rrevoke").is_empty() {
            let me = core.clone();
            tokio::spawn(async move {
                me.runner_flush().await;
            });
        }
        if ticks % 120 == 45 && !core.is_runner() && !core.db.list("hooksync").is_empty() {
            let me = core.clone();
            tokio::spawn(async move {
                me.hook_flush().await;
            });
        }
        if ticks % 60 == 15 && core.signed_in() {
            for task in core.db.list("task") {
                if task["enabled"] == true && task["watch"]["on"] == true && hooks().watching.insert(text(&task, "id").to_string()) {
                    tokio::spawn(watch_tick(core.clone(), task));
                }
            }
        }
        let now = Local::now();
        for mut task in core.db.list("task") {
            let next = task["next"].as_i64().unwrap_or(0);
            if task["enabled"] != true || next == 0 || next > now.timestamp_millis() {
                continue;
            }
            let id = text(&task, "id").to_string();
            task["next"] = json!(next_after(&task, now).unwrap_or(0));
            let _ = core.db.put("task", &id, &task);
            if core.busy.lock().unwrap().insert(id) {
                tokio::spawn(run_task(core.clone(), task, "On schedule".to_string()));
            }
        }
    }
}
