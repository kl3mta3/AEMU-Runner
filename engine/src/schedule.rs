use crate::core::{fail, home, items, need_repo, notepad_plus, random_hex, text, Core, Res, SESSION_WORKFLOW};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike};
use reqwest::Method;
use serde_json::{json, Value};
use std::sync::Arc;

const EVENT_KINDS: [&str; 7] = ["session", "repo", "script", "wait", "saved", "notify", "runner"];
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
    ["task", "saved", "notify", "settings", "device", "history", "stats", "script", "job"].iter().any(|prefix| name.starts_with(prefix))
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
        other => other.to_string(),
    }
}

fn script_folder() -> std::path::PathBuf {
    home().join(".aemu").join("scripts")
}

impl Core {
    pub(crate) async fn extra(&self, name: &str, body: &Value) -> Res {
        match name {
            "taskList" => Ok(json!({ "tasks": self.db.list("task"), "running": self.running() })),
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
            "savedExport" => self.saved_export(body).await,
            "savedImport" => self.saved_import().await,
            "notifyList" => Ok(self.notify_list()),
            "notifySave" => self.notify_save(body),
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
        if parse_when(when).is_none() {
            return Err(fail("Pick the date and time for the task"));
        }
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
                        self.fire("run_success", "Run succeeded", &format!("{name} in {repo} succeeded."));
                        if !artifacts.is_empty() {
                            self.fire("build_success", "Build ready", &format!("{name} in {repo} produced {} build(s).", artifacts.len()));
                        }
                        self.db.count(repo, "run_success");
                    } else {
                        self.fire("workflow_error", "Run failed", &format!("{name} in {repo} ended as {}.", run["conclusion"].as_str().unwrap_or("unknown")));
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
                    self.fire("repo_error", "Repository conflict", &format!("{repo}: {message}"));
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
            "notify" => {
                let message = text(event, "text");
                if message.is_empty() {
                    return Err("The notify event has no message".into());
                }
                let dest = self.db.get("notify", text(event, "dest")).ok_or_else(|| "The chosen notification was removed".to_string())?;
                if dest["triggers"]["tasks"] != true {
                    return Err("That notification is not ticked for use in tasks".into());
                }
                self.notify_to(text(event, "dest"), &format!("AEMU: {}", text(task, "name")), message).await?;
                Ok("Notification sent.".into())
            }
            _ => Err("That kind of event is not known".into()),
        }
    }
}

pub async fn run_task(core: Arc<Core>, task: Value, reason: String) {
    let id = text(&task, "id").to_string();
    let stop = format!("stop:{id}");
    core.busy.lock().unwrap().remove(&stop);
    let began = stamp();
    let mut steps: Vec<Value> = Vec::new();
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
            let started = stamp();
            let outcome = core.run_event(&task, &event).await;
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
        summary = if good { format!("All {} event(s) finished.", steps.len()) } else { "Finished with errors.".to_string() };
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
        core.fire("fault", "Scheduled Task failed", &format!("{name} ({repo}): {summary}"));
        core.tray_note("AEMU: Scheduled Task failed", &format!("{name}: {summary}"));
    }
    let mut busy = core.busy.lock().unwrap();
    busy.remove(&id);
    busy.remove(&stop);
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
                    core.fire("fault", "Scheduled Task missed", &format!("{name}: {note}"));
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
        if ticks % 120 == 30 && !core.is_runner() && !core.db.list("rrevoke").is_empty() {
            let me = core.clone();
            tokio::spawn(async move {
                me.runner_flush().await;
            });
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
