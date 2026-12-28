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

const BANNER: &[u8] = include_bytes!("../../assets/email-banner.jpg");

fn escape(given: &str) -> String {
    given.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn tone(trigger: &str) -> (&'static str, &'static str, &'static str, &'static str) {
    match trigger {
        "fault" => ("Fault", "#c8323b", "#fdecee", "a fault"),
        "workflow_error" => ("Run failed", "#c8323b", "#fdecee", "a run that failed"),
        "repo_error" => ("Repository problem", "#b25c00", "#fff3e0", "a repository problem"),
        "build_success" => ("Build ready", "#0b7a4b", "#e6f7ef", "a finished build"),
        "run_success" => ("Run succeeded", "#0b7a4b", "#e6f7ef", "a run that succeeded"),
        "repo_success" => ("Repository updated", "#0b7a4b", "#e6f7ef", "a repository update"),
        "log_on" => ("Sign-in", "#0b4fd6", "#e8f0ff", "a sign-in"),
        "test" => ("Test", "#0b4fd6", "#e8f0ff", "a test"),
        _ => ("Notice", "#0b4fd6", "#e8f0ff", "a Scheduled Task's Notify event"),
    }
}

fn repo_in(body: &str) -> Option<String> {
    let shaped = |given: &str| -> Option<String> {
        let (owner, name) = given.split_once('/')?;
        let fine = |part: &str, extra: &[char]| !part.is_empty() && part.len() <= 100 && part.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(&c));
        (fine(owner, &['-']) && fine(name, &['-', '_', '.']) && !name.ends_with('.')).then(|| format!("{owner}/{name}"))
    };
    let words: Vec<&str> = body.split_whitespace().collect();
    for (at, word) in words.iter().enumerate() {
        let after_in = at > 0 && words[at - 1] == "in";
        let bracketed = word.starts_with('(') && (word.ends_with(')') || word.ends_with("):"));
        let leading = at == 0 && word.ends_with(':');
        if !(after_in || bracketed || leading) {
            continue;
        }
        let bare = word.trim_matches(|c| c == '(' || c == ')' || c == ':' || c == ',');
        if let Some(found) = shaped(bare) {
            return Some(found);
        }
    }
    None
}

pub fn email_html(dest: &Value, trigger: &str, title: &str, body: &str) -> String {
    let (label, strong, soft, why) = tone(trigger);
    let sender = std::env::var("AEMU_NAME").ok().filter(|name| !name.trim().is_empty()).map(|name| format!("the AEMU runner {name}")).unwrap_or_else(|| {
        format!("AEMU on {}", std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "your computer".into()))
    });
    let when = chrono::Local::now().format("%A %e %B %Y, %H:%M").to_string();
    let lines = escape(body).replace("\r\n", "\n").replace('\n', "<br>");
    let peek = escape(&body.chars().take(140).collect::<String>());
    let button = repo_in(body)
        .map(|repo| {
            format!(
                r##"<tr><td style="padding:4px 32px 26px 32px;"><table role="presentation" cellpadding="0" cellspacing="0" border="0"><tr><td bgcolor="#0b4fd6" style="border-radius:8px;"><a href="https://github.com/{repo}/actions" style="display:inline-block;padding:12px 22px;font-family:Arial,Helvetica,sans-serif;font-size:15px;font-weight:bold;color:#ffffff;text-decoration:none;border-radius:8px;">Open {shown} on GitHub</a></td></tr></table></td></tr>"##,
                repo = repo,
                shown = escape(&repo)
            )
        })
        .unwrap_or_default();
    let named = text(dest, "name");
    let because = if named.is_empty() { format!("You are getting this because a notification in AEMU is set to email you about {why}.") } else { format!("You are getting this because the notification &ldquo;{}&rdquo; in AEMU is set to email you about {why}.", escape(named)) };
    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light">
<title>{title}</title>
</head>
<body style="margin:0;padding:0;background-color:#eef1f6;">
<div style="display:none;max-height:0;overflow:hidden;opacity:0;color:#eef1f6;font-size:1px;line-height:1px;">{peek}</div>
<table role="presentation" width="100%" cellpadding="0" cellspacing="0" border="0" bgcolor="#eef1f6" style="background-color:#eef1f6;">
<tr><td align="center" style="padding:24px 12px;">
<table role="presentation" width="600" cellpadding="0" cellspacing="0" border="0" style="width:100%;max-width:600px;background-color:#ffffff;border-radius:14px;overflow:hidden;border:1px solid #d9deea;">
<tr><td bgcolor="#020430" style="background-color:#020430;padding:0;line-height:0;font-size:0;"><img src="cid:aemu-banner" width="600" alt="AEMU. Run anywhere. Monitor everything." style="display:block;width:100%;max-width:600px;height:auto;border:0;color:#ffffff;font-family:Arial,Helvetica,sans-serif;font-size:22px;line-height:60px;text-align:center;"></td></tr>
<tr><td style="background-color:{strong};height:6px;line-height:6px;font-size:0;">&nbsp;</td></tr>
<tr><td style="padding:28px 32px 6px 32px;font-family:Arial,Helvetica,sans-serif;">
<span style="display:inline-block;background-color:{soft};color:{strong};font-size:12px;font-weight:bold;letter-spacing:0.08em;text-transform:uppercase;padding:5px 11px;border-radius:999px;">{label}</span>
<h1 style="margin:14px 0 0 0;font-family:Arial,Helvetica,sans-serif;font-size:24px;line-height:31px;color:#0a1030;font-weight:bold;">{title}</h1>
</td></tr>
<tr><td style="padding:12px 32px 22px 32px;font-family:Arial,Helvetica,sans-serif;font-size:16px;line-height:25px;color:#27304d;">
<div style="border-left:4px solid {strong};background-color:{soft};padding:14px 16px;border-radius:0 8px 8px 0;word-break:break-word;">{lines}</div>
</td></tr>
{button}
<tr><td style="padding:0 32px 24px 32px;">
<table role="presentation" width="100%" cellpadding="0" cellspacing="0" border="0" style="border-top:1px solid #e3e7f0;">
<tr><td style="padding:14px 0 0 0;font-family:Arial,Helvetica,sans-serif;font-size:13px;line-height:20px;color:#5b6480;width:90px;" valign="top">When</td><td style="padding:14px 0 0 0;font-family:Arial,Helvetica,sans-serif;font-size:13px;line-height:20px;color:#27304d;" valign="top">{when}</td></tr>
<tr><td style="padding:4px 0 0 0;font-family:Arial,Helvetica,sans-serif;font-size:13px;line-height:20px;color:#5b6480;width:90px;" valign="top">Sent by</td><td style="padding:4px 0 0 0;font-family:Arial,Helvetica,sans-serif;font-size:13px;line-height:20px;color:#27304d;" valign="top">{sender}</td></tr>
</table>
</td></tr>
<tr><td bgcolor="#f5f7fb" style="background-color:#f5f7fb;padding:16px 32px 18px 32px;font-family:Arial,Helvetica,sans-serif;font-size:12px;line-height:18px;color:#6a7390;border-top:1px solid #e3e7f0;">
{because} To change or stop these emails, open AEMU, then Settings, then Notifications.
</td></tr>
</table>
</td></tr>
</table>
</body>
</html>"##,
        title = escape(title),
        peek = peek,
        strong = strong,
        soft = soft,
        label = label,
        lines = lines,
        button = button,
        when = escape(&when),
        sender = escape(&sender),
        because = because
    )
}

async fn email(dest: &Value, secret: Option<String>, trigger: &str, title: &str, body: &str) -> Result<(), String> {
    use lettre::message::header::ContentType;
    use lettre::message::{Attachment, Mailbox, MultiPart, SinglePart};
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
    let plain = format!("{body}\n\nSent by AEMU. To change or stop these emails, open AEMU, then Settings, then Notifications.");
    let picture = Attachment::new_inline("aemu-banner".to_string()).body(BANNER.to_vec(), ContentType::parse("image/jpeg").map_err(|error| error.to_string())?);
    let styled = MultiPart::related().singlepart(SinglePart::html(email_html(dest, trigger, title, body))).singlepart(picture);
    let message = message.multipart(MultiPart::alternative().singlepart(SinglePart::plain(plain)).multipart(styled)).map_err(|error| error.to_string())?;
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

pub async fn send(http: &reqwest::Client, dest: &Value, secret: Option<String>, extra: Option<String>, trigger: &str, title: &str, body: &str) -> Result<(), String> {
    let both = format!("{title}\n{body}");
    let need = |what: &str| secret.clone().filter(|value| !value.trim().is_empty()).ok_or_else(|| format!("Enter the {what} first"));
    match text(dest, "type") {
        "email" => email(dest, secret, trigger, title, body).await,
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
        self.notify_as(id, "", title, body).await
    }

    pub(crate) async fn notify_as(&self, id: &str, trigger: &str, title: &str, body: &str) -> Result<(), String> {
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
        send(&self.http, &dest, secret, extra, trigger, title, body).await
    }

    pub(crate) async fn notify_test(&self, body: &Value) -> Res {
        let id = text(body, "id");
        match self.notify_as(id, "test", "AEMU test", "This is a test notification from AEMU. If you can read this, notifications to this address are working.").await {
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
            let (me, id, kind, title, body) = (me.clone(), text(&dest, "id").to_string(), trigger.to_string(), title.to_string(), body.to_string());
            tokio::spawn(async move {
                if let Err(error) = me.notify_as(&id, &kind, &title, &body).await {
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
