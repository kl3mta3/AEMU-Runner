use crate::core::{fail, random_hex, text, Core, Res};
use serde_json::{json, Value};

pub const TRIGGERS: [&str; 8] = ["fault", "workflow_error", "repo_error", "build_success", "run_success", "repo_success", "log_on", "tasks"];
pub const KINDS: [&str; 9] = ["email", "slack", "discord", "teams", "telegram", "ntfy", "pushover", "webhook", "desktop"];

fn web(address: &str) -> Result<String, String> {
    let address = address.trim();
    if address.starts_with("https://") || address.starts_with("http://") {
        Ok(address.to_string())
    } else {
        Err("The address must start with https://".into())
    }
}

async fn post(http: &reqwest::Client, request: reqwest::RequestBuilder) -> Result<(), String> {
    let _ = http;
    let response = request.timeout(std::time::Duration::from_secs(20)).send().await.map_err(|error| error.without_url().to_string())?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let body: String = response.text().await.unwrap_or_default().chars().take(200).collect();
    Err(format!("The service answered {}: {}", status.as_u16(), body))
}

async fn email(dest: &Value, secret: Option<String>, title: &str, body: &str) -> Result<(), String> {
    use lettre::message::Mailbox;
    use lettre::transport::smtp::authentication::Credentials;
    use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
    let host = text(dest, "host");
    if host.is_empty() {
        return Err("Enter the mail server".into());
    }
    let from: Mailbox = text(dest, "from").parse().map_err(|_| "The From address is not valid".to_string())?;
    let mut message = Message::builder().from(from).subject(title);
    let mut count = 0;
    for address in text(dest, "to").split([',', ';']).map(str::trim).filter(|each| !each.is_empty()) {
        message = message.to(address.parse().map_err(|_| format!("{address} is not a valid address"))?);
        count += 1;
    }
    if count == 0 {
        return Err("Enter at least one address to send to".into());
    }
    let message = message.body(body.to_string()).map_err(|error| error.to_string())?;
    let port = dest["port"].as_u64().or_else(|| text(dest, "port").parse().ok()).unwrap_or(587) as u16;
    let mut builder = match text(dest, "security") {
        "tls" => AsyncSmtpTransport::<Tokio1Executor>::relay(host).map_err(|error| error.to_string())?,
        "none" => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host),
        _ => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host).map_err(|error| error.to_string())?,
    }
    .port(port)
    .timeout(Some(std::time::Duration::from_secs(20)));
    let user = text(dest, "user");
    if !user.is_empty() {
        builder = builder.credentials(Credentials::new(user.to_string(), secret.unwrap_or_default()));
    }
    builder.build().send(message).await.map(|_| ()).map_err(|error| error.to_string())
}

pub async fn send(http: &reqwest::Client, dest: &Value, secret: Option<String>, extra: Option<String>, title: &str, body: &str) -> Result<(), String> {
    let both = format!("{title}\n{body}");
    let need = |what: &str| secret.clone().filter(|value| !value.trim().is_empty()).ok_or_else(|| format!("Enter the {what} first"));
    match text(dest, "type") {
        "email" => email(dest, secret, title, body).await,
        "slack" => post(http, http.post(web(&need("webhook address")?)?).json(&json!({ "text": format!("*{title}*\n{body}") }))).await,
        "discord" => {
            let content: String = format!("**{title}**\n{body}").chars().take(1900).collect();
            post(http, http.post(web(&need("webhook address")?)?).json(&json!({ "content": content }))).await
        }
        "teams" => post(http, http.post(web(&need("webhook address")?)?).json(&json!({ "text": format!("**{title}**\n\n{body}") }))).await,
        "telegram" => {
            let token = need("bot token")?;
            let chat = text(dest, "chat");
            if chat.is_empty() {
                return Err("Enter the chat ID".into());
            }
            if !token.chars().all(|c| c.is_ascii_alphanumeric() || c == ':' || c == '_' || c == '-') {
                return Err("That does not look like a Telegram bot token".into());
            }
            post(http, http.post(format!("https://api.telegram.org/bot{token}/sendMessage")).json(&json!({ "chat_id": chat, "text": both }))).await
        }
        "ntfy" => {
            let server = if text(dest, "server").is_empty() { "https://ntfy.sh".to_string() } else { web(text(dest, "server"))? };
            let topic = text(dest, "topic");
            if topic.is_empty() || !topic.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                return Err("Enter the topic: letters, numbers, - and _ only".into());
            }
            let mut request = http.post(format!("{}/{}", server.trim_end_matches('/'), topic)).header("Title", title.replace(['\r', '\n'], " ")).body(body.to_string());
            if let Some(token) = secret.filter(|value| !value.trim().is_empty()) {
                request = request.bearer_auth(token.trim());
            }
            post(http, request).await
        }
        "pushover" => {
            let token = need("application token")?;
            let user = text(dest, "user");
            if user.is_empty() {
                return Err("Enter the user key".into());
            }
            post(http, http.post("https://api.pushover.net/1/messages.json").form(&[("token", token.as_str()), ("user", user), ("title", title), ("message", body)])).await
        }
        "webhook" => {
            let address = web(&need("address")?)?;
            let payload = json!({ "app": "AEMU", "title": title, "text": body, "time": chrono::Utc::now().to_rfc3339() });
            let mut request = match text(dest, "method") {
                "PUT" => http.put(address).json(&payload),
                "GET" => http.get(address).query(&[("title", title), ("text", body)]),
                _ => http.post(address).json(&payload),
            };
            if let Some(value) = extra.filter(|value| !value.trim().is_empty()) {
                request = request.header("Authorization", value.trim());
            }
            post(http, request).await
        }
        "desktop" => Ok(()),
        _ => Err("That kind of notification is not known".into()),
    }
}

fn public(dest: &Value, core: &Core) -> Value {
    let mut shown = dest.clone();
    let id = text(dest, "id").to_string();
    shown["hasSecret"] = json!(core.store.load(&format!("notify.{id}")).is_some());
    shown["hasExtra"] = json!(core.store.load(&format!("notify.{id}.extra")).is_some());
    shown
}

impl Core {
    pub(crate) fn notify_list(&self) -> Value {
        Value::Array(self.db.list("notify").iter().map(|dest| public(dest, self)).collect())
    }

    pub(crate) fn notify_save(&self, body: &Value) -> Res {
        let given = body.get("dest").cloned().unwrap_or(Value::Null);
        let kind = text(&given, "type");
        if !KINDS.contains(&kind) {
            return Err(fail("Choose a kind of notification"));
        }
        let mut id = text(&given, "id").to_string();
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
            id = random_hex(8);
        }
        let mut kept = serde_json::Map::new();
        kept.insert("id".into(), json!(id));
        kept.insert("type".into(), json!(kind));
        let name: String = text(&given, "name").chars().take(60).collect();
        kept.insert("name".into(), json!(name));
        kept.insert("enabled".into(), json!(given["enabled"].as_bool().unwrap_or(true)));
        let mut triggers = serde_json::Map::new();
        for trigger in TRIGGERS {
            triggers.insert(trigger.into(), json!(given["triggers"][trigger].as_bool().unwrap_or(false)));
        }
        kept.insert("triggers".into(), Value::Object(triggers));
        for field in ["host", "port", "security", "user", "from", "to", "chat", "server", "topic", "method"] {
            let value: String = match &given[field] {
                Value::Number(number) => number.to_string(),
                _ => text(&given, field).chars().take(300).collect(),
            };
            if !value.is_empty() {
                kept.insert(field.into(), json!(value));
            }
        }
        let dest = Value::Object(kept);
        self.db.put("notify", &id, &dest)?;
        for (field, name) in [("secret", format!("notify.{id}")), ("extra", format!("notify.{id}.extra"))] {
            match body.get(field) {
                Some(Value::String(value)) if !value.is_empty() => self.store.save(&name, Some(value)),
                Some(Value::Bool(false)) => self.store.save(&name, None),
                _ => {}
            }
        }
        Ok(public(&dest, self))
    }

    pub(crate) fn notify_delete(&self, body: &Value) -> Res {
        let id = text(body, "id");
        self.db.remove("notify", id)?;
        self.store.save(&format!("notify.{id}"), None);
        self.store.save(&format!("notify.{id}.extra"), None);
        Ok(json!({}))
    }

    pub(crate) async fn notify_to(&self, id: &str, title: &str, body: &str) -> Result<(), String> {
        let Some(dest) = self.db.get("notify", id) else { return Err("That notification was removed".into()) };
        if text(&dest, "type") == "desktop" {
            return match self.notice.get() {
                Some(show) => {
                    show(title, body);
                    Ok(())
                }
                None => Err("Desktop notices are not available in this copy of AEMU".into()),
            };
        }
        let secret = self.store.load(&format!("notify.{id}"));
        let extra = self.store.load(&format!("notify.{id}.extra"));
        send(&self.http, &dest, secret, extra, title, body).await
    }

    pub(crate) async fn notify_test(&self, body: &Value) -> Res {
        let id = text(body, "id");
        match self.notify_to(id, "AEMU test", "This is a test notification from AEMU.").await {
            Ok(()) => Ok(json!({ "sent": true })),
            Err(error) => Err(fail(error)),
        }
    }

    pub(crate) fn fire(&self, trigger: &str, title: &str, body: &str) {
        let Some(me) = self.arc() else { return };
        for dest in self.db.list("notify") {
            if dest["enabled"] != true || dest["triggers"][trigger] != true {
                continue;
            }
            let (me, id, title, body) = (me.clone(), text(&dest, "id").to_string(), title.to_string(), body.to_string());
            tokio::spawn(async move {
                if let Err(error) = me.notify_to(&id, &title, &body).await {
                    me.db.add_history(chrono::Utc::now().timestamp_millis(), "", "", false, &json!({ "kind": "notify", "text": format!("A notification could not be sent: {error}") }));
                }
            });
        }
    }

    pub(crate) fn tray_note(&self, title: &str, body: &str) {
        if let Some(show) = self.notice.get() {
            show(title, body);
        }
    }
}
