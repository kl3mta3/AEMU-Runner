use crate::core::{fail, random_hex, text, Core, Res};
use serde_json::{json, Value};

pub const TRIGGERS: [&str; 8] = ["fault", "workflow_error", "repo_error", "build_success", "run_success", "repo_success", "log_on", "tasks"];
pub const KINDS: [&str; 12] = ["email", "slack", "discord", "teams", "zoom", "telegram", "sms", "ntfy", "pushover", "webhook", "desktop", "device"];

pub type Pusher = Box<dyn Fn(String, String, String, String) + Send + Sync>;
pub static PUSHER: std::sync::OnceLock<Pusher> = std::sync::OnceLock::new();

struct Ntfy {
    msgs: Vec<Value>,
    tx: tokio::sync::broadcast::Sender<Value>,
    base: String,
    upstream: String,
}

fn ntfy() -> std::sync::MutexGuard<'static, Ntfy> {
    static NTFY: std::sync::OnceLock<std::sync::Mutex<Ntfy>> = std::sync::OnceLock::new();
    NTFY.get_or_init(|| std::sync::Mutex::new(Ntfy { msgs: Vec::new(), tx: tokio::sync::broadcast::channel(256).0, base: String::new(), upstream: String::new() })).lock().unwrap()
}

fn ntfy_topic(topic: &str) -> bool {
    !topic.is_empty() && topic.len() <= 64 && topic.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') && !["api", "hook", "v1", "pair", "relay", "health"].contains(&topic)
}

pub fn ntfy_setup(base: &str, upstream: &str) {
    let mut state = ntfy();
    state.base = base.trim_end_matches('/').to_string();
    state.upstream = upstream.trim_end_matches('/').to_string();
}

pub fn ntfy_note(event: &str, topics: &str) -> Value {
    json!({ "id": random_hex(6), "time": chrono::Utc::now().timestamp(), "event": event, "topic": topics })
}

pub fn ntfy_known(core: &Core, topic: &str) -> bool {
    ntfy_topic(topic) && core.db.get("ntfytopic", topic).is_some()
}

pub fn ntfy_listen() -> tokio::sync::broadcast::Receiver<Value> {
    ntfy().tx.subscribe()
}

pub fn ntfy_cached(topics: &[String], since: &str, poll: bool) -> Vec<Value> {
    let state = ntfy();
    let mine: Vec<&Value> = state.msgs.iter().filter(|found| topics.iter().any(|topic| found["topic"] == topic.as_str())).collect();
    let now = chrono::Utc::now().timestamp();
    let after = |from: i64| mine.iter().filter(|found| found["time"].as_i64().unwrap_or(0) >= from).map(|found| (*found).clone()).collect::<Vec<_>>();
    let all = || mine.iter().map(|found| (*found).clone()).collect::<Vec<_>>();
    let since = since.trim();
    let (digits, unit) = since.split_at(since.find(|c: char| !c.is_ascii_digit()).unwrap_or(since.len()));
    match since {
        "" if poll => all(),
        "" | "none" => Vec::new(),
        "all" => all(),
        "latest" => mine.last().map(|found| vec![(*found).clone()]).unwrap_or_default(),
        _ if !digits.is_empty() && unit.is_empty() && digits.len() >= 9 => after(digits.parse().unwrap_or(0)),
        _ if !digits.is_empty() && ["s", "m", "h", "d"].contains(&unit) => {
            let scale = match unit {
                "s" => 1,
                "m" => 60,
                "h" => 3600,
                _ => 86_400,
            };
            after(now - digits.parse::<i64>().unwrap_or(0).saturating_mul(scale))
        }
        id => match mine.iter().position(|found| found["id"] == id) {
            Some(at) => mine[at + 1..].iter().map(|found| (*found).clone()).collect(),
            None => all(),
        },
    }
}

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

fn repo_shaped(given: &str) -> Option<String> {
    let (owner, name) = given.split_once('/')?;
    let fine = |part: &str, extra: &[char]| !part.is_empty() && part.len() <= 100 && part.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(&c));
    (fine(owner, &['-']) && fine(name, &['-', '_', '.']) && !name.ends_with('.')).then(|| format!("{owner}/{name}"))
}

pub fn repo_wanted(dest: &Value, repo: &str) -> bool {
    let Some(list) = dest["repos"].as_array() else { return true };
    repo.is_empty() || list.iter().any(|one| one.as_str().is_some_and(|name| name.eq_ignore_ascii_case(repo)))
}

fn repo_in(body: &str) -> Option<String> {
    let shaped = repo_shaped;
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

fn phone_number(given: &str) -> Result<String, String> {
    let digits: String = given.chars().filter(|c| c.is_ascii_digit()).collect();
    let plus = given.trim().starts_with('+');
    if given.chars().any(|c| !(c.is_ascii_digit() || " +-().".contains(c))) {
        return Err(format!("{} is not a phone number", given.trim()));
    }
    let full = if plus {
        digits
    } else if digits.len() == 10 {
        format!("1{digits}")
    } else if digits.len() == 11 && digits.starts_with('1') {
        digits
    } else {
        return Err(format!("Write {} with its country code, such as +15551234567", given.trim()));
    };
    if full.len() < 8 || full.len() > 15 {
        return Err(format!("{} is not a phone number", given.trim()));
    }
    Ok(format!("+{full}"))
}

async fn sms(http: &reqwest::Client, dest: &Value, token: String, title: &str, body: &str) -> Result<(), String> {
    let account = text(dest, "user").trim();
    if account.len() != 34 || !account.starts_with("AC") || !account.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("Enter the Twilio Account SID. It starts with AC and is 34 characters long".into());
    }
    let from = text(dest, "from").trim();
    if from.is_empty() {
        return Err("Enter the Twilio number the texts are sent from".into());
    }
    let service = from.len() == 34 && from.starts_with("MG") && from.chars().all(|c| c.is_ascii_alphanumeric());
    let sender = if service { from.to_string() } else { phone_number(from)? };
    let mut numbers = Vec::new();
    for each in text(dest, "to").split([',', ';', '\n']).map(str::trim).filter(|each| !each.is_empty()) {
        let number = phone_number(each)?;
        if !numbers.contains(&number) {
            numbers.push(number);
        }
    }
    if numbers.is_empty() {
        return Err("Enter at least one phone number to text".into());
    }
    let message: String = if title.starts_with("AEMU") { format!("{title}\n{body}") } else { format!("AEMU: {title}\n{body}") }.chars().take(600).collect();
    let host = if cfg!(debug_assertions) { std::env::var("AEMU_TWILIO_HOST").unwrap_or_else(|_| "https://api.twilio.com".to_string()) } else { "https://api.twilio.com".to_string() };
    let address = format!("{}/2010-04-01/Accounts/{account}/Messages.json", host.trim_end_matches('/'));
    let mut failed = Vec::new();
    for number in &numbers {
        let form = [("To", number.as_str()), (if service { "MessagingServiceSid" } else { "From" }, sender.as_str()), ("Body", message.as_str())];
        let sent = http.post(&address).basic_auth(account, Some(token.trim())).form(&form).timeout(std::time::Duration::from_secs(20)).send().await;
        let shown = format!("...{}", &number[number.len().saturating_sub(4)..]);
        match sent {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => {
                let status = response.status().as_u16();
                let said: Value = response.json().await.unwrap_or(Value::Null);
                let why: String = text(&said, "message").chars().take(160).collect();
                if status == 401 {
                    return Err("Twilio refused the Account SID or Auth Token".into());
                }
                failed.push(if why.is_empty() { format!("{shown}: Twilio answered {status}") } else { format!("{shown}: {why}") });
            }
            Err(error) => failed.push(format!("{shown}: {}", error.without_url())),
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("{} of {} texts were not sent. {}", failed.len(), numbers.len(), failed.join("; ")))
    }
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
        "zoom" => {
            let address = web(&need("endpoint address")?)?;
            let token = extra.filter(|value| !value.trim().is_empty()).ok_or_else(|| "Enter the verification token first".to_string())?;
            let mut found = reqwest::Url::parse(&address).map_err(|_| "That is not a valid Zoom endpoint address".to_string())?;
            if !found.query_pairs().any(|(name, _)| name == "format") {
                found.query_pairs_mut().append_pair("format", "message");
            }
            post(http, http.post(found).header("Authorization", token.trim()).header("Content-Type", "application/json").body(both)).await
        }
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
        "sms" => sms(http, dest, need("Twilio Auth Token")?, title, body).await,
        "ntfy" => {
            let own = text(dest, "via") == "custom" || (text(dest, "via").is_empty() && !text(dest, "server").is_empty());
            let server = if own { web(text(dest, "server"))? } else { "https://ntfy.sh".to_string() };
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
        "webhook" => post(http, webhook(http, dest, &need("address")?, extra, title, body)?).await,
        "desktop" | "device" => Ok(()),
        _ => Err("That kind of notification is not known".into()),
    }
}

fn webhook(http: &reqwest::Client, dest: &Value, address: &str, extra: Option<String>, title: &str, body: &str) -> Result<reqwest::RequestBuilder, String> {
    let address = web(address)?;
    let payload = json!({ "app": "AEMU", "title": title, "text": body, "time": chrono::Utc::now().to_rfc3339() });
    let mut request = match text(dest, "method") {
        "PUT" => http.put(address).json(&payload),
        "GET" => http.get(address).query(&[("title", title), ("text", body)]),
        _ => http.post(address).json(&payload),
    };
    if let Some(value) = extra.map(|value| value.trim().to_string()).filter(|value| !value.is_empty()) {
        let header = if value.contains(char::is_whitespace) { value } else { format!("Bearer {value}") };
        request = request.header("Authorization", header);
    }
    Ok(request)
}

fn public(dest: &Value, core: &Core) -> Value {
    let mut shown = dest.clone();
    let id = text(dest, "id").to_string();
    shown["hasSecret"] = json!(core.store.load(&format!("notify.{id}")).is_some());
    shown["hasExtra"] = json!(core.store.load(&format!("notify.{id}.extra")).is_some());
    if text(dest, "type") == "ntfy" && text(dest, "via").is_empty() {
        shown["via"] = json!(if text(dest, "server").is_empty() { "public" } else { "custom" });
    }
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
        for field in ["host", "port", "security", "user", "from", "to", "chat", "server", "topic", "method", "via", "device"] {
            let value: String = match &given[field] {
                Value::Number(number) => number.to_string(),
                _ => text(&given, field).chars().take(300).collect(),
            };
            if !value.is_empty() {
                kept.insert(field.into(), json!(value));
            }
        }
        if let Some(list) = given["repos"].as_array() {
            let mut repos: Vec<String> = Vec::new();
            for one in list.iter().filter_map(|one| one.as_str()).filter_map(|one| repo_shaped(one.trim())) {
                if repos.len() < 500 && !repos.iter().any(|had| had.eq_ignore_ascii_case(&one)) {
                    repos.push(one);
                }
            }
            if repos.is_empty() {
                return Err(fail("Choose at least one repository, or switch back to All repositories"));
            }
            kept.insert("repos".into(), json!(repos));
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
        if text(&dest, "type") == "device" {
            let phone = text(&dest, "device");
            if self.is_runner() || self.db.get("phone", phone).is_none() {
                return Err("The paired device this notification goes to was removed. Choose another one in Settings, Notifications.".into());
            }
            let note = random_hex(8);
            self.db.put("pnote", &note, &json!({ "id": note, "phone": phone, "title": title, "body": body, "trigger": trigger, "at": chrono::Utc::now().timestamp_millis() })).map_err(|error| error.message)?;
            let mut held: Vec<Value> = self.db.list("pnote").into_iter().filter(|each| text(each, "phone") == phone).collect();
            held.sort_by_key(|each| each["at"].as_i64().unwrap_or(0));
            while held.len() > 100 {
                let _ = self.db.remove("pnote", text(&held.remove(0), "id"));
            }
            if let Some(push) = PUSHER.get() {
                push(phone.to_string(), note, title.to_string(), body.to_string());
            }
            return Ok(());
        }
        if text(&dest, "type") == "ntfy" {
            if let Some(runner) = text(&dest, "via").strip_prefix("runner:") {
                let sent = json!({ "topic": text(&dest, "topic"), "title": title, "message": body });
                return if self.is_runner() { self.ntfy_op("ntfyPublish", &sent).await } else { self.runner_call(runner, "ntfyPublish", sent).await }.map(|_| ()).map_err(|error| error.message);
            }
        }
        let secret = self.store.load(&format!("notify.{id}"));
        let extra = self.store.load(&format!("notify.{id}.extra"));
        send(&self.http, &dest, secret, extra, trigger, title, body).await
    }

    pub(crate) async fn notify_saved(&self, body: &Value) -> Res {
        let saved = self.notify_save(body)?;
        if text(&saved, "type") == "ntfy" && !self.is_runner() {
            if let Some(runner) = text(&saved, "via").strip_prefix("runner:") {
                self.runner_call(runner, "ntfyTopic", json!({ "topic": text(&saved, "topic") })).await.map_err(|error| fail(format!("Saved, but the runner could not be told about the topic: {}", error.message)))?;
            }
        }
        Ok(saved)
    }

    pub(crate) async fn ntfy_op(&self, name: &str, body: &Value) -> Res {
        let topic = text(body, "topic");
        if !ntfy_topic(topic) {
            return Err(fail("The topic may only have letters, numbers, - and _, and at most 64 of them"));
        }
        if self.db.get("ntfytopic", topic).is_none() {
            if self.db.list("ntfytopic").len() >= 200 {
                return Err(fail("This runner already has 200 topics"));
            }
            self.db.put("ntfytopic", topic, &json!({ "id": topic, "at": chrono::Utc::now().timestamp_millis() }))?;
        }
        if name != "ntfyPublish" {
            return Ok(json!({ "topic": topic }));
        }
        let now = chrono::Utc::now().timestamp();
        let id = random_hex(6);
        let title: String = text(body, "title").replace(['\r', '\n'], " ").chars().take(250).collect();
        let message: String = text(body, "message").chars().take(4000).collect();
        let made = json!({ "id": id, "time": now, "expires": now + 43_200, "event": "message", "topic": topic, "title": title, "message": message, "priority": 3 });
        let forward = {
            let mut state = ntfy();
            state.msgs.retain(|found| found["expires"].as_i64().unwrap_or(0) > now);
            if state.msgs.len() >= 500 {
                state.msgs.remove(0);
            }
            state.msgs.push(made.clone());
            let _ = state.tx.send(made.clone());
            (!state.base.is_empty() && !state.upstream.is_empty()).then(|| format!("{}/{}", state.upstream, crate::core::sha_hex(&format!("{}/{topic}", state.base))))
        };
        if let Some(address) = forward {
            let http = self.http.clone();
            tokio::spawn(async move {
                let _ = http.post(address).header("X-Poll-ID", id).header("User-Agent", "aemu-runner").timeout(std::time::Duration::from_secs(10)).body("").send().await;
            });
        }
        Ok(made)
    }

    pub(crate) async fn notify_test(&self, body: &Value) -> Res {
        let id = text(body, "id");
        if let Some(dest) = self.db.get("notify", id).filter(|dest| text(dest, "type") == "webhook") {
            let address = self.store.load(&format!("notify.{id}")).filter(|value| !value.trim().is_empty()).ok_or_else(|| fail("Enter the address first"))?;
            let request = webhook(&self.http, &dest, &address, self.store.load(&format!("notify.{id}.extra")), "AEMU test", "This is a test notification from AEMU.").map_err(fail)?;
            let response = request.timeout(std::time::Duration::from_secs(20)).send().await.map_err(|error| fail(format!("The address could not be reached: {}", error.without_url())))?;
            let status = response.status();
            let answer: String = response.text().await.unwrap_or_default().trim().chars().take(600).collect();
            let said = format!("The server answered {}{}", status.as_u16(), if answer.is_empty() { " with no text.".to_string() } else { format!(": {answer}") });
            return if status.is_success() { Ok(json!({ "sent": true, "answer": said })) } else { Err(fail(said)) };
        }
        match self.notify_as(id, "test", "AEMU test", "This is a test notification from AEMU. If you can read this, notifications to this address are working.").await {
            Ok(()) => Ok(json!({ "sent": true })),
            Err(error) => Err(fail(error)),
        }
    }

    pub(crate) fn fire(&self, trigger: &str, repo: &str, title: &str, body: &str) {
        let Some(me) = self.arc() else { return };
        for dest in self.db.list("notify") {
            if dest["enabled"] != true || dest["triggers"][trigger] != true || !repo_wanted(&dest, repo) {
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
