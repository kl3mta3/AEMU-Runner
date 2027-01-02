use base64::Engine;
use rand::RngCore;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;

const API: &str = "https://api.github.com";
const TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const DEVICE_URL: &str = "https://github.com/login/device/code";
pub(crate) const SESSION_WORKFLOW: &str = "aemu-session.yml";
const SESSION_YAML: &str = include_str!("../../workflows/aemu-session.yml");
const STREAM_PY: &str = include_str!("../../workflows/aemu_stream.py");
const OAUTH_CLIENT: &str = "Ov23liryR5afmEMtFbMF";
const OAUTH_SECRET: &str = "";
const OAUTH_SCOPE: &str = "repo workflow read:org user";
const PRICE_URL: &str = "https://docs.github.com/api/article/body?pathname=/en/billing/reference/actions-runner-pricing";
const PRICE_AGE_MS: u64 = 24 * 60 * 60 * 1000;
const BASE_PRICES: [(&str, f64); 6] = [
    ("actions_linux_slim", 0.002),
    ("actions_linux", 0.006),
    ("actions_linux_arm", 0.005),
    ("actions_windows", 0.010),
    ("actions_windows_arm", 0.010),
    ("actions_macos", 0.062),
];
const WAIT_MS: u64 = 15 * 60 * 1000;
pub const PORTS: [u16; 5] = [4780, 4781, 4782, 4783, 4784];

#[derive(Debug, Serialize)]
pub struct Fail {
    pub status: u16,
    pub message: String,
}

pub type Res<T = Value> = Result<T, Fail>;

pub(crate) fn fail(message: impl Into<String>) -> Fail {
    Fail { status: 400, message: message.into() }
}

fn signed_out() -> Fail {
    Fail { status: 401, message: "Not signed in".into() }
}

impl From<reqwest::Error> for Fail {
    fn from(error: reqwest::Error) -> Fail {
        let mut why = String::new();
        let mut inner = std::error::Error::source(&error);
        while let Some(found) = inner {
            let text = found.to_string();
            if !why.contains(&text) {
                why.push_str(": ");
                why.push_str(&text);
            }
            inner = found.source();
        }
        Fail { status: 502, message: format!("Could not reach GitHub: {}{}", error.without_url(), why) }
    }
}

impl From<std::io::Error> for Fail {
    fn from(error: std::io::Error) -> Fail {
        Fail { status: 500, message: error.to_string() }
    }
}

pub enum Page {
    Html(u16, String),
    Redirect(String),
}

#[derive(Default)]
struct Refused {
    since: u64,
    times: u32,
    again: u64,
}

const REFUSED_TIMES: u32 = 5;
const REFUSED_MS: u64 = 15 * 60_000;
const SPARE_REFUSED_MS: u64 = 5 * 60 * 1000;
const SPARE_RETRY_MS: u64 = 30 * 1000;
const CANCELLED: &str = "GitHub confirmed that it cancelled this sign-in. That happens when AEMU is removed under Applications in your GitHub settings, or when one account has more than ten AEMU sign-ins, counting every computer, runner and phone.";

pub enum Store {
    Keyring,
    Memory(Mutex<HashMap<String, String>>),
    Vault(Mutex<()>),
}

fn vault_key() -> Option<[u8; 32]> {
    if let Ok(given) = std::env::var("AEMU_VAULT_KEY") {
        let given = given.trim();
        if given.len() == 64 && given.chars().all(|c| c.is_ascii_hexdigit()) {
            let mut key = [0u8; 32];
            for (index, slot) in key.iter_mut().enumerate() {
                *slot = u8::from_str_radix(&given[index * 2..index * 2 + 2], 16).ok()?;
            }
            return Some(key);
        }
    }
    let file = home().join(".aemu").join("vault.key");
    if let Ok(found) = std::fs::read(&file) {
        if found.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&found);
            return Some(key);
        }
    }
    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    let _ = std::fs::create_dir_all(home().join(".aemu"));
    std::fs::write(&file, key).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
    }
    Some(key)
}

fn vault_read() -> HashMap<String, String> {
    std::fs::read_to_string(home().join(".aemu").join("vault.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn vault_load(name: &str) -> Option<String> {
    use aes_gcm::aead::{Aead, KeyInit};
    let packed = vault_read().get(name).cloned()?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(packed).ok()?;
    if bytes.len() < 13 {
        return None;
    }
    let key = vault_key()?;
    let cipher = aes_gcm::Aes256Gcm::new_from_slice(&key).ok()?;
    let plain = cipher.decrypt(aes_gcm::Nonce::from_slice(&bytes[..12]), &bytes[12..]).ok()?;
    String::from_utf8(plain).ok()
}

fn vault_save(name: &str, value: Option<&str>) {
    use aes_gcm::aead::{Aead, KeyInit};
    let mut all = vault_read();
    match value {
        Some(text) => {
            let Some(key) = vault_key() else { return };
            let Ok(cipher) = aes_gcm::Aes256Gcm::new_from_slice(&key) else { return };
            let mut nonce = [0u8; 12];
            rand::thread_rng().fill_bytes(&mut nonce);
            let Ok(sealed) = cipher.encrypt(aes_gcm::Nonce::from_slice(&nonce), text.as_bytes()) else { return };
            let mut bytes = nonce.to_vec();
            bytes.extend(sealed);
            all.insert(name.to_string(), base64::engine::general_purpose::STANDARD.encode(bytes));
        }
        None => {
            all.remove(name);
        }
    }
    let file = home().join(".aemu").join("vault.json");
    let _ = std::fs::create_dir_all(home().join(".aemu"));
    let fresh = file.with_extension("json.new");
    if std::fs::write(&fresh, serde_json::to_string(&all).unwrap_or_default()).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o600));
    }
    let _ = std::fs::rename(&fresh, &file);
}

impl Store {
    pub fn memory() -> Store {
        Store::Memory(Mutex::new(HashMap::new()))
    }

    pub fn desktop() -> Store {
        if crate::dialogs::keychain_works() {
            Store::Keyring
        } else {
            Store::Vault(Mutex::new(()))
        }
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Store::Keyring => "keychain",
            Store::Memory(_) => "memory",
            Store::Vault(_) => "file",
        }
    }

    pub(crate) fn saves(&self) -> bool {
        !matches!(self, Store::Memory(_))
    }

    pub(crate) fn load(&self, name: &str) -> Option<String> {
        match self {
            Store::Vault(guard) => {
                let _held = guard.lock().unwrap();
                vault_load(name)
            }
            Store::Keyring => crate::dialogs::keychain_load(name),
            Store::Memory(map) => map.lock().unwrap().get(name).cloned(),
        }
    }

    pub(crate) fn save(&self, name: &str, value: Option<&str>) {
        match self {
            Store::Vault(guard) => {
                let _held = guard.lock().unwrap();
                vault_save(name, value)
            }
            Store::Keyring => crate::dialogs::keychain_save(name, value),
            Store::Memory(map) => {
                let mut map = map.lock().unwrap();
                match value {
                    Some(text) => map.insert(name.to_string(), text.to_string()),
                    None => map.remove(name),
                };
            }
        }
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct AppInfo {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    owner: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    app: Option<AppInfo>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    clones: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    lost: HashMap<String, String>,
}

#[derive(PartialEq)]
enum Kind {
    Setup,
    Auth,
    Web,
}

struct Pending {
    kind: Kind,
    state: Option<String>,
    org: String,
    expires: u64,
}

struct Device {
    code: String,
    user_code: String,
    verify_url: String,
    client: String,
    interval: u64,
    next: u64,
    expires: u64,
    error: Option<String>,
}

#[derive(Default)]
struct Session {
    device: Option<Device>,
    refresh_client: Option<String>,
    token: Option<String>,
    refresh: Option<String>,
    expires: u64,
    user: Option<Value>,
    secret: Option<String>,
    config: Config,
    pending: Option<Pending>,
    resumed: bool,
    prices: Option<Value>,
    open: HashMap<String, bool>,
    folder: Option<PathBuf>,
}

pub type Notice = Box<dyn Fn(&str, &str) + Send + Sync>;

pub struct Core {
    pub dev: bool,
    pub key: String,
    pub(crate) http: reqwest::Client,
    pub(crate) store: Store,
    session: Mutex<Session>,
    renewing: tokio::sync::Mutex<()>,
    resuming: tokio::sync::Mutex<u64>,
    doubt: std::sync::atomic::AtomicBool,
    refused: Mutex<Refused>,
    held: std::sync::atomic::AtomicBool,
    spare_at: std::sync::atomic::AtomicU64,
    spare_said: std::sync::atomic::AtomicBool,
    spare_bad: std::sync::atomic::AtomicBool,
    base: OnceLock<String>,
    pub(crate) db: crate::db::Db,
    pub(crate) me: OnceLock<std::sync::Weak<Core>>,
    pub(crate) notice: OnceLock<Notice>,
    pub(crate) busy: Mutex<std::collections::HashSet<String>>,
    pub(crate) jobs: Mutex<HashMap<String, Value>>,
    pub(crate) runner: std::sync::atomic::AtomicBool,
}

pub(crate) fn oauth_secret() -> String {
    if !OAUTH_SECRET.is_empty() {
        return OAUTH_SECRET.to_string();
    }
    let given = std::env::var("AEMU_OAUTH_SECRET").unwrap_or_default().trim().to_string();
    if given.len() == 40 && given.chars().all(|c| c.is_ascii_hexdigit()) {
        given
    } else {
        String::new()
    }
}

pub(crate) fn spare_token() -> Option<String> {
    let given = std::env::var("AEMU_GITHUB_TOKEN").unwrap_or_default().trim().to_string();
    if given.len() < 20 || given.len() > 400 || !code_ok(&given) {
        return None;
    }
    Some(given)
}

pub(crate) fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|time| time.as_millis() as u64).unwrap_or(0)
}

pub(crate) fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buffer);
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn word(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
}

fn code_ok(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn workflow_file(text: &str) -> bool {
    word(text) && (text.ends_with(".yml") || text.ends_with(".yaml"))
}

pub(crate) fn sha_hex(given: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(given.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn text<'a>(body: &'a Value, key: &str) -> &'a str {
    body.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

fn wiki_of(repo: &str) -> Option<&str> {
    repo.len().checked_sub(5).filter(|at| repo.is_char_boundary(*at) && repo[*at..].eq_ignore_ascii_case(".wiki")).map(|at| &repo[..at])
}

fn no_wiki(repo: &str) -> Res<()> {
    match wiki_of(repo) {
        Some(base) => Err(fail(format!("A wiki has no actions, secrets or variables. Pick {base} for that."))),
        None => Ok(()),
    }
}

pub(crate) fn need_repo(body: &Value) -> Res<String> {
    let repo = text(body, "repo");
    let mut parts = repo.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(name), None) if word(owner) && word(name) => Ok(repo.to_string()),
        _ => Err(fail("Pick a repository first")),
    }
}

pub(crate) fn need_id(body: &Value) -> Res<u64> {
    body.get("id")
        .and_then(|value| value.as_u64().or_else(|| value.as_str().and_then(|text| text.parse().ok())))
        .filter(|id| *id > 0)
        .ok_or_else(|| fail("Bad id"))
}

fn api_base() -> String {
    if cfg!(debug_assertions) {
        if let Ok(given) = std::env::var("AEMU_TEST_API") {
            return given;
        }
    }
    API.to_string()
}

fn token_url() -> String {
    if cfg!(debug_assertions) {
        if let Ok(given) = std::env::var("AEMU_TEST_API") {
            return format!("{given}/token");
        }
    }
    TOKEN_URL.to_string()
}

fn http_client() -> reqwest::Client {
    let mut builder = reqwest::Client::builder().user_agent("aemu");
    if let Ok(file) = std::env::var("AEMU_EXTRA_CA") {
        if let Ok(pem) = std::fs::read(file.trim()) {
            for found in reqwest::Certificate::from_pem_bundle(&pem).unwrap_or_default() {
                builder = builder.add_root_certificate(found);
            }
        }
    }
    builder.build().expect("could not build the HTTP client")
}

pub(crate) fn home() -> PathBuf {
    match std::env::var("AEMU_HOME") {
        Ok(given) if !given.trim().is_empty() => PathBuf::from(given),
        _ => dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")),
    }
}

pub(crate) fn branch_ok(name: &str) -> bool {
    !name.is_empty() && !name.contains("..") && name.chars().all(|c| c.is_ascii_alphanumeric() || "_.-/".contains(c))
}

pub(crate) fn notepad_plus() -> Option<PathBuf> {
    if !cfg!(target_os = "windows") {
        return None;
    }
    ["ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|root| PathBuf::from(root).join("Notepad++").join("notepad++.exe"))
        .find(|path| path.exists())
}

pub(crate) fn session_yaml() -> String {
    let script: String = STREAM_PY
        .replace("\r\n", "\n")
        .lines()
        .map(|line| if line.trim().is_empty() { "\n".to_string() } else { format!("    {line}\n") })
        .collect();
    SESSION_YAML.replace("\r\n", "\n").replace("__AEMU_STREAM_PY__\n", &script)
}

fn price_file() -> PathBuf {
    home().join(".aemu").join("prices.json")
}

fn read_prices(page: &str) -> Option<Value> {
    let mut rates = serde_json::Map::new();
    for line in page.lines() {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        if cells.len() < 4 {
            continue;
        }
        let sku = cells[2].trim_matches('`');
        let Some(rate) = cells[3].strip_prefix('$').and_then(|amount| amount.parse::<f64>().ok()) else { continue };
        if BASE_PRICES.iter().any(|(name, _)| *name == sku) && rate > 0.0 && rate < 10.0 {
            rates.insert(sku.to_string(), json!(rate));
        }
    }
    rates.contains_key("actions_linux").then(|| Value::Object(rates))
}

fn config_file() -> PathBuf {
    home().join(".aemu").join("config.json")
}

fn adopt_old_config() {
    let new = config_file();
    let old = home().join(".iemu").join("config.json");
    if new.exists() || !old.exists() {
        return;
    }
    if let Some(dir) = new.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::copy(&old, &new).is_ok() {
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::remove_dir(home().join(".iemu"));
    }
}

fn downloads_dir() -> PathBuf {
    dirs::download_dir().unwrap_or_else(|| home().join("Downloads")).join("AEMU")
}

pub fn esc(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

pub fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>{title}</title><style>body{{font:16px \"Segoe UI\",system-ui,sans-serif;background:#0e1014;color:#e6e9ef;display:grid;place-items:center;height:100vh;margin:0}}main{{max-width:460px;padding:24px;text-align:center}}p{{color:#8b93a3}}button{{font:inherit;padding:10px 18px;border-radius:7px;border:0;background:#4f8cff;color:#fff;cursor:pointer}}</style></head><body><main><h1>{title}</h1>{body}</main></body></html>",
        title = esc(title),
        body = body
    )
}

fn expired_page() -> Page {
    Page::Html(400, page("This link has expired", "<p>Go back to AEMU and start again.</p>"))
}

fn scalar(value: &serde_yaml::Value) -> String {
    match value {
        serde_yaml::Value::String(text) => text.clone(),
        serde_yaml::Value::Bool(flag) => flag.to_string(),
        serde_yaml::Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

fn dispatch_inputs(source: &str) -> (bool, Vec<Value>) {
    let none = (false, Vec::new());
    let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(source) else { return none };
    let Some(top) = doc.as_mapping() else { return none };
    let Some(on) = top.iter().find(|(key, _)| key.as_str() == Some("on") || key.as_bool() == Some(true)).map(|(_, value)| value) else {
        return none;
    };
    match on {
        serde_yaml::Value::String(name) => (name == "workflow_dispatch", Vec::new()),
        serde_yaml::Value::Sequence(items) => (items.iter().any(|item| item.as_str() == Some("workflow_dispatch")), Vec::new()),
        serde_yaml::Value::Mapping(events) => {
            let Some(dispatch) = events.get("workflow_dispatch") else { return none };
            let mut inputs = Vec::new();
            if let Some(specs) = dispatch.get("inputs").and_then(|value| value.as_mapping()) {
                for (name, spec) in specs {
                    let field = |key: &str| spec.get(key).map(scalar).unwrap_or_default();
                    let options: Vec<String> = spec
                        .get("options")
                        .and_then(|value| value.as_sequence())
                        .map(|items| items.iter().map(scalar).collect())
                        .unwrap_or_default();
                    let kind = field("type");
                    inputs.push(json!({
                        "name": scalar(name),
                        "description": field("description"),
                        "type": if kind.is_empty() { "string".to_string() } else { kind },
                        "default": field("default"),
                        "required": spec.get("required").and_then(|value| value.as_bool()).unwrap_or(false),
                        "options": options
                    }));
                }
            }
            (true, inputs)
        }
        _ => none,
    }
}

const LIVE_INPUT: &str = "aemu";
const LIVE_PACKED: [&str; 7] = ["session", "offer", "minutes", "fps", "quality", "shots", "record"];
const LIVE_STEPS: [&str; 4] = ["AEMU live view", "AEMU live view address", "AEMU finish", "AEMU results"];
const LIVE_KINDS: [&str; 3] = ["desktop", "android", "apple"];

const LIVE_RUN: &str = r#"export AEMU_OUT="$RUNNER_TEMP/aemu" AEMU_ANSWER_DIR="$RUNNER_TEMP/aemu-answer"
mkdir -p "$AEMU_OUT/screens" "$AEMU_ANSWER_DIR"
if [ "$RUNNER_OS" = "Linux" ] && [ "$AEMU_KIND" = "desktop" ] && [ -z "${DISPLAY:-}" ]; then
  if ! command -v Xvfb >/dev/null; then
    sudo apt-get update
    sudo apt-get install -y xvfb
  fi
  nohup Xvfb :99 -screen 0 1920x1080x24 >/dev/null 2>&1 &
  export DISPLAY=:99
  echo "DISPLAY=:99" >> "$GITHUB_ENV"
  sleep 2
fi
printf '%s\n' "$AEMU_STREAM_PY" > "$RUNNER_TEMP/aemu_stream.py"
cat > "$RUNNER_TEMP/aemu_run.py" <<'PY'
import asyncio, importlib.util, json, os, re, sys, threading, time
try:
    pack = json.loads(os.environ.get("AEMU_PACK", "") or "{}")
except Exception:
    pack = {}
if len(sys.argv) > 1:
    print("session=" + re.sub(r"[^A-Za-z0-9_-]", "", str(pack.get("session", "")))[:80])
    sys.exit(0)
for key, name in (("offer", "AEMU_OFFER"), ("fps", "AEMU_FPS"), ("quality", "AEMU_QUALITY"), ("shots", "AEMU_KEEP_S"), ("record", "AEMU_RECORD")):
    os.environ[name] = str(pack.get(key, ""))
if os.environ.get("AEMU_KIND") == "apple" and not os.environ.get("AEMU_UDID"):
    os.environ["AEMU_UDID"] = "booted"
out = os.environ.get("AEMU_OUT", ".")
found = importlib.util.spec_from_file_location("aemu_stream", os.path.join(os.path.dirname(os.path.abspath(__file__)), "aemu_stream.py"))
stream = importlib.util.module_from_spec(found)
found.loader.exec_module(stream)
stream.MINUTES = 360
stream.LIMIT = 6 * 3600
def watch():
    while not os.path.exists(os.path.join(out, "stream-stop")):
        time.sleep(1)
    stream.state["stop"] = True
threading.Thread(target=watch, daemon=True).start()
asyncio.run(stream.main())
PY
PY=$(command -v python3.13 || command -v python3.12 || command -v python3.11 || command -v python3 || command -v python)
"$PY" -m venv "$RUNNER_TEMP/aemu-venv" || true
VPY="$RUNNER_TEMP/aemu-venv/bin/python"
[ -x "$VPY" ] || VPY="$RUNNER_TEMP/aemu-venv/Scripts/python.exe"
[ -x "$VPY" ] || VPY="$PY"
"$VPY" -m pip install --quiet --disable-pip-version-check aiortc pillow mss pyautogui || echo "The live view library did not install"
"$VPY" "$RUNNER_TEMP/aemu_run.py" session >> "$GITHUB_OUTPUT"
nohup "$VPY" "$RUNNER_TEMP/aemu_run.py" > "$AEMU_OUT/stream.log" 2>&1 &
echo $! > "$AEMU_OUT/stream.pid"
for I in $(seq 1 90); do [ -f "$AEMU_OUT/stream-ready" ] && break; sleep 1; done
cat "$AEMU_OUT/stream.log" || true"#;

const LIVE_END: &str = r#"OUT="$RUNNER_TEMP/aemu"
touch "$OUT/stream-stop"
for I in $(seq 1 45); do [ -f "$OUT/stream-done" ] && break; sleep 1; done
tail -n 20 "$OUT/stream.log" 2>/dev/null || true"#;

pub(crate) fn live_pack(inputs: &mut serde_json::Map<String, Value>) {
    let mut pack = serde_json::Map::new();
    for name in LIVE_PACKED {
        if let Some(value) = inputs.remove(name) {
            if name != "minutes" {
                pack.insert(name.to_string(), value);
            }
        }
    }
    let on = |name: &str| pack.get(name).and_then(Value::as_str).map(|value| !value.is_empty() && value != "0").unwrap_or(false);
    let wanted = on("offer") || on("record") || on("shots");
    if !on("offer") {
        pack.remove("offer");
        pack.remove("session");
    }
    inputs.insert(LIVE_INPUT.into(), json!(if wanted { Value::Object(pack).to_string() } else { String::new() }));
}

struct Kid {
    key: String,
    rest: String,
    at: usize,
    end: usize,
}

fn yaml_indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn yaml_blank(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with('#') || trimmed == "---"
}

fn yaml_item(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed == "-" || trimmed.starts_with("- ")
}

fn yaml_key(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    let (key, after) = match trimmed.chars().next()? {
        quote @ ('\'' | '"') => {
            let close = trimmed[1..].find(quote)? + 1;
            (trimmed[1..close].to_string(), trimmed[close + 1..].trim_start().strip_prefix(':')?)
        }
        _ => {
            let bytes = trimmed.as_bytes();
            let at = (0..bytes.len()).find(|at| bytes[*at] == b':' && (*at + 1 == bytes.len() || bytes[*at + 1] == b' '))?;
            (trimmed[..at].trim().to_string(), &trimmed[at + 1..])
        }
    };
    let mut rest = after.trim();
    if rest.starts_with('#') {
        rest = "";
    } else if !rest.starts_with('\'') && !rest.starts_with('"') {
        if let Some(cut) = rest.find(" #") {
            rest = rest[..cut].trim();
        }
    }
    Some((key, rest.to_string()))
}

fn yaml_kids(lines: &[String], from: usize, to: usize, above: Option<usize>) -> Vec<Kid> {
    let mut kids: Vec<Kid> = Vec::new();
    let Some(first) = (from..to).find(|at| !yaml_blank(&lines[*at])) else { return kids };
    let level = yaml_indent(&lines[first]);
    if above.map(|above| level <= above).unwrap_or(false) {
        return kids;
    }
    let mut stop = to;
    for at in first..to {
        let line = &lines[at];
        if yaml_blank(line) {
            continue;
        }
        let indent = yaml_indent(line);
        if indent < level {
            stop = at;
            break;
        }
        if indent == level && !yaml_item(line) {
            if let Some(last) = kids.last_mut() {
                last.end = at;
            }
            let (key, rest) = yaml_key(line).unwrap_or_default();
            kids.push(Kid { key, rest, at, end: to });
        }
    }
    if let Some(last) = kids.last_mut() {
        last.end = stop;
    }
    kids
}

fn yaml_tail(lines: &[String], from: usize, end: usize, floor: usize) -> usize {
    let loose = |line: &String| line.trim().is_empty() || (yaml_blank(line) && yaml_indent(line) <= floor);
    (from..end).rev().find(|at| !loose(&lines[*at])).map(|at| at + 1).unwrap_or(from)
}

fn yaml_head(line: &str, rest: &str) -> String {
    match line.rfind(rest) {
        Some(at) if !rest.is_empty() => line[..at].trim_end().to_string(),
        _ => line.trim_end().to_string(),
    }
}

fn yaml_empty(rest: &str) -> bool {
    matches!(rest, "{}" | "null" | "~")
}

type Added = Vec<(String, bool)>;

fn live_input_lines(base: usize, unit: usize) -> Added {
    let (outer, inner) = (" ".repeat(base), " ".repeat(base + unit));
    vec![
        (format!("{outer}{LIVE_INPUT}:"), false),
        (format!("{inner}description: Set by AEMU when it starts this action. Leave it empty."), false),
        (format!("{inner}type: string"), false),
        (format!("{inner}required: false"), false),
        (format!("{inner}default: ''"), false),
    ]
}

fn live_step_lines(indent: usize, kind: &str, gap: bool) -> (Added, Added) {
    let pad = " ".repeat(indent);
    let line = |deep: usize, text: &str| (format!("{pad}{}{text}", " ".repeat(deep)), false);
    let mut start: Added = vec![
        (format!("{pad}- name: {}", LIVE_STEPS[0]), false),
        line(2, "id: aemu_live"),
        line(2, "if: ${{ inputs.aemu != '' }}"),
        line(2, "continue-on-error: true"),
        line(2, "shell: bash"),
        line(2, "env:"),
        line(4, "AEMU_PACK: ${{ inputs.aemu }}"),
        line(4, &format!("AEMU_KIND: {kind}")),
        line(4, "AEMU_STREAM_PY: |"),
    ];
    for each in STREAM_PY.replace("\r\n", "\n").lines() {
        start.push((if each.trim().is_empty() { String::new() } else { format!("{pad}      {each}") }, true));
    }
    start.push(line(2, "run: |"));
    for each in LIVE_RUN.lines() {
        start.push(line(4, each));
    }
    if gap {
        start.push((String::new(), false));
    }
    start.push((format!("{pad}- name: {}", LIVE_STEPS[1]), false));
    for each in [
        "if: ${{ inputs.aemu != '' && steps.aemu_live.outputs.session != '' }}",
        "continue-on-error: true",
        "uses: actions/upload-artifact@v4",
        "with:",
        "  name: aemu-answer-${{ steps.aemu_live.outputs.session }}",
        "  path: ${{ runner.temp }}/aemu-answer",
        "  if-no-files-found: ignore",
        "  retention-days: 1",
    ] {
        start.push(line(2, each));
    }
    if gap {
        start.push((String::new(), false));
    }
    let mut end: Added = Vec::new();
    if gap {
        end.push((String::new(), false));
    }
    end.push((format!("{pad}- name: {}", LIVE_STEPS[2]), false));
    for each in ["if: ${{ always() && inputs.aemu != '' }}", "continue-on-error: true", "shell: bash", "run: |"] {
        end.push(line(2, each));
    }
    for each in LIVE_END.lines() {
        end.push(line(4, each));
    }
    if gap {
        end.push((String::new(), false));
    }
    end.push((format!("{pad}- name: {}", LIVE_STEPS[3]), false));
    for each in [
        "if: ${{ always() && inputs.aemu != '' }}",
        "continue-on-error: true",
        "uses: actions/upload-artifact@v4",
        "with:",
        "  name: aemu-screen-${{ github.job }}-${{ strategy.job-index }}-${{ github.run_id }}",
        "  path: ${{ runner.temp }}/aemu",
        "  if-no-files-found: ignore",
    ] {
        end.push(line(2, each));
    }
    (start, end)
}

fn live_events(rest: &str) -> Option<Vec<String>> {
    let names: Vec<String> = if rest.starts_with('[') && rest.ends_with(']') {
        rest[1..rest.len() - 1].split(',').map(|name| name.trim().trim_matches(|c| c == '\'' || c == '"').to_string()).collect()
    } else {
        vec![rest.trim_matches(|c| c == '\'' || c == '"').to_string()]
    };
    let fine = names.iter().all(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    fine.then_some(names)
}

fn live_trigger(lines: &[String], top: &[Kid], unit: usize) -> Result<Vec<(usize, usize, Added)>, String> {
    let odd = || "AEMU cannot add its option to this action, because of how its \"on\" section is written. Nothing was changed.".to_string();
    let on = top.iter().find(|kid| kid.key == "on" || kid.key == "true").ok_or_else(odd)?;
    let pad = |count: usize| " ".repeat(count);
    let mut edits = Vec::new();
    if !on.rest.is_empty() {
        let names = live_events(&on.rest).filter(|names| names.iter().any(|name| name == "workflow_dispatch")).ok_or_else(odd)?;
        let mut made: Added = vec![(yaml_head(&lines[on.at], &on.rest), false)];
        for name in &names {
            made.push((format!("{}{name}:", pad(unit)), false));
            if name == "workflow_dispatch" {
                made.push((format!("{}inputs:", pad(unit * 2)), false));
                made.extend(live_input_lines(unit * 3, unit));
            }
        }
        edits.push((on.at, 1, made));
        return Ok(edits);
    }
    let first = (on.at + 1..on.end).find(|at| !yaml_blank(&lines[*at])).ok_or_else(odd)?;
    if yaml_item(&lines[first]) {
        let level = yaml_indent(&lines[first]);
        let mut seen = false;
        for at in first..on.end {
            if yaml_blank(&lines[at]) {
                continue;
            }
            let name = lines[at].trim().strip_prefix('-').map(str::trim).unwrap_or("").to_string();
            let names = live_events(&name).filter(|names| names.len() == 1 && yaml_indent(&lines[at]) == level).ok_or_else(odd)?;
            let mut made: Added = vec![(format!("{}{}:", pad(level), names[0]), false)];
            if names[0] == "workflow_dispatch" {
                seen = true;
                made.push((format!("{}inputs:", pad(level + unit)), false));
                made.extend(live_input_lines(level + unit * 2, unit));
            }
            edits.push((at, 1, made));
        }
        return if seen { Ok(edits) } else { Err(odd()) };
    }
    let events = yaml_kids(lines, on.at + 1, on.end, Some(yaml_indent(&lines[on.at])));
    let dispatch = events.iter().find(|kid| kid.key == "workflow_dispatch").ok_or_else(odd)?;
    let level = yaml_indent(&lines[dispatch.at]);
    if !dispatch.rest.is_empty() && !yaml_empty(&dispatch.rest) {
        return Err(odd());
    }
    let parts = yaml_kids(lines, dispatch.at + 1, dispatch.end, Some(level));
    let Some(inputs) = parts.iter().find(|kid| kid.key == "inputs") else {
        let deep = parts.first().map(|kid| yaml_indent(&lines[kid.at])).unwrap_or(level + unit);
        let mut made: Added = vec![(yaml_head(&lines[dispatch.at], &dispatch.rest), false), (format!("{}inputs:", pad(deep)), false)];
        made.extend(live_input_lines(deep + unit, unit));
        if dispatch.rest.is_empty() {
            made.remove(0);
            edits.push((dispatch.at + 1, 0, made));
        } else {
            edits.push((dispatch.at, 1, made));
        }
        return Ok(edits);
    };
    let inner = yaml_indent(&lines[inputs.at]);
    if !inputs.rest.is_empty() {
        if !yaml_empty(&inputs.rest) {
            return Err(odd());
        }
        let mut made: Added = vec![(yaml_head(&lines[inputs.at], &inputs.rest), false)];
        made.extend(live_input_lines(inner + unit, unit));
        edits.push((inputs.at, 1, made));
        return Ok(edits);
    }
    let fields = yaml_kids(lines, inputs.at + 1, inputs.end, Some(inner));
    let deep = fields.first().map(|kid| yaml_indent(&lines[kid.at])).unwrap_or(inner + unit);
    let gap = fields.len() > 1 && fields[1..].iter().any(|kid| lines[kid.at - 1].trim().is_empty());
    let mut made = live_input_lines(deep, unit);
    if gap {
        made.insert(0, (String::new(), false));
    }
    edits.push((yaml_tail(lines, inputs.at + 1, inputs.end, deep), 0, made));
    Ok(edits)
}

fn live_guess(text: &str) -> &'static str {
    let lower = text.to_lowercase();
    if lower.contains("android-emulator-runner") || lower.contains("emulator -avd") || lower.contains("avdmanager") {
        "android"
    } else if lower.contains("simctl") || lower.contains("platform=ios simulator") || lower.contains("iphonesimulator") {
        "apple"
    } else {
        "desktop"
    }
}

fn live_plain(doc: &serde_yaml::Value, jobs: &[String]) -> Option<serde_yaml::Value> {
    use serde_yaml::{Mapping, Value as Yaml};
    let mut top = doc.as_mapping()?.clone();
    let key = top.keys().find(|key| key.as_str() == Some("on") || key.as_bool() == Some(true))?.clone();
    let mut events = match top.get(&key)? {
        Yaml::String(name) => Mapping::from_iter([(Yaml::String(name.clone()), Yaml::Null)]),
        Yaml::Sequence(names) => names.iter().map(|name| (name.clone(), Yaml::Null)).collect(),
        Yaml::Mapping(events) => events.clone(),
        _ => return None,
    };
    let mut dispatch = events.get("workflow_dispatch").and_then(Yaml::as_mapping).cloned().unwrap_or_default();
    let mut inputs = dispatch.get("inputs").and_then(Yaml::as_mapping).cloned().unwrap_or_default();
    inputs.remove(LIVE_INPUT);
    dispatch.insert("inputs".into(), Yaml::Mapping(inputs));
    events.insert("workflow_dispatch".into(), Yaml::Mapping(dispatch));
    top.insert(key, Yaml::Mapping(events));
    let mut all = top.get("jobs")?.as_mapping()?.clone();
    for id in jobs {
        let mut job = all.get(id.as_str())?.as_mapping()?.clone();
        let steps: Vec<Yaml> = job
            .get("steps")?
            .as_sequence()?
            .iter()
            .filter(|step| !LIVE_STEPS.contains(&step.get("name").and_then(Yaml::as_str).unwrap_or("")))
            .cloned()
            .collect();
        job.insert("steps".into(), Yaml::Sequence(steps));
        all.insert(id.as_str().into(), Yaml::Mapping(job));
    }
    top.insert("jobs".into(), Yaml::Mapping(all));
    Some(Yaml::Mapping(top))
}

fn live_plan(source: &str, wanted: Option<Vec<String>>, kinds: &Value) -> Result<Value, String> {
    let windows = source.contains("\r\n");
    let clean = source.replace("\r\n", "\n");
    let unreadable = || "AEMU could not read this action's file. Nothing was changed.".to_string();
    let doc: serde_yaml::Value = serde_yaml::from_str(&clean).map_err(|_| unreadable())?;
    let (startable, inputs) = dispatch_inputs(&clean);
    if !startable {
        return Err("This action cannot be started by hand, so AEMU's options would never be used. Its file needs a \"workflow_dispatch\" trigger first.".into());
    }
    let named = |name: &str| inputs.iter().any(|input| input["name"] == name);
    if named(LIVE_INPUT) || (named("offer") && named("session")) {
        return Ok(json!({ "already": true }));
    }
    let lines: Vec<String> = clean.split('\n').map(String::from).collect();
    let top = yaml_kids(&lines, 0, lines.len(), None);
    let jobs = top.iter().find(|kid| kid.key == "jobs").ok_or_else(unreadable)?;
    let all = yaml_kids(&lines, jobs.at + 1, jobs.end, Some(0));
    let unit = all.first().map(|kid| yaml_indent(&lines[kid.at])).filter(|unit| *unit > 0).unwrap_or(2);
    let mut edits = live_trigger(&lines, &top, unit)?;
    let mut listed = Vec::new();
    let mut chosen = Vec::new();
    for job in &all {
        let parsed = &doc["jobs"][job.key.as_str()];
        let fields = yaml_kids(&lines, job.at + 1, job.end, Some(yaml_indent(&lines[job.at])));
        let steps = fields.iter().find(|kid| kid.key == "steps");
        let first = steps.and_then(|steps| (steps.at + 1..steps.end).find(|at| !yaml_blank(&lines[*at])));
        let why = match (steps, first) {
            (None, _) if fields.iter().any(|kid| kid.key == "uses") => "This job runs another action file, so it has no steps of its own.",
            (None, _) => "This job has no steps.",
            (Some(steps), _) if !steps.rest.is_empty() => "This job's steps are written on one line, which AEMU does not change.",
            (Some(_), Some(first)) if yaml_item(&lines[first]) && parsed["steps"].is_sequence() => "",
            _ => "AEMU could not read this job's steps.",
        };
        let can = why.is_empty();
        let block: String = lines[job.at..job.end].join("\n");
        let kind = kinds[job.key.as_str()].as_str().filter(|kind| LIVE_KINDS.contains(kind)).unwrap_or_else(|| live_guess(&block)).to_string();
        let picked = can && wanted.as_ref().map(|wanted| wanted.contains(&job.key)).unwrap_or(true);
        let runs_on = match &parsed["runs-on"] {
            serde_yaml::Value::Sequence(labels) => labels.iter().map(scalar).collect::<Vec<_>>().join(", "),
            other => scalar(other),
        };
        let name = parsed["name"].as_str().unwrap_or(&job.key).to_string();
        listed.push(json!({ "id": job.key, "name": name, "runsOn": runs_on, "can": can, "why": why, "kind": kind, "picked": picked }));
        if !picked {
            continue;
        }
        let (steps, first) = (steps.unwrap(), first.unwrap());
        let level = yaml_indent(&lines[first]);
        let starts: Vec<usize> = (first..steps.end).filter(|at| !yaml_blank(&lines[*at]) && yaml_indent(&lines[*at]) == level && yaml_item(&lines[*at])).collect();
        let gap = starts.iter().skip(1).any(|at| lines[*at - 1].trim().is_empty());
        let (before, after) = live_step_lines(level, &kind, gap);
        edits.push((first, 0, before));
        edits.push((yaml_tail(&lines, steps.at + 1, steps.end, level), 0, after));
        chosen.push(job.key.clone());
    }
    if !listed.iter().any(|job| job["can"] == true) {
        return Err("None of this action's jobs has steps AEMU can add to. Nothing was changed.".into());
    }
    edits.sort_by_key(|edit| edit.0);
    let mut rows = Vec::new();
    let mut made: Vec<&str> = Vec::new();
    let mut added = 0;
    let mut next = edits.iter().peekable();
    let mut at = 0;
    while at <= lines.len() {
        let mut skip = 0;
        while let Some(edit) = next.peek().copied().filter(|edit| edit.0 == at) {
            for gone in &lines[at + skip..at + skip + edit.1] {
                rows.push(json!({ "t": "-", "s": gone }));
            }
            skip += edit.1;
            for (text, fold) in &edit.2 {
                rows.push(json!({ "t": "+", "s": text, "f": fold }));
                made.push(text);
                added += 1;
            }
            next.next();
        }
        at += skip;
        if skip == 0 {
            if at < lines.len() {
                rows.push(json!({ "t": " ", "s": lines[at] }));
                made.push(&lines[at]);
            }
            at += 1;
        }
    }
    let after = made.join("\n");
    let safe = if chosen.is_empty() {
        true
    } else {
        let changed: Option<serde_yaml::Value> = serde_yaml::from_str(&after).ok();
        let same = changed.as_ref().and_then(|changed| live_plain(changed, &chosen)) == live_plain(&doc, &chosen);
        let counted = changed
            .map(|changed| chosen.iter().all(|id| items_yaml(&changed["jobs"][id.as_str()]["steps"]) == items_yaml(&doc["jobs"][id.as_str()]["steps"]) + LIVE_STEPS.len()))
            .unwrap_or(false);
        same && counted && dispatch_inputs(&after).1.iter().any(|input| input["name"] == LIVE_INPUT)
    };
    if !safe {
        return Err("AEMU could not add its steps to this action without risking other changes, so it stopped. Nothing was changed.".into());
    }
    Ok(json!({
        "already": false,
        "jobs": listed,
        "rows": rows,
        "added": added,
        "after": if windows { after.replace('\n', "\r\n") } else { after },
        "ready": !chosen.is_empty()
    }))
}

fn yaml_text(value: &serde_yaml::Value) -> String {
    serde_yaml::to_string(value).unwrap_or_default().trim_end().to_string()
}

fn yaml_plain(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(text) => Some(text.clone()),
        serde_yaml::Value::Number(number) => Some(number.to_string()),
        serde_yaml::Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn yaml_names(value: Option<&serde_yaml::Value>) -> Option<Vec<String>> {
    match value {
        None | Some(serde_yaml::Value::Null) => Some(Vec::new()),
        Some(serde_yaml::Value::Sequence(list)) => list.iter().map(yaml_plain).collect(),
        Some(other) => yaml_plain(other).map(|one| vec![one]),
    }
}

fn yaml_only(map: &serde_yaml::Mapping, allowed: &[&str]) -> bool {
    map.keys().all(|key| key.as_str().map(|name| allowed.contains(&name)).unwrap_or(false))
}

fn import_step(step: &serde_yaml::Value) -> Value {
    let raw = || json!({ "type": "yaml", "text": yaml_text(step) });
    let Some(map) = step.as_mapping() else { return raw() };
    let get = |name: &str| map.get(name);
    let title = get("name").and_then(yaml_plain).unwrap_or_default();
    let mut when = "ok";
    if let Some(given) = get("if") {
        let said = yaml_plain(given).unwrap_or_default();
        let bare = said.trim().trim_start_matches("${{").trim_end_matches("}}").trim().to_string();
        when = match bare.as_str() {
            "always()" => "always",
            "failure()" => "failed",
            "success()" => "ok",
            _ => return raw(),
        };
    }
    let on_fail = match get("continue-on-error") {
        None => "stop",
        Some(serde_yaml::Value::Bool(true)) => "continue",
        Some(serde_yaml::Value::Bool(false)) => "stop",
        Some(_) => return raw(),
    };
    if let Some(run) = get("run").and_then(|run| run.as_str()) {
        if !yaml_only(map, &["name", "run", "shell", "working-directory", "if", "continue-on-error"]) {
            return raw();
        }
        let shell = get("shell").and_then(yaml_plain).unwrap_or_else(|| "bash".to_string());
        if !["bash", "pwsh", "python"].contains(&shell.as_str()) || get("shell").is_none() {
            return raw();
        }
        return json!({ "type": "run", "title": title, "when": when, "onFail": on_fail, "shell": shell, "text": run.trim_end(), "folder": get("working-directory").and_then(yaml_plain).unwrap_or_default() });
    }
    let Some(uses) = get("uses").and_then(|uses| uses.as_str()) else { return raw() };
    if !yaml_only(map, &["name", "uses", "with", "if", "continue-on-error"]) {
        return raw();
    }
    let empty = serde_yaml::Mapping::new();
    let with = match get("with") {
        None | Some(serde_yaml::Value::Null) => &empty,
        Some(serde_yaml::Value::Mapping(with)) => with,
        Some(_) => return raw(),
    };
    if uses.starts_with("actions/checkout@") && yaml_only(with, &["fetch-depth", "submodules"]) {
        let history = with.get("fetch-depth").and_then(yaml_plain).map(|depth| depth == "0");
        let subs = with.get("submodules").and_then(yaml_plain).map(|subs| subs == "recursive" || subs == "true");
        if history.is_some() || with.get("fetch-depth").is_none() {
            return json!({ "type": "checkout", "title": if title == "Get the code" { String::new() } else { title }, "when": when, "onFail": on_fail, "history": history.unwrap_or(false), "submodules": subs.unwrap_or(false) });
        }
    }
    let mut pairs = Vec::new();
    for (key, value) in with {
        let (Some(key), Some(value)) = (key.as_str(), yaml_plain(value)) else { return raw() };
        if value.contains('\n') {
            return raw();
        }
        pairs.push(json!({ "key": key, "value": value }));
    }
    json!({ "type": "uses", "title": title, "when": when, "onFail": on_fail, "action": uses, "with": pairs })
}

fn workflow_import(content: &str) -> Res {
    let parsed: serde_yaml::Value = serde_yaml::from_str(content).map_err(|error| fail(format!("This action file could not be read: {error}")))?;
    let top = parsed.as_mapping().ok_or_else(|| fail("This action file is empty."))?;
    let mut notes: Vec<String> = Vec::new();
    let mut on = json!({ "manual": false, "inputs": [], "push": false, "pushBranches": "", "pushPaths": "", "tags": false, "tagNames": "", "pr": false, "timer": false, "timerKind": "cron", "cron": "", "timerTime": "02:00", "timerDay": 1, "release": false, "after": false, "afterNames": "", "afterResult": "any", "called": false, "extra": "" });
    let mut extra_on = serde_yaml::Mapping::new();
    let mut extra_top = serde_yaml::Mapping::new();
    let mut permissions = String::new();
    let mut jobs_out: Vec<Value> = Vec::new();
    let mut name = String::new();
    let triggers = |on: &mut Value, extra: &mut serde_yaml::Mapping, key: &str, value: &serde_yaml::Value| {
        let blank = value.is_null() || value.as_mapping().map(|map| map.is_empty()).unwrap_or(false);
        let keep = |extra: &mut serde_yaml::Mapping| {
            extra.insert(serde_yaml::Value::String(key.to_string()), value.clone());
        };
        match key {
            "workflow_dispatch" => {
                let empty = serde_yaml::Mapping::new();
                let map = value.as_mapping().unwrap_or(&empty);
                if !yaml_only(map, &["inputs"]) {
                    return keep(extra);
                }
                let mut inputs = Vec::new();
                for (input, spec) in map.get("inputs").and_then(|inputs| inputs.as_mapping()).unwrap_or(&empty) {
                    let (Some(input), Some(spec)) = (input.as_str(), spec.as_mapping()) else { return keep(extra) };
                    if !yaml_only(spec, &["description", "type", "default", "options", "required"]) || spec.get("required").and_then(|flag| flag.as_bool()) == Some(true) {
                        return keep(extra);
                    }
                    let kind = spec.get("type").and_then(yaml_plain).unwrap_or_else(|| "string".to_string());
                    let about = spec.get("description").and_then(yaml_plain).unwrap_or_default();
                    let default = spec.get("default").and_then(yaml_plain).unwrap_or_default();
                    inputs.push(match kind.as_str() {
                        "boolean" => json!({ "name": input, "about": about, "kind": "tick", "value": default == "true" }),
                        "choice" => json!({ "name": input, "about": about, "kind": "choice", "value": default, "options": yaml_names(spec.get("options")).unwrap_or_default().join(", ") }),
                        "string" => json!({ "name": input, "about": about, "kind": "text", "value": default }),
                        _ => return keep(extra),
                    });
                }
                on["manual"] = json!(true);
                on["inputs"] = json!(inputs);
            }
            "push" => {
                let empty = serde_yaml::Mapping::new();
                let map = value.as_mapping().unwrap_or(&empty);
                let (Some(branches), Some(paths), Some(tags)) = (yaml_names(map.get("branches")), yaml_names(map.get("paths")), yaml_names(map.get("tags"))) else { return keep(extra) };
                if !yaml_only(map, &["branches", "paths", "tags"]) {
                    return keep(extra);
                }
                if map.get("tags").is_some() {
                    on["tags"] = json!(true);
                    on["tagNames"] = json!(tags.join(", "));
                }
                if map.get("tags").is_none() || map.get("branches").is_some() {
                    on["push"] = json!(true);
                    on["pushBranches"] = json!(branches.iter().filter(|branch| branch.as_str() != "**").cloned().collect::<Vec<_>>().join(", "));
                }
                on["pushPaths"] = json!(paths.join(", "));
            }
            "pull_request" if blank => on["pr"] = json!(true),
            "workflow_call" if blank => on["called"] = json!(true),
            "release" => {
                let types = value.as_mapping().and_then(|map| if yaml_only(map, &["types"]) { yaml_names(map.get("types")) } else { None });
                if types == Some(vec!["published".to_string()]) {
                    on["release"] = json!(true);
                } else {
                    keep(extra);
                }
            }
            "schedule" => {
                let crons: Option<Vec<String>> = value.as_sequence().map(|list| list.iter().filter_map(|each| each.get("cron").and_then(yaml_plain)).collect());
                match crons {
                    Some(found) if found.len() == 1 && value.as_sequence().map(|list| list.len()) == Some(1) => {
                        on["timer"] = json!(true);
                        on["cron"] = json!(found[0]);
                    }
                    _ => keep(extra),
                }
            }
            "workflow_run" => {
                let map = value.as_mapping();
                let names = map.and_then(|map| yaml_names(map.get("workflows")));
                let done = map.and_then(|map| yaml_names(map.get("types"))) == Some(vec!["completed".to_string()]);
                match (map, names) {
                    (Some(map), Some(names)) if done && yaml_only(map, &["workflows", "types"]) && !names.is_empty() => {
                        on["after"] = json!(true);
                        on["afterNames"] = json!(names.join(", "));
                    }
                    _ => keep(extra),
                }
            }
            _ => keep(extra),
        }
    };
    for (key, value) in top {
        let key_name = match key {
            serde_yaml::Value::String(text) => text.clone(),
            serde_yaml::Value::Bool(true) => "on".to_string(),
            _ => continue,
        };
        match key_name.as_str() {
            "name" => name = yaml_plain(value).unwrap_or_default(),
            "on" => match value {
                serde_yaml::Value::Mapping(map) => {
                    for (event, spec) in map {
                        if let Some(event) = event.as_str() {
                            triggers(&mut on, &mut extra_on, event, spec);
                        }
                    }
                }
                other => {
                    for event in yaml_names(Some(other)).unwrap_or_default() {
                        triggers(&mut on, &mut extra_on, &event, &serde_yaml::Value::Null);
                    }
                }
            },
            "permissions" => permissions = yaml_text(value),
            "jobs" => {
                let Some(jobs) = value.as_mapping() else { continue };
                for (job_key, job) in jobs {
                    let (Some(job_key), Some(job)) = (job_key.as_str(), job.as_mapping()) else { continue };
                    let mut extra = serde_yaml::Mapping::new();
                    let mut made = json!({ "key": job_key, "name": "", "machine": "ubuntu-latest", "machineRaw": "", "labels": "", "minutes": 360, "needs": [], "environment": "", "matrix": [], "failFast": true, "steps": [], "extra": "" });
                    if job.get("uses").is_some() {
                        notes.push(format!("The job {job_key} calls another workflow, which the builder cannot show. It was left out; add it back by hand if you save."));
                        continue;
                    }
                    for (part, given) in job {
                        let Some(part) = part.as_str() else { continue };
                        match part {
                            "name" => made["name"] = json!(yaml_plain(given).unwrap_or_default()),
                            "timeout-minutes" => match given.as_u64() {
                                Some(minutes) => made["minutes"] = json!(minutes.clamp(1, 360)),
                                None => {
                                    extra.insert(serde_yaml::Value::String(part.to_string()), given.clone());
                                }
                            },
                            "needs" => made["needs"] = json!(yaml_names(Some(given)).unwrap_or_default()),
                            "environment" => match yaml_plain(given) {
                                Some(place) => made["environment"] = json!(place),
                                None => {
                                    extra.insert(serde_yaml::Value::String(part.to_string()), given.clone());
                                }
                            },
                            "runs-on" => match given {
                                serde_yaml::Value::String(machine) if machine.trim() == "${{ matrix.os }}" => made["machine"] = json!("@matrix"),
                                serde_yaml::Value::String(machine) if !machine.contains("${{") => made["machine"] = json!(machine),
                                serde_yaml::Value::Sequence(list) if list.first().and_then(|first| first.as_str()) == Some("self-hosted") && list.iter().all(|each| each.as_str().is_some()) => {
                                    made["machine"] = json!("@self");
                                    made["labels"] = json!(list.iter().skip(1).filter_map(|each| each.as_str()).collect::<Vec<_>>().join(", "));
                                }
                                other => {
                                    made["machine"] = json!("@raw");
                                    made["machineRaw"] = json!(serde_json::to_string(&serde_json::to_value(other).unwrap_or(Value::Null)).unwrap_or_default());
                                }
                            },
                            "strategy" => {
                                let simple = given.as_mapping().filter(|map| yaml_only(map, &["matrix", "fail-fast"])).and_then(|map| {
                                    let matrix = map.get("matrix")?.as_mapping()?;
                                    let mut parts = Vec::new();
                                    for (dim, values) in matrix {
                                        let values: Vec<String> = values.as_sequence()?.iter().map(yaml_plain).collect::<Option<Vec<_>>>()?;
                                        let dim = dim.as_str()?;
                                        if dim == "include" || dim == "exclude" {
                                            return None;
                                        }
                                        parts.push(json!({ "name": dim, "values": values.join(", ") }));
                                    }
                                    Some((parts, map.get("fail-fast").and_then(|flag| flag.as_bool()).unwrap_or(true)))
                                });
                                match simple {
                                    Some((parts, fast)) => {
                                        made["matrix"] = json!(parts);
                                        made["failFast"] = json!(fast);
                                    }
                                    None => {
                                        extra.insert(serde_yaml::Value::String(part.to_string()), given.clone());
                                    }
                                }
                            }
                            "steps" => made["steps"] = Value::Array(given.as_sequence().map(|steps| steps.iter().map(import_step).collect()).unwrap_or_default()),
                            _ => {
                                extra.insert(serde_yaml::Value::String(part.to_string()), given.clone());
                            }
                        }
                    }
                    if made["machine"] == "@matrix" && !items(&made, "matrix").iter().any(|part| part["name"] == "os") {
                        made["machine"] = json!("@raw");
                        made["machineRaw"] = json!("${{ matrix.os }}");
                    }
                    if !extra.is_empty() {
                        made["extra"] = json!(yaml_text(&serde_yaml::Value::Mapping(extra)));
                    }
                    jobs_out.push(made);
                }
            }
            _ => {
                extra_top.insert(serde_yaml::Value::String(key_name), value.clone());
            }
        }
    }
    if !extra_on.is_empty() {
        on["extra"] = json!(yaml_text(&serde_yaml::Value::Mapping(extra_on)));
    }
    if jobs_out.is_empty() {
        return Err(fail("This action file has no jobs the builder can show."));
    }
    notes.push("This action was not made in the builder, so AEMU read what it could. Anything it did not recognise is kept as a Custom step or in a box of extra settings, and comments in the file are lost when you save.".to_string());
    Ok(json!({ "name": name, "on": on, "rawPermissions": permissions, "extraTop": if extra_top.is_empty() { String::new() } else { yaml_text(&serde_yaml::Value::Mapping(extra_top)) }, "jobs": jobs_out, "notes": notes }))
}

fn workflow_check(content: &str) -> Value {
    let parsed: serde_yaml::Value = match serde_yaml::from_str(content) {
        Ok(parsed) => parsed,
        Err(error) => {
            let line = error.location().map(|at| at.line()).unwrap_or(0);
            return json!({ "ok": false, "line": line, "text": format!("The action file is not valid{}: {error}", if line > 0 { format!(" at line {line}") } else { String::new() }) });
        }
    };
    let Some(top) = parsed.as_mapping() else { return json!({ "ok": false, "line": 0, "text": "The action file is empty." }) };
    let has = |name: &str| top.iter().any(|(key, _)| key.as_str() == Some(name) || (name == "on" && key.as_bool() == Some(true)));
    if !has("on") {
        return json!({ "ok": false, "line": 0, "text": "The action file does not say when it runs." });
    }
    let jobs = top.iter().find(|(key, _)| key.as_str() == Some("jobs")).and_then(|(_, value)| value.as_mapping());
    let Some(jobs) = jobs.filter(|jobs| !jobs.is_empty()) else { return json!({ "ok": false, "line": 0, "text": "The action file has no jobs." }) };
    for (name, job) in jobs {
        let steps = job.get("steps").and_then(|steps| steps.as_sequence());
        if job.get("uses").is_none() && steps.map(|steps| steps.is_empty()).unwrap_or(true) {
            return json!({ "ok": false, "line": 0, "text": format!("The job {} has no steps.", name.as_str().unwrap_or("")) });
        }
        for (at, step) in steps.into_iter().flatten().enumerate() {
            if !step.is_mapping() || (step.get("uses").is_none() && step.get("run").is_none()) {
                return json!({ "ok": false, "line": 0, "text": format!("Step {} needs either commands to run or an action to use.", at + 1) });
            }
        }
    }
    json!({ "ok": true })
}

fn items_yaml(value: &serde_yaml::Value) -> usize {
    value.as_sequence().map(Vec::len).unwrap_or(0)
}

fn repo_name(given: &str) -> String {
    let mut name = String::new();
    let mut swapped = false;
    for c in given.trim().chars() {
        let fine = c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
        if fine {
            name.push(c);
        } else if !swapped {
            name.push('-');
        }
        swapped = !fine;
    }
    name
}

fn run_states(status: &str) -> &'static [&'static str] {
    match status {
        "queued" => &["queued", "waiting", "pending", "requested"],
        "running" => &["in_progress"],
        "succeeded" => &["success"],
        "cancelled" => &["cancelled"],
        "failed" => &["failure", "timed_out", "startup_failure"],
        _ => &[],
    }
}

fn slim_run(run: &Value) -> Value {
    json!({
        "id": run["id"],
        "name": if run["display_title"].is_string() { run["display_title"].clone() } else { run["name"].clone() },
        "workflow": run["name"],
        "status": run["status"],
        "conclusion": run["conclusion"],
        "branch": run["head_branch"],
        "event": run["event"],
        "created": run["created_at"],
        "updated": run["updated_at"],
        "url": run["html_url"]
    })
}

fn slim_artifact(artifact: &Value) -> Value {
    json!({
        "id": artifact["id"],
        "name": artifact["name"],
        "size": artifact["size_in_bytes"],
        "expired": artifact["expired"],
        "created": artifact["created_at"],
        "runId": artifact["workflow_run"]["id"]
    })
}

fn slim_repo(repo: &Value) -> Value {
    json!({
        "full": repo["full_name"],
        "owner": repo["owner"]["login"],
        "name": repo["name"],
        "private": repo["private"],
        "pushed": repo["pushed_at"],
        "canPush": repo["permissions"]["push"].as_bool().unwrap_or(false)
    })
}

pub(crate) fn items(value: &Value, key: &str) -> Vec<Value> {
    value.get(key).and_then(Value::as_array).cloned().unwrap_or_default()
}

impl Core {
    pub fn new(store: Store, dev: bool) -> Core {
        if store.saves() {
            adopt_old_config();
        }
        let config = std::fs::read_to_string(config_file())
            .ok()
            .and_then(|text| serde_json::from_str::<Config>(&text).ok())
            .unwrap_or_default();
        let secret = store.load("secret");
        let db = if store.saves() { crate::db::Db::open(Some(&home().join(".aemu").join("aemu.db"))) } else { crate::db::Db::open(None) };
        Core {
            db,
            me: OnceLock::new(),
            notice: OnceLock::new(),
            busy: Mutex::new(std::collections::HashSet::new()),
            jobs: Mutex::new(HashMap::new()),
            runner: std::sync::atomic::AtomicBool::new(false),
            held: std::sync::atomic::AtomicBool::new(false),
            spare_at: std::sync::atomic::AtomicU64::new(0),
            spare_said: std::sync::atomic::AtomicBool::new(false),
            spare_bad: std::sync::atomic::AtomicBool::new(false),
            dev,
            key: random_hex(24),
            http: http_client(),
            store,
            session: Mutex::new(Session { config, secret, ..Session::default() }),
            renewing: tokio::sync::Mutex::new(()),
            resuming: tokio::sync::Mutex::new(0),
            doubt: std::sync::atomic::AtomicBool::new(false),
            refused: Mutex::new(Refused::default()),
            base: OnceLock::new(),
        }
    }

    pub fn attach(self: &std::sync::Arc<Core>) {
        let _ = self.me.set(std::sync::Arc::downgrade(self));
    }

    pub(crate) fn arc(&self) -> Option<std::sync::Arc<Core>> {
        self.me.get().and_then(|weak| weak.upgrade())
    }

    #[allow(dead_code)]
    pub fn set_runner(&self) {
        self.runner.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn is_runner(&self) -> bool {
        self.runner.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_notice(&self, notice: Notice) {
        let _ = self.notice.set(notice);
    }

    pub fn keeps_login(&self) -> bool {
        self.store.load("login").is_some()
    }

    pub(crate) fn signed_in(&self) -> bool {
        let session = self.session.lock().unwrap();
        session.token.is_some() && session.user.is_some()
    }

    pub(crate) fn downloads(&self) -> PathBuf {
        match self.db.setting("downloadsDir").and_then(|value| value.as_str().map(String::from)) {
            Some(folder) if !folder.trim().is_empty() => PathBuf::from(folder),
            _ => downloads_dir(),
        }
    }

    pub fn set_base(&self, url: String) {
        let _ = self.base.set(url);
    }

    pub fn base(&self) -> &str {
        self.base.get().map(String::as_str).unwrap_or("")
    }

    pub fn port(&self) -> u16 {
        self.base().trim_end_matches('/').rsplit(':').next().and_then(|port| port.parse().ok()).unwrap_or(0)
    }

    pub(crate) fn save_config(&self) {
        if matches!(self.store, Store::Memory(_)) {
            return;
        }
        let text = serde_json::to_string_pretty(&self.session.lock().unwrap().config).unwrap_or_default();
        let file = config_file();
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(file, text);
    }

    fn sign_out(&self) {
        {
            let mut session = self.session.lock().unwrap();
            session.token = None;
            session.refresh = None;
            session.expires = 0;
            session.user = None;
            session.device = None;
            session.refresh_client = None;
        }
        self.store.save("login", None);
    }

    fn ended(&self, why: &str) {
        self.sign_out();
        self.accepted();
        let _ = self.db.set_setting("signedOut", &json!({ "at": now(), "why": why }));
        let mut past = self.db.setting("signOuts").and_then(|value| value.as_array().cloned()).unwrap_or_default();
        past.push(json!({ "at": now(), "why": why }));
        let extra = past.len().saturating_sub(20);
        let _ = self.db.set_setting("signOuts", &json!(past[extra..]));
        if self.is_runner() {
            println!("The GitHub sign-in ended: {why}");
        }
        let spare = self.spare();
        if spare {
            self.spare_at.store(0, std::sync::atomic::Ordering::Relaxed);
            self.spare_said.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        let next = if spare { "It is signing itself in again with the token in its settings." } else { "Sign it in again." };
        self.fire("fault", "", "GitHub sign-in ended", &format!("{} is no longer signed in to GitHub: {why} {next}", if self.is_runner() { "An AEMU runner" } else { "AEMU" }));
    }

    pub(crate) fn spare(&self) -> bool {
        self.is_runner() && !self.held.load(std::sync::atomic::Ordering::Relaxed) && spare_token().is_some()
    }

    pub(crate) async fn fall_back(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if self.signed_in() || !self.spare() || now() < self.spare_at.load(Relaxed) {
            return false;
        }
        let Some(token) = spare_token() else { return false };
        match self.set_token(token, None, 0).await {
            Ok(()) => {
                self.spare_at.store(0, Relaxed);
                self.spare_said.store(false, Relaxed);
                self.spare_bad.store(false, Relaxed);
                println!("Signed in to GitHub with the token from AEMU_GITHUB_TOKEN.");
                true
            }
            Err(error) => {
                let refused = error.status == 401;
                self.spare_at.store(now() + if refused { SPARE_REFUSED_MS } else { SPARE_RETRY_MS }, Relaxed);
                if refused && !self.spare_bad.swap(true, Relaxed) {
                    self.spare_said.store(true, Relaxed);
                    println!("GitHub refused the token in AEMU_GITHUB_TOKEN, so the runner needs a new one in its settings. Until then, sign it in with a code from AEMU. The runner also tries the token again every {} minutes.", SPARE_REFUSED_MS / 60_000);
                    self.fire("fault", "", "Runner token refused", "GitHub refused the token in an AEMU runner's settings (AEMU_GITHUB_TOKEN), so it has expired or been deleted. Put a new token in the runner's settings. Until then, sign the runner in with a code from AEMU: Settings, Runners, Sign the runner in to GitHub.");
                }
                if !self.spare_said.swap(true, Relaxed) {
                    if refused {
                        println!("GitHub still refuses the token in AEMU_GITHUB_TOKEN.");
                    } else {
                        println!("GitHub could not be reached to sign in with AEMU_GITHUB_TOKEN ({}). The runner keeps trying.", error.message);
                    }
                }
                false
            }
        }
    }

    async fn let_go(&self, token: &str) {
        let secret = oauth_secret();
        if !token.starts_with("gho_") || secret.is_empty() {
            return;
        }
        let _ = self
            .http
            .delete(format!("{}/applications/{OAUTH_CLIENT}/token", api_base()))
            .basic_auth(OAUTH_CLIENT, Some(&secret))
            .header("Accept", "application/vnd.github+json")
            .timeout(std::time::Duration::from_secs(10))
            .json(&json!({ "access_token": token }))
            .send()
            .await;
    }

    pub(crate) fn in_doubt(&self) -> bool {
        let due = {
            let mut refused = self.refused.lock().unwrap();
            let due = refused.again > 0 && now() >= refused.again;
            if due {
                refused.again = 0;
            }
            due
        };
        let waiting = self.refused.lock().unwrap().again > 0;
        due || (!waiting && self.doubt.swap(false, std::sync::atomic::Ordering::Relaxed))
    }

    async fn cancelled(&self, token: &str) -> Option<bool> {
        let secret = oauth_secret();
        if !token.starts_with("gho_") || secret.is_empty() {
            return None;
        }
        let answer = self
            .http
            .post(format!("{}/applications/{OAUTH_CLIENT}/token", api_base()))
            .basic_auth(OAUTH_CLIENT, Some(&secret))
            .header("Accept", "application/vnd.github+json")
            .timeout(std::time::Duration::from_secs(10))
            .json(&json!({ "access_token": token }))
            .send()
            .await
            .ok()?;
        match answer.status().as_u16() {
            200 => Some(false),
            404 => Some(true),
            _ => None,
        }
    }

    async fn refused(&self, token: &str, message: &str) -> bool {
        let verdict = self.cancelled(token).await;
        if verdict == Some(true) {
            self.ended(CANCELLED);
            return true;
        }
        let (times, since) = {
            let mut refused = self.refused.lock().unwrap();
            if refused.times == 0 {
                refused.since = now();
            }
            refused.times += 1;
            refused.again = now() + 30_000;
            (refused.times, refused.since)
        };
        if verdict.is_none() && times >= REFUSED_TIMES && now().saturating_sub(since) >= REFUSED_MS {
            self.ended(&format!("GitHub kept answering \"{message}\" for {} minutes.", now().saturating_sub(since) / 60_000));
            return true;
        }
        if self.is_runner() && times == 1 {
            println!("GitHub answered \"{message}\", but has not cancelled the sign-in. It is kept and tried again.");
        }
        false
    }

    fn accepted(&self) {
        *self.refused.lock().unwrap() = Refused::default();
    }

    pub(crate) async fn check_in(&self) {
        self.resume().await;
        if self.token().is_err() {
            return;
        }
        if self.refused.lock().unwrap().again > now() {
            return;
        }
        let token = self.token().unwrap_or_default();
        match self.gh(Method::GET, "/user", None).await {
            Ok(_) => self.accepted(),
            Err(error) if error.status == 401 => {
                if self.token().ok().is_some_and(|held| held == token) {
                    self.refused(&token, &error.message).await;
                }
            }
            Err(_) => {}
        }
    }

    fn keep_login(&self) {
        let saved = {
            let session = self.session.lock().unwrap();
            let Some(token) = &session.token else { return };
            json!({ "token": token, "refresh": session.refresh, "expires": session.expires, "client": session.refresh_client }).to_string()
        };
        self.store.save("login", Some(&saved));
    }

    pub(crate) async fn resume(&self) {
        let mut wait = self.resuming.lock().await;
        {
            let mut session = self.session.lock().unwrap();
            if session.resumed || session.token.is_some() || now() < *wait {
                return;
            }
            session.resumed = true;
        }
        let Some(saved) = self.store.load("login").and_then(|text| serde_json::from_str::<Value>(&text).ok()) else { return };
        let Some(token) = saved["token"].as_str() else { return };
        self.session.lock().unwrap().refresh_client = saved["client"].as_str().map(String::from);
        let result = self
            .set_token(token.to_string(), saved["refresh"].as_str().map(String::from), saved["expires"].as_u64().unwrap_or(0))
            .await;
        match result {
            Ok(()) => self.keep_login(),
            Err(error) => {
                let refused = error.status == 401;
                if refused && self.store.load("login").is_some() && self.refused(token, &error.message).await {
                    return;
                }
                self.session.lock().unwrap().resumed = false;
                *wait = now() + if refused { 20_000 } else { 5000 };
                if self.is_runner() && !refused {
                    println!("GitHub could not be reached to sign in ({}). The sign-in is kept and tried again.", error.message);
                }
            }
        }
    }

    fn live(&self, kind: Kind, state: Option<&str>) -> bool {
        let session = self.session.lock().unwrap();
        match &session.pending {
            Some(pending) if pending.kind == kind && now() < pending.expires => match &pending.state {
                Some(expected) => state == Some(expected.as_str()),
                None => true,
            },
            _ => false,
        }
    }

    async fn set_token(&self, token: String, refresh: Option<String>, expires: u64) -> Res<()> {
        {
            let mut session = self.session.lock().unwrap();
            session.token = Some(token);
            session.refresh = refresh;
            session.expires = expires;
        }
        match self.gh(Method::GET, "/user", None).await {
            Ok(user) => {
                let name = user["login"].as_str().unwrap_or("someone").to_string();
                self.session.lock().unwrap().user = Some(user);
                let before = self.store.load("login").and_then(|text| serde_json::from_str::<Value>(&text).ok()).and_then(|saved| saved["token"].as_str().map(String::from));
                self.keep_login();
                self.accepted();
                self.held.store(false, std::sync::atomic::Ordering::Relaxed);
                let _ = self.db.set_setting("signedOut", &Value::Null);
                if let Some(old) = before.filter(|old| Some(old.as_str()) != self.token().ok().as_deref()) {
                    self.let_go(&old).await;
                }
                self.fire("log_on", "", "AEMU signed in", &format!("AEMU signed in to GitHub as {name}."));
                Ok(())
            }
            Err(error) => {
                let mut session = self.session.lock().unwrap();
                session.token = None;
                session.refresh = None;
                session.expires = 0;
                session.user = None;
                session.resumed = false;
                Err(error)
            }
        }
    }

    async fn grant(&self, body: Value) -> Res<()> {
        let answer: Value = self
            .http
            .post(token_url())
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await?
            .json()
            .await
            .unwrap_or(Value::Null);
        let Some(token) = answer["access_token"].as_str() else {
            return Err(Fail {
                status: 401,
                message: answer["error_description"].as_str().unwrap_or("GitHub did not accept the sign-in").to_string(),
            });
        };
        let expires = answer["expires_in"].as_u64().map(|seconds| now() + seconds * 1000).unwrap_or(0);
        self.set_token(token.to_string(), answer["refresh_token"].as_str().map(String::from), expires).await
    }

    fn renew_due(&self) -> bool {
        let session = self.session.lock().unwrap();
        session.refresh.is_some() && session.expires > 0 && now() + 120_000 >= session.expires
    }

    pub(crate) async fn fresh(&self) -> Res<()> {
        if !self.renew_due() {
            return Ok(());
        }
        let _guard = self.renewing.lock().await;
        if !self.renew_due() {
            return Ok(());
        }
        let body = {
            let session = self.session.lock().unwrap();
            let mut body = json!({
                "client_id": session.refresh_client.clone().or_else(|| session.config.client_id.clone()),
                "grant_type": "refresh_token",
                "refresh_token": session.refresh
            });
            if session.refresh_client.is_none() {
                if let Some(secret) = &session.secret {
                    body["client_secret"] = json!(secret);
                }
            }
            body
        };
        let answer: Value = self
            .http
            .post(token_url())
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await?
            .json()
            .await
            .unwrap_or(Value::Null);
        let Some(token) = answer["access_token"].as_str() else {
            let why = answer["error"].as_str().unwrap_or("");
            if ["bad_refresh_token", "invalid_grant"].contains(&why) {
                self.ended("it was not used for too long, so GitHub expired it.");
                return Err(Fail { status: 401, message: "Your sign-in expired. Sign in again.".into() });
            }
            return Err(Fail { status: 502, message: format!("GitHub did not renew the sign-in just now{}. It is kept and tried again.", if why.is_empty() { String::new() } else { format!(" ({why})") }) });
        };
        {
            let mut session = self.session.lock().unwrap();
            session.token = Some(token.to_string());
            session.refresh = answer["refresh_token"].as_str().map(String::from);
            session.expires = answer["expires_in"].as_u64().map(|seconds| now() + seconds * 1000).unwrap_or(0);
        }
        self.keep_login();
        Ok(())
    }

    pub(crate) fn token(&self) -> Res<String> {
        self.session.lock().unwrap().token.clone().ok_or_else(signed_out)
    }

    pub(crate) async fn gh(&self, method: Method, path: &str, body: Option<Value>) -> Res {
        self.token()?;
        self.fresh().await?;
        let token = self.token()?;
        let mut request = self
            .http
            .request(method, format!("{}{path}", api_base()))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await?;
        let status = response.status();
        if status.as_u16() == 204 {
            return Ok(Value::Null);
        }
        let raw = response.text().await?;
        let data: Value = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
        if !status.is_success() {
            if status.as_u16() == 401 && path != "/user" {
                self.doubt.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            let message = data["message"].as_str().map(String::from).unwrap_or_else(|| format!("GitHub answered {}", status.as_u16()));
            return Err(Fail { status: status.as_u16(), message });
        }
        Ok(data)
    }

    pub async fn call(&self, name: &str, body: Value) -> Res {
        if !name.starts_with("login") && !["state", "logout", "devicePoll", "setupStart", "resetApp", "open", "reveal"].contains(&name) && self.token().is_err() {
            self.resume().await;
        }
        let result = match name {
            "state" => {
                self.resume().await;
                self.state()
            }
            "setupStart" => self.setup_start(&body),
            "resetApp" => self.reset_app(),
            "loginStart" => self.login_start(),
            "loginWeb" => self.login_web(),
            "minutes" => Ok(self.minutes(&body).await),
            "prices" => Ok(self.prices().await),
            "answer" => self.answer(&body).await,
            "loginToken" => self.login_token(&body).await,
            "loginDevice" => self.login_device(&body).await,
            "devicePoll" => self.device_poll().await,
            "logout" => {
                let old = self.token().ok();
                self.held.store(true, std::sync::atomic::Ordering::Relaxed);
                self.sign_out();
                let _ = self.db.set_setting("signedOut", &Value::Null);
                if let Some(old) = old {
                    self.let_go(&old).await;
                }
                self.session.lock().unwrap().pending = None;
                Ok(json!({}))
            }
            "repos" => self.repos().await,
            "repo" => self.repo(&body).await,
            "workflow" => self.workflow(&body).await,
            "liveAddPlan" => self.live_add_plan(&body).await,
            "liveAddPush" => self.live_add_push(&body).await,
            "install" => self.install(&body).await,
            "repoFiles" => self.repo_files(&body).await,
            "workflowCheck" => Ok(workflow_check(text(&body, "content"))),
            "workflowText" => self.workflow_text(&body).await,
            "workflowImport" => workflow_import(text(&body, "content")),
            "start" => self.start(&body).await,
            "runs" => self.runs(&body).await,
            "runsAll" => self.runs_all(&body).await,
            "workflowsAll" => self.workflows_all(&body).await,
            "cancel" => self.cancel(&body).await,
            "rerun" => self.rerun(&body).await,
            "run" => self.run(&body).await,
            "jobLog" => self.job_log(&body).await,
            "download" => self.download(&body).await,
            "createRepo" => self.create_repo(&body).await,
            name if name.starts_with("git") => self.git(name, &body).await,
            name if name.starts_with("vault") => self.vault(name, &body).await,
            name if name.starts_with("runner") => self.remote(name, &body).await,
            name if crate::schedule::owns(name) => self.extra(name, &body).await,
            "reveal" => self.reveal(&body),
            "open" => self.open(&body),
            _ => Err(Fail { status: 404, message: "Not found".into() }),
        };
        if let Err(error) = &result {
            if error.status == 401 && name != "logout" {
                self.check_in().await;
            }
        }
        result
    }

    fn state(&self) -> Res {
        let session = self.session.lock().unwrap();
        Ok(json!({
            "signedIn": session.token.is_some() && session.user.is_some(),
            "signedOut": self.db.setting("signedOut").unwrap_or(Value::Null),
            "retrying": session.token.is_none() && !session.resumed && self.keeps_login(),
            "spare": self.spare(),
            "spareRefused": self.is_runner() && spare_token().is_some() && self.spare_bad.load(std::sync::atomic::Ordering::Relaxed),
            "checks": !oauth_secret().is_empty(),
            "user": session.user.as_ref().map(|user| json!({ "login": user["login"], "name": user["name"], "avatar": user["avatar_url"] })),
            "appReady": session.config.app.is_some() && session.secret.is_some(),
            "appName": session.config.app.as_ref().map(|app| app.name.clone()).unwrap_or_default(),
            "pending": session.pending.as_ref().map(|pending| now() < pending.expires).unwrap_or(false),
            "web": session.pending.as_ref().map(|pending| pending.kind == Kind::Web && now() < pending.expires).unwrap_or(false),
            "login": session.device.as_ref().map(|device| json!({ "userCode": device.user_code, "verifyUrl": device.verify_url, "error": device.error })),
            "downloadsDir": self.downloads().to_string_lossy(),
            "notepadPlus": notepad_plus().is_some(),
            "sessionWorkflow": SESSION_WORKFLOW
        }))
    }

    fn setup_start(&self, body: &Value) -> Res {
        let org = text(body, "org");
        if !org.is_empty() && !word(org) {
            return Err(fail("That is not a valid organization name"));
        }
        let state = random_hex(16);
        self.session.lock().unwrap().pending =
            Some(Pending { kind: Kind::Setup, state: Some(state.clone()), org: org.to_string(), expires: now() + WAIT_MS });
        Ok(json!({ "url": format!("{}setup?state={}", self.base(), state) }))
    }

    fn reset_app(&self) -> Res {
        {
            let mut session = self.session.lock().unwrap();
            session.config.app = None;
            session.config.client_id = None;
            session.secret = None;
            session.pending = None;
        }
        self.save_config();
        self.store.save("secret", None);
        Ok(json!({}))
    }

    fn login_start(&self) -> Res {
        let mut session = self.session.lock().unwrap();
        let client = match (&session.config.app, &session.secret, &session.config.client_id) {
            (Some(_), Some(_), Some(client)) => client.clone(),
            _ => return Err(fail("Connect GitHub first")),
        };
        let state = random_hex(16);
        session.pending = Some(Pending { kind: Kind::Auth, state: Some(state.clone()), org: String::new(), expires: now() + WAIT_MS });
        let redirect = urlencoding::encode(&format!("{}auth/callback", self.base())).into_owned();
        Ok(json!({
            "url": format!(
                "https://github.com/login/oauth/authorize?client_id={}&redirect_uri={}&state={}",
                urlencoding::encode(&client),
                redirect,
                state
            )
        }))
    }

    fn login_web(&self) -> Res {
        if oauth_secret().is_empty() {
            return Err(fail("This copy of AEMU was built without its GitHub app secret. Sign in with a code instead."));
        }
        let state = random_hex(16);
        let mut session = self.session.lock().unwrap();
        session.device = None;
        session.pending = Some(Pending { kind: Kind::Web, state: Some(state.clone()), org: String::new(), expires: now() + WAIT_MS });
        Ok(json!({
            "url": format!(
                "https://github.com/login/oauth/authorize?client_id={}&redirect_uri={}&scope={}&state={}",
                OAUTH_CLIENT,
                urlencoding::encode(&format!("{}callback", self.base())),
                urlencoding::encode(OAUTH_SCOPE),
                state
            )
        }))
    }

    async fn prices(&self) -> Value {
        let known = {
            let mut session = self.session.lock().unwrap();
            if session.prices.is_none() && self.store.saves() {
                session.prices = std::fs::read_to_string(price_file()).ok().and_then(|text| serde_json::from_str(&text).ok());
            }
            session.prices.clone()
        };
        if let Some(found) = &known {
            if now() < found["checked"].as_u64().unwrap_or(0) + PRICE_AGE_MS {
                return found.clone();
            }
        }
        let page = match self.http.get(PRICE_URL).send().await {
            Ok(response) if response.status().is_success() => response.text().await.unwrap_or_default(),
            _ => String::new(),
        };
        let mut rates: serde_json::Map<String, Value> = BASE_PRICES.iter().map(|(name, rate)| (name.to_string(), json!(rate))).collect();
        let mut current = false;
        if let Some(old) = known.as_ref().and_then(|found| found["rates"].as_object()) {
            rates.extend(old.clone());
            current = known.as_ref().map(|found| found["current"] == true).unwrap_or(false);
        }
        let mut fetched = known.as_ref().and_then(|found| found["fetched"].as_u64()).unwrap_or(0);
        if let Some(Value::Object(fresh)) = read_prices(&page) {
            rates.extend(fresh);
            current = true;
            fetched = now();
        }
        let found = json!({ "rates": rates, "current": current, "fetched": fetched, "checked": now() });
        self.session.lock().unwrap().prices = Some(found.clone());
        if self.store.saves() {
            let file = price_file();
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(file, found.to_string());
        }
        found
    }

    async fn minutes(&self, body: &Value) -> Value {
        match self.minutes_for(body).await {
            Ok(found) => found,
            Err(error) => json!({ "error": error.message }),
        }
    }

    async fn minutes_for(&self, body: &Value) -> Res {
        let owner = text(body, "owner");
        let year = body["year"].as_u64().unwrap_or(0);
        let month = body["month"].as_u64().unwrap_or(0);
        if !word(owner) || !(2020..=2100).contains(&year) || !(1..=12).contains(&month) {
            return Err(fail("Pick an account first"));
        }
        let me = self.session.lock().unwrap().user.as_ref().and_then(|user| user["login"].as_str().map(String::from)).unwrap_or_default();
        let mine = owner.eq_ignore_ascii_case(&me);
        let account = self.gh(Method::GET, if mine { "/user".to_string() } else { format!("/orgs/{owner}") }.as_str(), None).await;
        let plan = account.ok().and_then(|found| found["plan"]["name"].as_str().map(str::to_lowercase));
        let included = plan.as_deref().and_then(|name| match name {
            "free" => Some(12.0),
            "pro" | "team" | "business" => Some(18.0),
            "enterprise" => Some(300.0),
            _ => None,
        });
        let path = if mine {
            format!("/users/{owner}/settings/billing/usage?year={year}&month={month}")
        } else {
            format!("/organizations/{owner}/settings/billing/usage?year={year}&month={month}")
        };
        let usage = match self.gh(Method::GET, &path, None).await {
            Ok(found) => found,
            Err(error) => {
                let why = match error.status {
                    403 | 404 if mine => format!("GitHub did not share the usage for this account. Sign out and sign in again so AEMU can ask for it. GitHub said: {} ({})", error.message, error.status),
                    403 | 404 => format!("GitHub only shares an organization's usage with its owners and billing managers. GitHub said: {} ({})", error.message, error.status),
                    _ => error.message,
                };
                return Ok(json!({ "error": why, "plan": plan }));
            }
        };
        let base = self.prices().await["rates"]["actions_linux"].as_f64().filter(|rate| *rate > 0.0).unwrap_or(0.006);
        let free: Vec<String> = items(body, "public").iter().filter_map(|name| name.as_str().map(str::to_lowercase)).collect();
        let rows: Vec<Value> = items(&usage, "usageItems")
            .into_iter()
            .filter(|item| {
                let product = item["product"].as_str().unwrap_or("").to_lowercase();
                let unit = item["unitType"].as_str().unwrap_or("").to_lowercase();
                product == "actions" && unit.starts_with("minute")
            })
            .collect();
        let full = |item: &Value| -> String {
            let name = item["repositoryName"].as_str().unwrap_or("").trim().to_lowercase();
            if name.is_empty() || name.contains('/') { name } else { format!("{}/{}", owner.to_lowercase(), name) }
        };
        let mut asked = 0;
        for item in &rows {
            let name = full(item);
            let short = name.rsplit('/').next().unwrap_or("").to_string();
            let mut parts = name.split('/');
            let valid = matches!((parts.next(), parts.next(), parts.next()), (Some(first), Some(second), None) if word(first) && word(second));
            if !valid || self.session.lock().unwrap().open.contains_key(&name) {
                continue;
            }
            if name.starts_with(&format!("{}/", owner.to_lowercase())) && free.contains(&short) {
                self.session.lock().unwrap().open.insert(name, true);
                continue;
            }
            if asked >= 60 {
                continue;
            }
            asked += 1;
            match self.gh(Method::GET, &format!("/repos/{name}"), None).await {
                Ok(found) => {
                    let open = found["private"] == false;
                    self.session.lock().unwrap().open.insert(name, open);
                }
                Err(error) if error.status == 404 => {
                    self.session.lock().unwrap().open.insert(name, false);
                }
                Err(_) => {}
            }
        }
        let mut used = 0.0;
        let mut gross = 0.0;
        let mut net = 0.0;
        let mut ignored = 0.0;
        let mut unnamed = 0.0;
        for item in &rows {
            let name = full(item);
            let minutes = item["quantity"].as_f64().unwrap_or(0.0);
            net += item["netAmount"].as_f64().unwrap_or(0.0);
            if self.session.lock().unwrap().open.get(&name).copied().unwrap_or(false) {
                ignored += minutes;
                continue;
            }
            if name.is_empty() {
                unnamed += minutes;
            }
            used += minutes;
            gross += item["grossAmount"].as_f64().unwrap_or(0.0);
        }
        let left = included.map(|amount| {
            if net >= 0.005 {
                -(net / base).round().max(1.0)
            } else {
                ((amount - gross).max(0.0) / base).round()
            }
        });
        Ok(json!({
            "plan": plan,
            "included": included,
            "includedMinutes": included.map(|amount| (amount / base).round()),
            "left": left,
            "used": used.round(),
            "ignored": ignored.round(),
            "unnamed": unnamed.round(),
            "spent": gross,
            "charged": net
        }))
    }

    async fn login_token(&self, body: &Value) -> Res {
        let token = text(body, "token");
        if token.len() < 20 || token.len() > 400 || !code_ok(token) {
            return Err(fail("That does not look like a GitHub token"));
        }
        match self.set_token(token.to_string(), None, 0).await {
            Ok(()) => Ok(json!({})),
            Err(error) if error.status == 401 => Err(fail("GitHub rejected that token")),
            Err(error) => Err(fail(error.message)),
        }
    }

    async fn login_device(&self, body: &Value) -> Res {
        let given = text(body, "clientId");
        let client = if given.is_empty() { OAUTH_CLIENT } else { given };
        if !word(client) {
            return Err(fail("Enter the GitHub App client ID first"));
        }
        let answer: Value = self
            .http
            .post(DEVICE_URL)
            .header("Accept", "application/json")
            .json(&json!({ "client_id": client, "scope": OAUTH_SCOPE }))
            .send()
            .await?
            .json()
            .await
            .unwrap_or(Value::Null);
        let (Some(code), Some(user_code), Some(verify_url)) =
            (answer["device_code"].as_str(), answer["user_code"].as_str(), answer["verification_uri"].as_str())
        else {
            let reason = answer["error_description"].as_str().or(answer["error"].as_str()).unwrap_or("GitHub refused to start the sign-in");
            return Err(fail(reason));
        };
        let interval = answer["interval"].as_u64().unwrap_or(5) * 1000;
        self.session.lock().unwrap().device = Some(Device {
            code: code.to_string(),
            user_code: user_code.to_string(),
            verify_url: verify_url.to_string(),
            client: client.to_string(),
            interval,
            next: now() + interval,
            expires: now() + answer["expires_in"].as_u64().unwrap_or(900) * 1000,
            error: None,
        });
        Ok(json!({}))
    }

    async fn device_poll(&self) -> Res {
        let (code, client) = {
            let mut session = self.session.lock().unwrap();
            let Some(device) = session.device.as_mut() else { return Ok(json!({})) };
            if device.error.is_some() || now() < device.next {
                return Ok(json!({}));
            }
            if now() > device.expires {
                device.error = Some("The sign-in code expired".into());
                return Ok(json!({}));
            }
            device.next = now() + device.interval;
            (device.code.clone(), device.client.clone())
        };
        let answer: Value = self
            .http
            .post(token_url())
            .header("Accept", "application/json")
            .json(&json!({ "client_id": client, "device_code": code, "grant_type": "urn:ietf:params:oauth:grant-type:device_code" }))
            .send()
            .await?
            .json()
            .await
            .unwrap_or(Value::Null);
        if let Some(token) = answer["access_token"].as_str() {
            let expires = answer["expires_in"].as_u64().map(|seconds| now() + seconds * 1000).unwrap_or(0);
            let result = self.set_token(token.to_string(), answer["refresh_token"].as_str().map(String::from), expires).await;
            let mut session = self.session.lock().unwrap();
            match result {
                Ok(()) => {
                    session.device = None;
                    session.refresh_client = Some(client);
                    drop(session);
                    self.keep_login();
                    return Ok(json!({}));
                }
                Err(error) => {
                    if let Some(device) = session.device.as_mut() {
                        device.error = Some(error.message);
                    }
                }
            }
            return Ok(json!({}));
        }
        let mut session = self.session.lock().unwrap();
        if let Some(device) = session.device.as_mut() {
            match answer["error"].as_str() {
                Some("authorization_pending") | None => {}
                Some("slow_down") => device.interval += 5000,
                Some(other) => device.error = Some(answer["error_description"].as_str().unwrap_or(other).to_string()),
            }
        }
        Ok(json!({}))
    }

    async fn repos(&self) -> Res {
        let app_mode = self.token()?.starts_with("ghu_");
        let mut all: Vec<Value> = Vec::new();
        let mut manage: Option<String> = None;
        let mut slug: Option<String> = None;
        let mut connected: Vec<Value> = Vec::new();
        if app_mode {
            let found = self.gh(Method::GET, "/user/installations?per_page=100", None).await?;
            for installation in items(&found, "installations") {
                connected.push(installation["account"]["login"].clone());
                if slug.is_none() {
                    slug = installation["app_slug"].as_str().map(String::from);
                }
                let id = installation["id"].as_u64().unwrap_or(0);
                for number in 1..=5 {
                    let batch = self
                        .gh(Method::GET, &format!("/user/installations/{id}/repositories?per_page=100&page={number}"), None)
                        .await?;
                    let list = items(&batch, "repositories");
                    let count = list.len();
                    all.extend(list);
                    if count < 100 {
                        break;
                    }
                }
            }
        } else {
            for number in 1..=5 {
                let batch = self
                    .gh(
                        Method::GET,
                        &format!("/user/repos?per_page=100&page={number}&sort=pushed&affiliation=owner,collaborator,organization_member"),
                        None,
                    )
                    .await?;
                let list = batch.as_array().cloned().unwrap_or_default();
                let count = list.len();
                all.extend(list);
                if count < 100 {
                    break;
                }
            }
        }
        let outside: Vec<String> = {
            let listed: std::collections::HashSet<String> = all.iter().map(|repo| text(repo, "full_name").to_lowercase()).collect();
            self.session.lock().unwrap().config.clones.keys().filter(|repo| !listed.contains(*repo)).cloned().collect()
        };
        let answers = futures_util::future::join_all(outside.iter().take(40).map(|repo| self.gh_path_repo(repo))).await;
        for (saved, found) in outside.iter().zip(answers) {
            let Ok(found) = found else { continue };
            let full = text(&found, "full_name").to_string();
            self.rename_clone(saved, &full);
            if !all.iter().any(|repo| text(repo, "full_name").eq_ignore_ascii_case(&full)) {
                all.push(found);
            }
        }
        if app_mode {
            if slug.is_none() {
                slug = self.session.lock().unwrap().config.app.as_ref().map(|app| app.slug.clone());
            }
            manage = slug.as_ref().map(|slug| format!("https://github.com/apps/{slug}/installations/new"));
        }
        let orgs: Vec<Value> = match self.gh(Method::GET, "/user/orgs?per_page=100", None).await {
            Ok(found) => found.as_array().map(|list| list.iter().map(|org| json!({ "login": org["login"], "id": org["id"] })).collect()).unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        Ok(json!({
            "repos": all.iter().map(slim_repo).collect::<Vec<_>>(),
            "orgs": orgs,
            "connected": connected,
            "manageUrl": manage,
            "pickUrl": slug.as_ref().map(|slug| format!("https://github.com/apps/{slug}/installations/select_target")),
            "appMode": app_mode
        }))
    }

    async fn gh_path_repo(&self, repo: &str) -> Res {
        let Some(base) = wiki_of(repo) else { return self.gh(Method::GET, &format!("/repos/{repo}"), None).await };
        let mut found = self.gh(Method::GET, &format!("/repos/{base}"), None).await?;
        if found["has_wiki"] == false {
            return Err(fail(format!("The wiki of {base} is turned off on GitHub.")));
        }
        for key in ["name", "full_name"] {
            found[key] = json!(format!("{}.wiki", text(&found, key)));
        }
        Ok(found)
    }

    async fn git_find(&self, body: &Value) -> Res {
        let repo = crate::git::parse_address(text(body, "url")).map_err(fail)?;
        let found = self.gh_path_repo(&repo).await.map_err(|error| match error.status {
            404 => fail(format!("GitHub did not find {repo}. Check the address. If the repository is private, this sign-in may not be allowed to see it.")),
            _ => error,
        })?;
        let full = text(&found, "full_name").to_string();
        let path = self.clone_path(&full).map(|path| path.to_string_lossy().to_string());
        Ok(json!({ "repo": slim_repo(&found), "path": path }))
    }

    async fn create_repo(&self, body: &Value) -> Res {
        let name = repo_name(text(body, "name"));
        if !name.chars().any(|c| c.is_ascii_alphanumeric()) {
            return Err(fail("Give the repository a name with at least one letter or number"));
        }
        if name.len() > 100 {
            return Err(fail("GitHub allows at most 100 characters in a repository name"));
        }
        let owner = text(body, "owner");
        let me = self.session.lock().unwrap().user.as_ref().and_then(|user| user["login"].as_str().map(String::from)).unwrap_or_default();
        let path = if owner.is_empty() || owner.eq_ignore_ascii_case(&me) {
            "/user/repos".to_string()
        } else if word(owner) {
            format!("/orgs/{owner}/repos")
        } else {
            return Err(fail("Pick an organization first"));
        };
        let private = body.get("private").and_then(Value::as_bool).unwrap_or(true);
        let made = self.gh(Method::POST, &path, Some(json!({ "name": name, "private": private, "auto_init": body["empty"] != true }))).await?;
        Ok(json!({ "repo": slim_repo(&made) }))
    }

    async fn vault(&self, name: &str, body: &Value) -> Res {
        let repo = need_repo(body)?;
        no_wiki(&repo)?;
        let place = text(body, "env").trim().to_string();
        if place.len() > 255 || place.contains(['/', '\\']) {
            return Err(fail("That is not an environment name GitHub accepts"));
        }
        let base = if place.is_empty() { format!("/repos/{repo}/actions") } else { format!("/repos/{repo}/environments/{}", urlencoding::encode(&place)) };
        let where_said = if place.is_empty() { repo.clone() } else { format!("the environment {place} in {repo}") };
        let explain = |error: Fail| match error.status {
            403 => fail(format!("This sign-in is not allowed to manage secrets and variables for {where_said}. Use the normal AEMU sign-in, or give your token the Secrets, Variables and Environments permissions.")),
            404 => fail(format!("GitHub did not find that in {where_said}. It may have been removed, or this sign-in cannot see it.")),
            _ => error,
        };
        let named = || -> Res<String> {
            let given = text(body, "name").trim().to_uppercase();
            let shaped = !given.is_empty() && given.len() <= 255 && given.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !given.starts_with(|c: char| c.is_ascii_digit());
            if !shaped {
                return Err(fail("A name can only use letters, numbers and underscores, and cannot start with a number"));
            }
            if given.starts_with("GITHUB_") {
                return Err(fail("Names that start with GITHUB_ are reserved by GitHub"));
            }
            Ok(given)
        };
        match name {
            "vaultList" => {
                let (secrets_path, variables_path, places_path) = (format!("{base}/secrets?per_page=100"), format!("{base}/variables?per_page=100"), format!("/repos/{repo}/environments?per_page=100"));
                let (secrets, variables, places) = tokio::join!(self.gh(Method::GET, &secrets_path, None), self.gh(Method::GET, &variables_path, None), self.gh(Method::GET, &places_path, None));
                let secrets = secrets.map_err(explain)?;
                let variables = variables.map_err(explain)?;
                let slim = |found: &Value, key: &str, valued: bool| -> Vec<Value> {
                    items(found, key)
                        .iter()
                        .map(|each| {
                            let mut made = json!({ "name": each["name"], "updated": each["updated_at"] });
                            if valued {
                                made["value"] = each["value"].clone();
                            }
                            made
                        })
                        .collect()
                };
                let environments: Vec<Value> = places.as_ref().map(|found| items(found, "environments").iter().map(|each| each["name"].clone()).collect()).unwrap_or_default();
                Ok(json!({ "repo": repo, "env": place, "secrets": slim(&secrets, "secrets", false), "variables": slim(&variables, "variables", true), "environments": environments, "environmentsOk": places.is_ok() }))
            }
            "vaultSecretSave" => {
                let wanted = named()?;
                let Some(value) = body["value"].as_str().filter(|value| !value.is_empty()) else { return Err(fail("Enter the secret's value")) };
                if value.len() > 48 * 1024 {
                    return Err(fail("A secret can be at most 48 KB"));
                }
                let key = self.gh(Method::GET, &format!("{base}/secrets/public-key"), None).await.map_err(explain)?;
                let raw = base64::engine::general_purpose::STANDARD.decode(text(&key, "key")).map_err(|_| fail("GitHub's key for secrets could not be read"))?;
                let bytes: [u8; 32] = raw.try_into().map_err(|_| fail("GitHub's key for secrets could not be read"))?;
                let sealed = crypto_box::PublicKey::from(bytes).seal(&mut crypto_box::aead::OsRng, value.as_bytes()).map_err(|_| fail("The secret could not be encrypted"))?;
                let sent = json!({ "encrypted_value": base64::engine::general_purpose::STANDARD.encode(sealed), "key_id": key["key_id"] });
                self.gh(Method::PUT, &format!("{base}/secrets/{wanted}"), Some(sent)).await.map_err(explain)?;
                Ok(json!({ "name": wanted }))
            }
            "vaultSecretDelete" => {
                let wanted = named()?;
                self.gh(Method::DELETE, &format!("{base}/secrets/{wanted}"), None).await.map_err(explain)?;
                Ok(json!({}))
            }
            "vaultVarSave" => {
                let wanted = named()?;
                let Some(value) = body["value"].as_str() else { return Err(fail("Enter the variable's value")) };
                if value.len() > 48 * 1024 {
                    return Err(fail("A variable can be at most 48 KB"));
                }
                let sent = json!({ "name": wanted, "value": value });
                match self.gh(Method::POST, &format!("{base}/variables"), Some(sent.clone())).await {
                    Ok(_) => {}
                    Err(error) if error.status == 409 || error.status == 422 => {
                        self.gh(Method::PATCH, &format!("{base}/variables/{wanted}"), Some(sent)).await.map_err(explain)?;
                    }
                    Err(error) => return Err(explain(error)),
                }
                Ok(json!({ "name": wanted }))
            }
            "vaultVarDelete" => {
                let wanted = named()?;
                self.gh(Method::DELETE, &format!("{base}/variables/{wanted}"), None).await.map_err(explain)?;
                Ok(json!({}))
            }
            "vaultEnvCreate" => {
                if place.is_empty() {
                    return Err(fail("Give the environment a name"));
                }
                self.gh(Method::PUT, &format!("/repos/{repo}/environments/{}", urlencoding::encode(&place)), None).await.map_err(explain)?;
                Ok(json!({ "env": place }))
            }
            _ => Err(Fail { status: 404, message: "Not found".into() }),
        }
    }

    pub(crate) fn clone_path(&self, repo: &str) -> Option<PathBuf> {
        let key = repo.to_lowercase();
        let known = self.session.lock().unwrap().config.clones.get(&key).map(PathBuf::from);
        if let Some(found) = known {
            if found.join(".git").exists() {
                return Some(found);
            }
            let mut session = self.session.lock().unwrap();
            if let Some(path) = session.config.clones.remove(&key) {
                session.config.lost.insert(key, path);
            }
            drop(session);
            self.save_config();
            return None;
        }
        let back = self.lost_path(repo).filter(|path| path.join(".git").exists())?;
        self.remember_clone(repo, &back);
        Some(back)
    }

    fn lost_path(&self, repo: &str) -> Option<PathBuf> {
        self.session.lock().unwrap().config.lost.get(&repo.to_lowercase()).map(PathBuf::from)
    }

    fn free_place(path: &std::path::Path) -> bool {
        let empty = std::fs::read_dir(path).map(|mut entries| entries.next().is_none()).unwrap_or(!path.exists());
        empty && path.parent().is_some_and(|parent| parent.is_dir())
    }

    pub(crate) fn forget_clones(&self, under: &std::path::Path) {
        let mut session = self.session.lock().unwrap();
        session.config.clones.retain(|_, path| !std::path::Path::new(path).starts_with(under));
        session.config.lost.retain(|_, path| !std::path::Path::new(path).starts_with(under));
        drop(session);
        self.save_config();
    }

    pub(crate) fn remember_clone(&self, repo: &str, path: &std::path::Path) {
        let mut session = self.session.lock().unwrap();
        session.config.lost.remove(&repo.to_lowercase());
        session.config.clones.insert(repo.to_lowercase(), path.to_string_lossy().to_string());
        drop(session);
        self.save_config();
    }

    fn rename_clone(&self, from: &str, to: &str) {
        if to.is_empty() || from.eq_ignore_ascii_case(to) || self.clone_path(to).is_some() {
            return;
        }
        let Some(path) = self.clone_path(from) else { return };
        self.session.lock().unwrap().config.clones.remove(&from.to_lowercase());
        self.remember_clone(to, &path);
    }

    pub(crate) fn git_ctx(&self, path: PathBuf) -> Res<crate::git::Ctx> {
        let token = self.token()?;
        let session = self.session.lock().unwrap();
        let user = session.user.as_ref().ok_or_else(signed_out)?;
        let login = user["login"].as_str().unwrap_or("user").to_string();
        let name = user["name"].as_str().filter(|name| !name.is_empty()).unwrap_or(&login).to_string();
        let email = format!("{}+{}@users.noreply.github.com", user["id"].as_u64().unwrap_or(0), login);
        Ok(crate::git::Ctx { path, token, name, email, git: crate::git::find_git() })
    }

    async fn git_local(&self, body: &Value) -> Res {
        use futures_util::StreamExt;
        let refresh = body["refresh"] == true;
        let exact = body["exact"] == true;
        let known: Vec<String> = self.session.lock().unwrap().config.clones.keys().cloned().collect();
        let mut places = Vec::new();
        for repo in known {
            if let Some(path) = self.clone_path(&repo) {
                places.push((repo, self.git_ctx(path)?));
            }
        }
        let mut list: Vec<Value> = futures_util::stream::iter(places.into_iter().map(|(repo, ctx)| async move {
            let path = ctx.path.to_string_lossy().to_string();
            let mut found = tokio::task::spawn_blocking(move || crate::git::brief(&ctx, refresh, exact)).await.unwrap_or_else(|_| json!({ "missing": true }));
            found["repo"] = json!(repo);
            found["path"] = json!(path);
            found
        }))
        .buffer_unordered(4)
        .collect()
        .await;
        list.retain(|each| each["missing"] != true);
        list.sort_by(|a, b| text(a, "repo").cmp(text(b, "repo")));
        Ok(Value::Array(list))
    }

    pub(crate) async fn git(&self, name: &str, body: &Value) -> Res {
        self.fresh().await?;
        match name {
            "gitLocate" => return self.git_locate(body).await,
            "gitFind" => return self.git_find(body).await,
            "gitClone" => return self.git_clone(body).await,
            "gitPublish" => return self.git_publish(body).await,
            "gitLocal" => return self.git_local(body).await,
            _ => {}
        }
        let repo = need_repo(body)?;
        let found = self.clone_path(&repo);
        match name {
            "gitForget" => {
                self.session.lock().unwrap().config.clones.remove(&repo.to_lowercase());
                self.save_config();
                return Ok(json!({}));
            }
            "gitStatus" if found.is_none() => {
                let lost = self.lost_path(&repo).filter(|path| Self::free_place(path)).map(|path| path.to_string_lossy().to_string());
                return Ok(json!({ "local": false, "lost": lost, "hasGit": crate::git::find_git().is_some(), "canGit": crate::git::can_use_git() }));
            }
            _ => {}
        }
        let path = found.ok_or_else(|| fail("This repository is not on this PC yet"))?;
        if name == "gitOpen" {
            return self.git_open(&repo, &path, body);
        }
        let ctx = self.git_ctx(path)?;
        let op = name.to_string();
        let given = body.clone();
        let result = tokio::task::spawn_blocking(move || crate::git::run(&op, &ctx, &given)).await.map_err(|_| fail("That did not finish"))?;
        let said = match name {
            "gitPush" => Some("Push"),
            "gitPull" => Some("Pull"),
            "gitMerge" => Some("Merge"),
            "gitCommit" => Some("Commit"),
            "gitRevert" => Some("Revert"),
            "gitCherryPick" => Some("Cherry-pick"),
            _ => None,
        };
        if let Some(what) = said {
            match &result {
                Ok(found) if found["result"] == "conflicts" => self.fire("repo_error", &repo, "Repository conflict", &format!("{what} in {repo} hit conflicts.")),
                Ok(_) => self.fire("repo_success", &repo, "Repository updated", &format!("{what} in {repo} worked.")),
                Err(error) => self.fire("repo_error", &repo, "Repository error", &format!("{what} in {repo} failed: {}", error.message)),
            }
        }
        result
    }

    async fn git_locate(&self, body: &Value) -> Res {
        let given = text(body, "path");
        let picked = if self.dev && !given.is_empty() {
            PathBuf::from(given)
        } else {
            match crate::dialogs::pick_folder("Choose the repository folder").await {
                Some(folder) => folder,
                None => return Ok(json!({ "picked": false })),
            }
        };
        let look = picked.clone();
        if let Some(dir) = tokio::task::spawn_blocking(move || crate::git::unpublished(&look)).await.map_err(|_| fail("Could not read that folder"))? {
            let name = dir.file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default();
            let path = dir.to_string_lossy().to_string();
            self.session.lock().unwrap().folder = Some(dir);
            return Ok(json!({ "picked": true, "unpublished": true, "name": name, "path": path }));
        }
        let (dir, full) = tokio::task::spawn_blocking(move || crate::git::locate(&picked)).await.map_err(|_| fail("Could not read that folder"))??;
        let full = match self.gh_path_repo(&full).await {
            Ok(found) if !text(&found, "full_name").is_empty() => text(&found, "full_name").to_string(),
            _ => full,
        };
        self.remember_clone(&full, &dir);
        Ok(json!({ "picked": true, "repo": full, "path": dir.to_string_lossy() }))
    }

    async fn git_publish(&self, body: &Value) -> Res {
        let dir = self.session.lock().unwrap().folder.clone().ok_or_else(|| fail("Choose the folder first"))?;
        let mut existed = false;
        let made = match self.create_repo(&json!({ "name": body["name"], "owner": body["owner"], "private": body["private"], "empty": true })).await {
            Ok(made) => made["repo"].clone(),
            Err(error) if error.status == 422 => {
                let name = repo_name(text(body, "name"));
                let me = self.session.lock().unwrap().user.as_ref().and_then(|user| user["login"].as_str().map(String::from)).unwrap_or_default();
                let owner = if text(body, "owner").is_empty() { me } else { text(body, "owner").to_string() };
                let Ok(found) = self.gh(Method::GET, &format!("/repos/{owner}/{name}"), None).await else { return Err(error) };
                let branches = self.gh(Method::GET, &format!("/repos/{owner}/{name}/branches?per_page=1"), None).await?;
                if branches.as_array().map(|list| !list.is_empty()).unwrap_or(true) {
                    return Err(fail(format!("{owner}/{name} is already on GitHub and has files in it. Choose another name.")));
                }
                existed = true;
                slim_repo(&found)
            }
            Err(error) => return Err(error),
        };
        let full = text(&made, "full").to_string();
        let ctx = self.git_ctx(dir.clone())?;
        let url = format!("https://github.com/{full}.git");
        let mut done = tokio::task::spawn_blocking(move || crate::git::start(&ctx, &url)).await.map_err(|_| fail("That did not finish"))??;
        self.remember_clone(&full, &dir);
        self.session.lock().unwrap().folder = None;
        done["repo"] = made;
        done["existed"] = json!(existed);
        done["path"] = json!(dir.to_string_lossy());
        Ok(done)
    }

    async fn git_clone(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        if self.clone_path(&repo).is_some() {
            return Err(fail("This repository is already on this PC"));
        }
        let given = text(body, "into");
        let dest = if body["again"] == true {
            self.lost_path(&repo).ok_or_else(|| fail("AEMU does not remember a folder for this repository"))?
        } else {
            let parent = if self.dev && !given.is_empty() {
                PathBuf::from(given)
            } else {
                match crate::dialogs::pick_folder("Choose where to put the repository folder").await {
                    Some(folder) => folder,
                    None => return Ok(json!({ "picked": false })),
                }
            };
            parent.join(repo.rsplit('/').next().unwrap_or("repository"))
        };
        let taken = std::fs::read_dir(&dest).map(|mut entries| entries.next().is_some()).unwrap_or(false);
        if taken {
            return Err(fail(format!("{} already exists and is not empty", dest.display())));
        }
        let ctx = self.git_ctx(dest.clone())?;
        let url = format!("https://github.com/{repo}.git");
        tokio::task::spawn_blocking(move || crate::git::clone(&ctx, &url)).await.map_err(|_| fail("The clone did not finish"))??;
        self.remember_clone(&repo, &dest);
        Ok(json!({ "picked": true, "path": dest.to_string_lossy() }))
    }

    fn git_open(&self, repo: &str, path: &std::path::Path, body: &Value) -> Res {
        let spawn = |program: &str, args: &[&str]| std::process::Command::new(program).args(args).current_dir(path).spawn().is_ok();
        let folder = path.to_string_lossy().to_string();
        match text(body, "what") {
            "github" => {
                let branch = text(body, "branch");
                let url = if branch_ok(branch) { format!("https://github.com/{repo}/tree/{branch}") } else { format!("https://github.com/{repo}") };
                open::that(url).map_err(|error| fail(error.to_string()))?;
            }
            "folder" => open::that(path).map_err(|error| fail(error.to_string()))?,
            "editor" => {
                let opened = if cfg!(target_os = "windows") { spawn("cmd", &["/C", "code", "."]) } else { spawn("code", &["."]) };
                if !opened {
                    return Err(fail("Could not start Visual Studio Code. Is the \"code\" command installed?"));
                }
            }
            "file" | "reveal" | "npp" | "ignore" | "ignoreExt" => {
                let given = text(body, "file");
                let relative = std::path::Path::new(given);
                if given.is_empty() || !relative.components().all(|part| matches!(part, std::path::Component::Normal(_))) {
                    return Err(fail("That is not a file in this repository"));
                }
                let full = path.join(relative);
                match text(body, "what") {
                    "file" => {
                        let editor = self.db.setting("editor").and_then(|value| value.as_str().map(String::from)).unwrap_or_default();
                        let started = match editor.as_str() {
                            "" | "default" => open::that(&full).is_ok(),
                            "npp" => notepad_plus().map(|program| std::process::Command::new(program).arg(&full).spawn().is_ok()).unwrap_or(false),
                            "code" => {
                                let target = full.to_string_lossy().to_string();
                                if cfg!(target_os = "windows") { spawn("cmd", &["/C", "code", &target]) } else { spawn("code", &[&target]) }
                            }
                            custom => std::process::Command::new(custom).arg(&full).spawn().is_ok(),
                        };
                        if !started && open::that(&full).is_err() {
                            return Err(fail("Could not open the file in your editor"));
                        }
                    }
                    "reveal" => {
                        let target = full.to_string_lossy().to_string();
                        let shown = if cfg!(target_os = "windows") {
                            std::process::Command::new("explorer").arg(format!("/select,{target}")).spawn().is_ok()
                        } else if cfg!(target_os = "macos") {
                            spawn("open", &["-R", &target])
                        } else {
                            open::that(full.parent().unwrap_or(path)).is_ok()
                        };
                        if !shown {
                            return Err(fail("Could not open the folder"));
                        }
                    }
                    "npp" => {
                        let Some(program) = notepad_plus() else { return Err(fail("Notepad++ is not installed")) };
                        std::process::Command::new(program).arg(&full).spawn().map_err(|error| fail(error.to_string()))?;
                    }
                    _ => {
                        let file = path.join(".gitignore");
                        let before = std::fs::read_to_string(&file).unwrap_or_default();
                        let ending = relative.extension().map(|found| found.to_string_lossy().to_string()).unwrap_or_default();
                        if text(body, "what") == "ignoreExt" && ending.is_empty() {
                            return Err(fail("That file has no ending to ignore"));
                        }
                        let line = if text(body, "what") == "ignoreExt" { format!("*.{ending}") } else { format!("/{}", given.replace('\\', "/")) };
                        if !before.lines().any(|each| each.trim() == line) {
                            let gap = if before.is_empty() || before.ends_with('\n') { "" } else { "\n" };
                            std::fs::write(&file, format!("{before}{gap}{line}\n"))?;
                        }
                    }
                }
            }
            "terminal" => {
                let opened = if cfg!(target_os = "windows") {
                    spawn("wt", &["-d", &folder]) || spawn("cmd", &["/C", "start", "cmd"])
                } else if cfg!(target_os = "macos") {
                    spawn("open", &["-a", "Terminal", &folder])
                } else {
                    spawn("x-terminal-emulator", &[]) || spawn("gnome-terminal", &[]) || spawn("konsole", &[])
                };
                if !opened {
                    return Err(fail("Could not open a terminal"));
                }
            }
            _ => return Err(fail("Not found")),
        }
        Ok(json!({}))
    }


    pub(crate) async fn repo(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        if let Some(base) = wiki_of(&repo) {
            let info = self.gh_path_repo(&repo).await?;
            return Ok(json!({
                "defaultBranch": "master",
                "private": info["private"],
                "canPush": info["permissions"]["push"].as_bool().unwrap_or(false),
                "url": format!("https://github.com/{base}/wiki"),
                "workflows": [],
                "branches": ["master"],
                "sessionInstalled": false,
                "sessionOutdated": false
            }));
        }
        let info_path = format!("/repos/{repo}");
        let workflows_path = format!("/repos/{repo}/actions/workflows?per_page=100");
        let branches_path = format!("/repos/{repo}/branches?per_page=100");
        let (info, workflows, branches) = tokio::join!(
            self.gh(Method::GET, &info_path, None),
            self.gh(Method::GET, &workflows_path, None),
            self.gh(Method::GET, &branches_path, None)
        );
        let (info, workflows, branches) = (info?, workflows?, branches?);
        let list: Vec<Value> = items(&workflows, "workflows")
            .iter()
            .filter(|workflow| workflow["state"] == "active")
            .filter_map(|workflow| {
                let file = workflow["path"].as_str()?.strip_prefix(".github/workflows/")?;
                Some(json!({ "id": workflow["id"], "name": workflow["name"], "file": file }))
            })
            .collect();
        let mut installed = list.iter().any(|workflow| workflow["file"] == SESSION_WORKFLOW);
        let mut outdated = false;
        if installed {
            if let Ok(found) = self.gh(Method::GET, &format!("/repos/{repo}/contents/.github/workflows/{SESSION_WORKFLOW}"), None).await {
                let packed: String = found["content"].as_str().unwrap_or("").chars().filter(|c| !c.is_whitespace()).collect();
                let bytes = base64::engine::general_purpose::STANDARD.decode(packed).unwrap_or_default();
                if String::from_utf8_lossy(&bytes).replace("\r\n", "\n") != session_yaml() {
                    installed = false;
                    outdated = true;
                }
            }
        }
        Ok(json!({
            "defaultBranch": info["default_branch"],
            "private": info["private"],
            "canPush": info["permissions"]["push"].as_bool().unwrap_or(false),
            "url": info["html_url"],
            "workflows": list,
            "branches": branches.as_array().map(|list| list.iter().map(|branch| branch["name"].clone()).collect::<Vec<_>>()).unwrap_or_default(),
            "sessionInstalled": installed,
            "sessionOutdated": outdated
        }))
    }

    async fn workflow_text(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        let file = text(body, "file");
        if !workflow_file(file) {
            return Err(fail("Pick a workflow first"));
        }
        let branch = text(body, "ref");
        let query = if branch_ok(branch) { format!("?ref={}", urlencoding::encode(branch)) } else { String::new() };
        let found = self.gh(Method::GET, &format!("/repos/{repo}/contents/.github/workflows/{file}{query}"), None).await?;
        let packed: String = found["content"].as_str().unwrap_or("").chars().filter(|c| !c.is_whitespace()).collect();
        let bytes = base64::engine::general_purpose::STANDARD.decode(packed).unwrap_or_default();
        Ok(json!({ "content": String::from_utf8_lossy(&bytes) }))
    }

    async fn workflow(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        let file = text(body, "file");
        if !workflow_file(file) {
            return Err(fail("Pick a workflow first"));
        }
        let branch = text(body, "ref");
        let query = if branch.is_empty() { String::new() } else { format!("?ref={}", urlencoding::encode(branch)) };
        let found = self.gh(Method::GET, &format!("/repos/{repo}/contents/.github/workflows/{file}{query}"), None).await?;
        let packed: String = found["content"].as_str().unwrap_or("").chars().filter(|c| !c.is_whitespace()).collect();
        let bytes = base64::engine::general_purpose::STANDARD.decode(packed).unwrap_or_default();
        let (startable, inputs) = dispatch_inputs(&String::from_utf8_lossy(&bytes));
        Ok(json!({ "startable": startable, "inputs": inputs }))
    }

    async fn live_add_file(&self, repo: &str, file: &str, branch: &str) -> Res<(String, String)> {
        let found = self.gh(Method::GET, &format!("/repos/{repo}/contents/.github/workflows/{file}?ref={}", urlencoding::encode(branch)), None).await?;
        let packed: String = found["content"].as_str().unwrap_or("").chars().filter(|c| !c.is_whitespace()).collect();
        let bytes = base64::engine::general_purpose::STANDARD.decode(packed).unwrap_or_default();
        let source = String::from_utf8(bytes).map_err(|_| fail("AEMU could not read this action's file."))?;
        Ok((source, found["sha"].as_str().unwrap_or("").to_string()))
    }

    async fn live_add_plan(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        let (file, branch) = (text(body, "file"), text(body, "ref"));
        if !workflow_file(file) || branch.is_empty() {
            return Err(fail("Pick an action and a branch first"));
        }
        let (source, sha) = self.live_add_file(&repo, file, branch).await?;
        let wanted = body.get("jobs").and_then(Value::as_array).map(|list| list.iter().filter_map(|id| id.as_str().map(String::from)).collect());
        let mut plan = live_plan(&source, wanted, &body["kinds"]).map_err(fail)?;
        plan["sha"] = json!(sha);
        plan["file"] = json!(file);
        plan["branch"] = json!(branch);
        Ok(plan)
    }

    async fn live_add_push(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        let (file, branch, sha, content) = (text(body, "file"), text(body, "ref"), text(body, "sha"), body["content"].as_str().unwrap_or(""));
        if !workflow_file(file) || branch.is_empty() || sha.is_empty() || content.is_empty() {
            return Err(fail("There is nothing to push"));
        }
        let (source, now) = self.live_add_file(&repo, file, branch).await?;
        if now != sha {
            return Err(fail("This action was changed on GitHub after you opened it here. Close this window and open it again to see the new version."));
        }
        let wanted = body.get("jobs").and_then(Value::as_array).map(|list| list.iter().filter_map(|id| id.as_str().map(String::from)).collect());
        let plan = live_plan(&source, wanted, &body["kinds"]).map_err(fail)?;
        if plan["after"].as_str() != Some(content) {
            return Err(fail("The change no longer matches what you reviewed, so nothing was pushed. Close this window and open it again."));
        }
        let mut target = branch.to_string();
        if body["fresh"] == true {
            let head = self.gh(Method::GET, &format!("/repos/{repo}/git/ref/heads/{}", urlencoding::encode(branch)), None).await?;
            let stem: String = file.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(file).chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
            target = format!("aemu-options-{stem}");
            match self.gh(Method::POST, &format!("/repos/{repo}/git/refs"), Some(json!({ "ref": format!("refs/heads/{target}"), "sha": head["object"]["sha"] }))).await {
                Ok(_) => {}
                Err(error) if error.status == 422 => return Err(fail(format!("A branch named {target} already exists in this repository. Merge or delete it on GitHub, then try again."))),
                Err(error) => return Err(error),
            }
        }
        let payload = json!({
            "message": format!("Add AEMU options to {file} [skip ci]"),
            "content": base64::engine::general_purpose::STANDARD.encode(content),
            "sha": sha,
            "branch": target
        });
        match self.gh(Method::PUT, &format!("/repos/{repo}/contents/.github/workflows/{file}"), Some(payload)).await {
            Ok(done) => Ok(json!({ "pushed": true, "branch": target, "fresh": body["fresh"] == true, "url": done["commit"]["html_url"] })),
            Err(error) if body["fresh"] != true && matches!(error.status, 403 | 409 | 422) => Ok(json!({ "pushed": false, "refused": error.message })),
            Err(error) => Err(error),
        }
    }

    async fn repo_files(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        let branch = text(body, "ref");
        let query = if branch_ok(branch) { format!("?ref={}", urlencoding::encode(branch)) } else { String::new() };
        let found = match self.gh(Method::GET, &format!("/repos/{repo}/contents{query}"), None).await {
            Ok(found) => found,
            Err(error) if error.status == 404 => json!([]),
            Err(error) => return Err(error),
        };
        let list: Vec<Value> = found.as_array().cloned().unwrap_or_default().iter().map(|each| json!({ "name": each["name"], "folder": each["type"] == "dir" })).collect();
        Ok(Value::Array(list))
    }

    pub(crate) async fn install(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        no_wiki(&repo)?;
        let named = text(body, "name");
        let file = if named.is_empty() { SESSION_WORKFLOW } else { named };
        if !workflow_file(file) {
            return Err(fail("A workflow file must end in .yml or .yaml"));
        }
        let content = match body.get("content").and_then(Value::as_str) {
            Some(given) if !given.is_empty() => given.to_string(),
            _ => session_yaml(),
        };
        let wanted = text(body, "branch");
        let branch = if wanted.is_empty() {
            let info = self.gh(Method::GET, &format!("/repos/{repo}"), None).await?;
            info["default_branch"].as_str().unwrap_or("main").to_string()
        } else if branch_ok(wanted) {
            wanted.to_string()
        } else {
            return Err(fail("That branch name cannot be used"));
        };
        let target = format!("/repos/{repo}/contents/.github/workflows/{file}");
        let existing = match self.gh(Method::GET, &format!("{target}?ref={}", urlencoding::encode(&branch)), None).await {
            Ok(found) => found["sha"].as_str().map(String::from),
            Err(error) if error.status == 404 => None,
            Err(error) => return Err(error),
        };
        let mut payload = json!({
            "message": format!("{} {file}", if existing.is_some() { "Update" } else { "Add" }),
            "content": base64::engine::general_purpose::STANDARD.encode(content.replace("\r\n", "\n")),
            "branch": branch
        });
        if let Some(sha) = &existing {
            payload["sha"] = json!(sha);
        }
        self.gh(Method::PUT, &target, Some(payload)).await?;
        Ok(json!({ "file": file, "branch": branch, "updated": existing.is_some() }))
    }

    pub(crate) async fn start(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        no_wiki(&repo)?;
        let workflow = text(body, "workflow");
        if !workflow_file(workflow) {
            return Err(fail("Pick a workflow first"));
        }
        let branch = text(body, "ref");
        if branch.is_empty() {
            return Err(fail("Pick a branch first"));
        }
        let mut inputs = serde_json::Map::new();
        if let Some(given) = body.get("inputs").and_then(Value::as_object) {
            for (name, value) in given {
                let as_text = match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                inputs.insert(name.clone(), Value::String(as_text));
            }
        }
        if body["pack"] == true {
            live_pack(&mut inputs);
        }
        self.gh(
            Method::POST,
            &format!("/repos/{repo}/actions/workflows/{workflow}/dispatches"),
            Some(json!({ "ref": branch, "inputs": inputs })),
        )
        .await?;
        self.db.count(&repo, "started");
        if body["tracked"] != true {
            if let Some(me) = self.arc() {
                let (repo, workflow, since) = (repo.clone(), workflow.to_string(), chrono::Utc::now());
                tokio::spawn(async move {
                    let _ = me.watch_run(&repo, &workflow, since, 360).await;
                });
            }
        }
        Ok(json!({}))
    }

    async fn cancel(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        let id = need_id(body)?;
        self.gh(Method::POST, &format!("/repos/{repo}/actions/runs/{id}/cancel"), None).await?;
        Ok(json!({}))
    }

    async fn rerun(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        let id = need_id(body)?;
        let part = if body["failed"] == true { "rerun-failed-jobs" } else { "rerun" };
        self.gh(Method::POST, &format!("/repos/{repo}/actions/runs/{id}/{part}"), None).await?;
        Ok(json!({}))
    }

    fn repo_list(body: &Value) -> Result<Vec<String>, Fail> {
        let mut repos: Vec<String> = Vec::new();
        for one in items(body, "repos") {
            let repo = need_repo(&json!({ "repo": one }))?.to_string();
            if repos.len() < 300 && !repos.contains(&repo) {
                repos.push(repo);
            }
        }
        Ok(repos)
    }

    async fn runs_page(&self, path: &str, most: usize, status: &str) -> Res<Vec<Value>> {
        let states = run_states(status);
        if states.is_empty() {
            return Ok(items(&self.gh(Method::GET, path, None).await?, "workflow_runs"));
        }
        let mut runs: Vec<Value> = Vec::new();
        for found in futures_util::future::join_all(states.iter().map(|state| async move { self.gh(Method::GET, &format!("{path}&status={state}"), None).await })).await {
            for run in items(&found?, "workflow_runs") {
                if !runs.iter().any(|had| had["id"] == run["id"]) {
                    runs.push(run);
                }
            }
        }
        runs.sort_by(|a, b| text(b, "created_at").cmp(text(a, "created_at")));
        runs.truncate(most);
        Ok(runs)
    }

    async fn runs_all(&self, body: &Value) -> Res {
        use futures_util::StreamExt;
        let repos = Self::repo_list(body)?;
        let status = text(body, "status");
        let found: Vec<(String, Result<Value, Fail>)> = futures_util::stream::iter(repos.into_iter().map(|repo| async move {
            let runs = match self.runs_page(&format!("/repos/{repo}/actions/runs?per_page=10"), 10, status).await {
                Ok(runs) => runs,
                Err(error) => return (repo, Err(error)),
            };
            if runs.is_empty() {
                return (repo, Ok(json!([])));
            }
            let builds: Vec<Value> = self
                .gh(Method::GET, &format!("/repos/{repo}/actions/artifacts?per_page=100"), None)
                .await
                .map(|found| items(&found, "artifacts"))
                .unwrap_or_default()
                .into_iter()
                .filter(|build| !build["name"].as_str().unwrap_or("").starts_with("aemu-answer-"))
                .collect();
            let slim: Vec<Value> = runs
                .iter()
                .map(|run| {
                    let mut slim = slim_run(run);
                    slim["repo"] = json!(repo);
                    slim["artifacts"] = Value::Array(
                        builds
                            .iter()
                            .filter(|build| build["workflow_run"]["id"] == run["id"])
                            .map(|build| {
                                let mut kept = slim_artifact(build);
                                kept["repo"] = json!(repo);
                                kept
                            })
                            .collect(),
                    );
                    slim
                })
                .collect();
            (repo, Ok(Value::Array(slim)))
        }))
        .buffer_unordered(6)
        .collect()
        .await;
        let mut runs = serde_json::Map::new();
        let mut failed = serde_json::Map::new();
        for (repo, result) in found {
            match result {
                Ok(list) => {
                    runs.insert(repo, list);
                }
                Err(error) => {
                    failed.insert(repo, json!(error.message));
                }
            }
        }
        Ok(json!({ "runs": runs, "failed": failed }))
    }

    async fn workflows_all(&self, body: &Value) -> Res {
        use futures_util::StreamExt;
        let repos = Self::repo_list(body)?;
        let found: Vec<(String, Vec<Value>)> = futures_util::stream::iter(repos.into_iter().map(|repo| async move {
            let list: Vec<Value> = self
                .gh(Method::GET, &format!("/repos/{repo}/actions/workflows?per_page=100"), None)
                .await
                .map(|data| items(&data, "workflows"))
                .unwrap_or_default()
                .iter()
                .filter(|workflow| workflow["state"] == "active")
                .filter_map(|workflow| {
                    let file = workflow["path"].as_str()?.strip_prefix(".github/workflows/")?.to_string();
                    workflow_file(&file).then(|| json!({ "id": workflow["id"], "name": workflow["name"], "file": file }))
                })
                .collect();
            (repo, list)
        }))
        .buffer_unordered(6)
        .collect()
        .await;
        Ok(Value::Object(found.into_iter().map(|(repo, list)| (repo, Value::Array(list))).collect()))
    }

    async fn runs(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        if wiki_of(&repo).is_some() {
            return Ok(json!([]));
        }
        let path = match body.get("workflow").and_then(Value::as_u64).filter(|id| *id > 0) {
            Some(id) => format!("/repos/{repo}/actions/workflows/{id}/runs?per_page=25"),
            None => format!("/repos/{repo}/actions/runs?per_page=25"),
        };
        let builds_path = format!("/repos/{repo}/actions/artifacts?per_page=100");
        let (found, builds) = tokio::join!(self.runs_page(&path, 25, text(body, "status")), self.gh(Method::GET, &builds_path, None));
        let found = found?;
        let builds: Vec<Value> = builds
            .map(|found| items(&found, "artifacts"))
            .unwrap_or_default()
            .into_iter()
            .filter(|build| !build["name"].as_str().unwrap_or("").starts_with("aemu-answer-"))
            .collect();
        let runs: Vec<Value> = found
            .iter()
            .map(|run| {
                let mut slim = slim_run(run);
                slim["artifacts"] = Value::Array(builds.iter().filter(|build| build["workflow_run"]["id"] == run["id"]).map(slim_artifact).collect());
                slim
            })
            .collect();
        Ok(Value::Array(runs))
    }

    async fn job_log(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        let job = body["job"].as_u64().ok_or_else(|| fail("Pick a job first"))?;
        match self.gh(Method::GET, &format!("/repos/{repo}/actions/jobs/{job}/logs"), None).await {
            Ok(Value::String(found)) => {
                const KEEP: usize = 700 * 1024;
                let total = found.len();
                let mut from = total.saturating_sub(KEEP);
                while from < total && !found.is_char_boundary(from) {
                    from += 1;
                }
                if from > 0 {
                    from = found[from..].find('\n').map(|at| from + at + 1).unwrap_or(from);
                }
                Ok(json!({ "ready": true, "text": &found[from..], "cut": from > 0, "size": total }))
            }
            Ok(_) => Ok(json!({ "ready": false })),
            Err(error) if error.status == 404 => Ok(json!({ "ready": false })),
            Err(error) if error.status == 410 => Err(fail("GitHub has deleted this job's log. Logs are kept for a limited time.")),
            Err(error) => Err(error),
        }
    }

    async fn run(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        let id = need_id(body)?;
        let jobs_path = format!("/repos/{repo}/actions/runs/{id}/jobs?per_page=50");
        let artifacts_path = format!("/repos/{repo}/actions/runs/{id}/artifacts?per_page=100");
        let (jobs, artifacts) = tokio::join!(self.gh(Method::GET, &jobs_path, None), self.gh(Method::GET, &artifacts_path, None));
        let (jobs, artifacts) = (jobs?, artifacts?);
        let jobs: Vec<Value> = items(&jobs, "jobs")
            .iter()
            .map(|job| {
                let labels: Vec<String> = items(job, "labels").iter().filter_map(|label| label.as_str().map(String::from)).collect();
                let steps: Vec<Value> = items(job, "steps")
                    .iter()
                    .map(|step| json!({ "name": step["name"], "number": step["number"], "status": step["status"], "conclusion": step["conclusion"], "started": step["started_at"], "ended": step["completed_at"] }))
                    .collect();
                json!({
                    "id": job["id"],
                    "name": job["name"],
                    "status": job["status"],
                    "conclusion": job["conclusion"],
                    "runner": labels.join(", "),
                    "started": job["started_at"],
                    "ended": job["completed_at"],
                    "url": job["html_url"],
                    "steps": steps
                })
            })
            .collect();
        Ok(json!({ "jobs": jobs, "artifacts": items(&artifacts, "artifacts").iter().filter(|build| !build["name"].as_str().unwrap_or("").starts_with("aemu-answer-")).map(slim_artifact).collect::<Vec<_>>() }))
    }

    pub(crate) async fn download(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        let id = need_id(body)?;
        self.fresh().await?;
        let token = self.token()?;
        let mut response = self
            .http
            .get(format!("{API}/repos/{repo}/actions/artifacts/{id}/zip"))
            .header("Accept", "application/vnd.github+json")
            .bearer_auth(token)
            .send()
            .await?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            return Err(Fail {
                status: if status == 401 { 401 } else { 400 },
                message: if status == 410 { "This build has expired on GitHub".into() } else { format!("Download failed ({status})") },
            });
        }
        let mut safe: String = text(body, "name").chars().map(|c| if word(&c.to_string()) { c } else { '_' }).take(80).collect();
        if safe.is_empty() {
            safe = "artifact".into();
        }
        let dir = self.downloads().join(repo.replace('/', "__"));
        tokio::fs::create_dir_all(&dir).await?;
        let file = dir.join(format!("{safe}-{id}.zip"));
        let mut out = tokio::fs::File::create(&file).await?;
        let mut size: u64 = 0;
        while let Some(chunk) = response.chunk().await? {
            size += chunk.len() as u64;
            out.write_all(&chunk).await?;
        }
        out.flush().await?;
        Ok(json!({ "file": file.to_string_lossy(), "size": size }))
    }

    async fn answer(&self, body: &Value) -> Res {
        let repo = need_repo(body)?;
        let session = text(body, "session");
        if session.len() < 8 || session.len() > 40 || !session.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(fail("That is not a live view session"));
        }
        let found = self.gh(Method::GET, &format!("/repos/{repo}/actions/artifacts?name=aemu-answer-{session}&per_page=5"), None).await?;
        let list = items(&found, "artifacts");
        let Some(id) = list.iter().find_map(|artifact| artifact["id"].as_u64()) else {
            return Ok(json!({ "ready": false }));
        };
        let run = list.iter().find_map(|artifact| artifact["workflow_run"]["id"].as_u64());
        let token = self.token()?;
        let response = self
            .http
            .get(format!("{API}/repos/{repo}/actions/artifacts/{id}/zip"))
            .header("Accept", "application/vnd.github+json")
            .bearer_auth(token)
            .send()
            .await?;
        if !response.status().is_success() {
            return Ok(json!({ "ready": false }));
        }
        let bytes = response.bytes().await?;
        if bytes.len() > 1_000_000 {
            return Err(fail("The live view answer is too large"));
        }
        let text = tokio::task::spawn_blocking(move || -> Option<String> {
            use std::io::Read;
            let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).ok()?;
            let file = archive.by_name("answer.json").ok()?;
            let mut text = String::new();
            file.take(200_000).read_to_string(&mut text).ok()?;
            Some(text)
        })
        .await
        .ok()
        .flatten();
        match text.and_then(|text| serde_json::from_str::<Value>(&text).ok()) {
            Some(answer) if answer["sdp"].is_string() => Ok(json!({ "ready": true, "answer": answer, "run": run })),
            _ => Ok(json!({ "ready": true, "failed": true })),
        }
    }

    fn reveal(&self, body: &Value) -> Res {
        let root = self.downloads();
        std::fs::create_dir_all(&root)?;
        let given = text(body, "file");
        let target = if given.is_empty() { root.clone() } else { PathBuf::from(given) };
        if !target.starts_with(&root) || target.components().any(|part| matches!(part, std::path::Component::ParentDir)) {
            return Err(fail("Not a downloaded file"));
        }
        let is_file = target.is_file();
        let mut command;
        if cfg!(target_os = "windows") {
            command = std::process::Command::new("explorer.exe");
            if is_file {
                command.arg(format!("/select,{}", target.display()));
            } else {
                command.arg(&root);
            }
        } else if cfg!(target_os = "macos") {
            command = std::process::Command::new("open");
            if is_file {
                command.arg("-R");
            }
            command.arg(if is_file { &target } else { &root });
        } else {
            command = std::process::Command::new("xdg-open");
            command.arg(if is_file { target.parent().unwrap_or(&root) } else { &root });
        }
        let _ = command.spawn();
        Ok(json!({}))
    }

    fn open(&self, body: &Value) -> Res {
        let url = text(body, "url");
        let local = !self.base().is_empty() && url.starts_with(self.base());
        if !local && !url.starts_with("https://github.com/") && url != "https://git-scm.com/downloads" {
            return Err(fail("AEMU only opens GitHub links"));
        }
        open::that(url).map_err(|error| fail(error.to_string()))?;
        Ok(json!({}))
    }

    pub fn setup_page(&self, state: &str) -> Page {
        if !self.live(Kind::Setup, Some(state)) {
            return expired_page();
        }
        let org = self.session.lock().unwrap().pending.as_ref().map(|pending| pending.org.clone()).unwrap_or_default();
        let port = self.port();
        let mut ports = vec![port];
        ports.extend(PORTS.iter().copied().filter(|other| *other != port));
        let manifest = json!({
            "name": format!("AEMU-Action-Execution-{:06}", rand::thread_rng().next_u32() % 1_000_000),
            "url": "https://github.com",
            "description": "Lets the AEMU desktop app start and watch GitHub Actions runs.",
            "redirect_url": format!("{}setup/created", self.base()),
            "callback_urls": ports.iter().map(|each| format!("http://127.0.0.1:{each}/auth/callback")).collect::<Vec<_>>(),
            "public": true,
            "request_oauth_on_install": true,
            "default_permissions": { "contents": "write", "actions": "write", "workflows": "write", "metadata": "read" }
        });
        let action = if org.is_empty() {
            "https://github.com/settings/apps/new".to_string()
        } else {
            format!("https://github.com/organizations/{}/settings/apps/new", urlencoding::encode(&org))
        };
        let form = format!(
            "<p>Taking you to GitHub to create your private AEMU app.</p><form id=\"go\" method=\"post\" action=\"{}?state={}\"><input type=\"hidden\" name=\"manifest\" value=\"{}\"><button>Continue to GitHub</button></form><script>document.getElementById('go').submit()</script>",
            esc(&action),
            esc(state),
            esc(&manifest.to_string())
        );
        Page::Html(200, page("Opening GitHub", &form))
    }

    pub async fn created_page(&self, state: &str, code: &str) -> Page {
        if !self.live(Kind::Setup, Some(state)) || !code_ok(code) {
            return expired_page();
        }
        let answer = self
            .http
            .post(format!("{API}/app-manifests/{code}/conversions"))
            .header("Accept", "application/vnd.github+json")
            .send()
            .await;
        let created: Value = match answer {
            Ok(response) => response.json().await.unwrap_or(Value::Null),
            Err(_) => Value::Null,
        };
        let (Some(client), Some(secret), Some(slug)) =
            (created["client_id"].as_str(), created["client_secret"].as_str(), created["slug"].as_str())
        else {
            let reason = created["message"].as_str().unwrap_or("Go back to AEMU and try again.");
            return Page::Html(502, page("GitHub did not finish creating the app", &format!("<p>{}</p>", esc(reason))));
        };
        {
            let mut session = self.session.lock().unwrap();
            session.config.app = Some(AppInfo {
                id: created["id"].as_u64().unwrap_or(0),
                slug: slug.to_string(),
                name: created["name"].as_str().unwrap_or(slug).to_string(),
                owner: created["owner"]["login"].as_str().map(String::from),
            });
            session.config.client_id = Some(client.to_string());
            session.secret = Some(secret.to_string());
            session.pending = Some(Pending { kind: Kind::Auth, state: None, org: String::new(), expires: now() + WAIT_MS });
        }
        self.save_config();
        self.store.save("secret", Some(secret));
        Page::Redirect(format!("https://github.com/apps/{}/installations/new", urlencoding::encode(slug)))
    }

    pub async fn web_page(&self, state: Option<&str>, code: &str) -> Page {
        if !self.live(Kind::Web, state) || !code_ok(code) {
            return expired_page();
        }
        let body = json!({
            "client_id": OAUTH_CLIENT,
            "client_secret": oauth_secret(),
            "code": code,
            "redirect_uri": format!("{}callback", self.base())
        });
        match self.grant(body).await {
            Ok(()) => {
                self.session.lock().unwrap().pending = None;
                Page::Html(200, page("You are signed in", "<p>Close this tab and go back to AEMU.</p>"))
            }
            Err(error) => Page::Html(400, page("Sign-in did not complete", &format!("<p>{}</p>", esc(&error.message)))),
        }
    }

    pub async fn callback_page(&self, state: Option<&str>, code: &str) -> Page {
        if !self.live(Kind::Auth, state) || !code_ok(code) {
            return expired_page();
        }
        let body = {
            let session = self.session.lock().unwrap();
            json!({ "client_id": session.config.client_id, "client_secret": session.secret, "code": code })
        };
        match self.grant(body).await {
            Ok(()) => {
                self.session.lock().unwrap().pending = None;
                Page::Html(200, page("You are signed in", "<p>Close this tab and go back to AEMU.</p>"))
            }
            Err(error) => Page::Html(400, page("Sign-in did not complete", &format!("<p>{}</p>", esc(&error.message)))),
        }
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    fn plan(source: &str) -> Value {
        live_plan(source, None, &Value::Null).expect("plan")
    }

    fn check(source: &str, jobs: usize) {
        let made = plan(source);
        let after = made["after"].as_str().unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&after.replace("\r\n", "\n")).unwrap();
        assert!(dispatch_inputs(after).1.iter().any(|input| input["name"] == "aemu"));
        let mut seen = 0;
        for (_, job) in doc["jobs"].as_mapping().unwrap() {
            let Some(steps) = job["steps"].as_sequence() else { continue };
            if steps.first().unwrap()["name"] == LIVE_STEPS[0] {
                assert_eq!(steps[1]["name"], LIVE_STEPS[1]);
                assert_eq!(steps[steps.len() - 2]["name"], LIVE_STEPS[2]);
                assert_eq!(steps[steps.len() - 1]["name"], LIVE_STEPS[3]);
                assert!(steps[0]["env"]["AEMU_STREAM_PY"].as_str().unwrap().contains("asyncio.run(main())"));
                assert!(steps[0]["run"].as_str().unwrap().contains("aemu_run.py"));
                seen += 1;
            }
        }
        assert_eq!(seen, jobs);
        assert_eq!(live_plan(after, None, &Value::Null).unwrap()["already"], true);
    }

    #[test]
    fn scalar_trigger() {
        check("name: A\non: workflow_dispatch\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n    - uses: actions/checkout@v4\n    - run: |\n        echo hi\n        # last line of the script\n", 1);
    }

    #[test]
    fn list_trigger() {
        check("name: A\n'on': [push, workflow_dispatch]\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi", 1);
        check("name: A\non:\n  - push\n  - workflow_dispatch\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n", 1);
    }

    #[test]
    fn map_trigger() {
        check("on:\n  push:\n    branches: [main]\n  workflow_dispatch:\n\njobs:\n  a:\n    runs-on: macos-15\n    steps:\n      - run: echo a\n\n      - run: echo b\n\n  b:\n    needs: a\n    uses: ./.github/workflows/other.yml\n  c:\n    runs-on: windows-latest\n    steps:\n      - name: C\n        run: echo c\n# end\n", 2);
        check("on:\n  workflow_dispatch: {}\n  push:\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: echo a\n", 1);
        check("on:\r\n  workflow_dispatch:\r\n    inputs:\r\n      kind:\r\n        description: |\r\n          Kind\r\n          # of build\r\n        type: choice\r\n        options: [a, b]\r\n\r\n      machine:\r\n        type: string\r\n\r\nenv:\r\n  X: 1\r\njobs:\r\n  a:\r\n    runs-on: x\r\n    steps:\r\n      - run: echo a\r\n", 1);
        check("on:\n  workflow_dispatch:\n    inputs: {}\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: echo a\n", 1);
    }

    #[test]
    fn refusals() {
        assert_eq!(live_plan("on:\n  workflow_dispatch:\n    inputs:\n      offer:\n        type: string\n      session:\n        type: string\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: echo a\n", None, &Value::Null).unwrap()["already"], true);
        assert!(live_plan("on: push\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: echo a\n", None, &Value::Null).is_err());
        assert!(live_plan("on: workflow_dispatch\njobs:\n  a:\n    uses: ./x.yml\n", None, &Value::Null).is_err());
        assert!(live_plan("on: workflow_dispatch\njobs:\n  a:\n    runs-on: x\n    steps: [{run: echo}]\n", None, &Value::Null).is_err());
    }

    #[test]
    fn only_adds() {
        let source = "on:\n  workflow_dispatch:\n    inputs:\n      a:\n        type: string\njobs:\n  one:\n    runs-on: x\n    steps:\n      - run: echo a\n  two:\n    runs-on: x\n    steps:\n      - run: echo b\n";
        let made = live_plan(source, Some(vec!["two".into()]), &json!({ "two": "android" })).unwrap();
        let rows = made["rows"].as_array().unwrap();
        assert!(rows.iter().all(|row| row["t"] != "-"));
        let kept: Vec<&str> = rows.iter().filter(|row| row["t"] == " ").map(|row| row["s"].as_str().unwrap()).collect();
        assert_eq!(kept.join("\n"), source);
        assert!(made["after"].as_str().unwrap().contains("AEMU_KIND: android"));
        let doc: serde_yaml::Value = serde_yaml::from_str(made["after"].as_str().unwrap()).unwrap();
        assert_eq!(doc["jobs"]["one"]["steps"].as_sequence().unwrap().len(), 1);
        assert_eq!(doc["jobs"]["two"]["steps"].as_sequence().unwrap().len(), 5);
    }

    #[test]
    fn packing() {
        let mut inputs = serde_json::Map::new();
        for (name, value) in [("kind", "x"), ("fps", "10"), ("quality", "720"), ("shots", "0"), ("record", "0"), ("minutes", "5")] {
            inputs.insert(name.into(), json!(value));
        }
        let mut off = inputs.clone();
        live_pack(&mut off);
        assert_eq!(off["aemu"], "");
        assert_eq!(off["kind"], "x");
        assert_eq!(off.len(), 2);
        inputs.insert("shots".into(), json!("5"));
        live_pack(&mut inputs);
        let pack: Value = serde_json::from_str(inputs["aemu"].as_str().unwrap()).unwrap();
        assert_eq!(pack, json!({ "fps": "10", "quality": "720", "shots": "5", "record": "0" }));
    }

    #[test]
    fn samples() {
        let Ok(folder) = std::env::var("AEMU_LIVE_SAMPLES") else { return };
        for entry in std::fs::read_dir(folder).unwrap().flatten() {
            let source = std::fs::read_to_string(entry.path()).unwrap();
            match live_plan(&source, None, &Value::Null) {
                Ok(made) => {
                    println!("{}: added {} lines, jobs {}", entry.path().display(), made["added"], made["jobs"]);
                    if let Ok(out) = std::env::var("AEMU_LIVE_OUT") {
                        std::fs::write(std::path::Path::new(&out).join(entry.file_name()), made["after"].as_str().unwrap_or("")).unwrap();
                    }
                }
                Err(error) => println!("{}: {error}", entry.path().display()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU16, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    static USER: AtomicU16 = AtomicU16::new(200);
    static CHECK: AtomicU16 = AtomicU16::new(200);
    static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    const SPARE: &str = "ghp_spare000000000000000000000000000000";

    async fn github() {
        let door = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        std::env::set_var("AEMU_TEST_API", format!("http://{}", door.local_addr().unwrap()));
        std::env::set_var("AEMU_OAUTH_SECRET", "a".repeat(40));
        tokio::spawn(async move {
            while let Ok((mut line, _)) = door.accept().await {
                tokio::spawn(async move {
                    let mut heard = vec![0u8; 8192];
                    let size = line.read(&mut heard).await.unwrap_or(0);
                    let asked = String::from_utf8_lossy(&heard[..size]).to_string();
                    let (status, body) = if asked.starts_with("GET /user ") {
                        let status = USER.load(Ordering::SeqCst);
                        (status, if status == 200 { "{\"login\":\"alexdemo\"}" } else { "{\"message\":\"Bad credentials\"}" })
                    } else if asked.starts_with("POST /applications/") {
                        (CHECK.load(Ordering::SeqCst), "{}")
                    } else {
                        (200, "{}")
                    };
                    let _ = line.write_all(format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                });
            }
        });
    }

    fn says(user: u16, check: u16) {
        USER.store(user, Ordering::SeqCst);
        CHECK.store(check, Ordering::SeqCst);
    }

    fn saved() -> Core {
        let store = Store::memory();
        store.save("login", Some("{\"token\":\"gho_demo\",\"refresh\":null,\"expires\":0,\"client\":null}"));
        Core::new(store, true)
    }

    fn wait_over(core: &Core) {
        core.refused.lock().unwrap().again = 0;
    }

    #[tokio::test]
    async fn a_sign_in_is_kept_until_github_cancels_it() {
        let _turn = TURN.lock().await;
        github().await;

        says(200, 200);
        let core = saved();
        core.resume().await;
        assert!(core.signed_in());
        says(401, 200);
        for _ in 0..8 {
            core.check_in().await;
            wait_over(&core);
        }
        core.refused.lock().unwrap().since = 1;
        core.check_in().await;
        assert!(core.signed_in() && core.keeps_login());
        says(200, 200);
        wait_over(&core);
        core.check_in().await;
        assert!(core.signed_in() && core.refused.lock().unwrap().times == 0);

        says(401, 404);
        core.check_in().await;
        assert!(!core.signed_in() && !core.keeps_login());
        assert!(core.db.setting("signedOut").unwrap()["why"].as_str().unwrap().contains("confirmed"));
        assert_eq!(core.db.setting("signOuts").unwrap().as_array().unwrap().len(), 1);

        says(200, 200);
        let core = saved();
        core.resume().await;
        says(401, 503);
        for _ in 0..8 {
            core.check_in().await;
            wait_over(&core);
        }
        assert!(core.signed_in() && core.keeps_login());
        core.refused.lock().unwrap().since = now() - REFUSED_MS - 1;
        core.check_in().await;
        assert!(!core.signed_in() && !core.keeps_login());

        says(401, 200);
        let core = saved();
        core.resume().await;
        assert!(!core.signed_in() && core.keeps_login());
        assert!(core.state().unwrap()["retrying"] == true);
        says(200, 200);
        *core.resuming.lock().await = 0;
        core.resume().await;
        assert!(core.signed_in());

        says(401, 404);
        let core = saved();
        core.resume().await;
        assert!(!core.signed_in() && !core.keeps_login());

        says(401, 200);
        let core = saved();
        assert!(core.call("loginToken", json!({ "token": "gho_other" })).await.is_err());
        assert!(core.keeps_login());
    }

    fn on_a_runner() -> Core {
        let core = saved();
        core.set_runner();
        core
    }

    #[tokio::test]
    async fn a_runner_signs_itself_in_again_with_its_token() {
        let _turn = TURN.lock().await;
        github().await;
        std::env::set_var("AEMU_GITHUB_TOKEN", SPARE);

        says(200, 200);
        let core = on_a_runner();
        core.resume().await;
        assert!(core.signed_in() && core.token().unwrap() == "gho_demo");
        assert!(!core.fall_back().await);

        says(401, 404);
        core.check_in().await;
        assert!(!core.signed_in() && core.state().unwrap()["spare"] == true);
        assert!(!core.fall_back().await && !core.signed_in());
        assert!(core.spare_at.load(Ordering::SeqCst) > now());
        assert!(core.state().unwrap()["spareRefused"] == true);
        says(200, 200);
        assert!(!core.fall_back().await);
        core.call("loginToken", json!({ "token": "gho_bycode00000000000000" })).await.unwrap();
        assert!(core.signed_in() && core.state().unwrap()["spareRefused"] == true);
        says(401, 404);
        core.check_in().await;
        assert!(!core.signed_in() && core.spare_at.load(Ordering::SeqCst) == 0);
        says(200, 200);
        assert!(core.fall_back().await);
        assert!(core.signed_in() && core.token().unwrap() == SPARE && core.keeps_login());
        assert!(core.state().unwrap()["spareRefused"] == false);
        assert!(core.db.setting("signedOut").unwrap_or(Value::Null).is_null());

        says(401, 503);
        for _ in 0..8 {
            core.check_in().await;
            wait_over(&core);
        }
        core.refused.lock().unwrap().since = now() - REFUSED_MS - 1;
        core.check_in().await;
        assert!(!core.signed_in() && core.spare_at.load(Ordering::SeqCst) == 0);
        says(200, 200);
        assert!(core.fall_back().await && core.signed_in());

        core.call("logout", json!({})).await.unwrap();
        assert!(!core.signed_in() && !core.fall_back().await && core.state().unwrap()["spare"] == false);
        core.call("loginToken", json!({ "token": "gho_again0000000000000" })).await.unwrap();
        assert!(core.state().unwrap()["spare"] == true);

        let desktop = Core::new(Store::memory(), true);
        assert!(!desktop.fall_back().await && !desktop.signed_in());

        std::env::set_var("AEMU_GITHUB_TOKEN", "short");
        let core = on_a_runner();
        says(401, 404);
        core.resume().await;
        assert!(!core.signed_in() && !core.fall_back().await && core.state().unwrap()["spare"] == false);
        std::env::remove_var("AEMU_GITHUB_TOKEN");
    }

    #[tokio::test]
    async fn the_secret_can_come_from_the_settings() {
        let _turn = TURN.lock().await;
        github().await;
        assert!(Core::new(Store::memory(), true).state().unwrap()["checks"] == true);
        if OAUTH_SECRET.is_empty() {
            assert_eq!(oauth_secret(), "a".repeat(40));
            says(401, 404);
            let core = on_a_runner();
            core.resume().await;
            assert!(!core.signed_in() && !core.keeps_login());
            for wrong in ["", "tooshort", &"z".repeat(40), &"a".repeat(41)] {
                std::env::set_var("AEMU_OAUTH_SECRET", wrong);
                assert!(oauth_secret().is_empty());
            }
            says(401, 404);
            let core = on_a_runner();
            core.resume().await;
            assert!(!core.signed_in() && core.keeps_login());
        } else {
            std::env::set_var("AEMU_OAUTH_SECRET", "");
            assert_eq!(oauth_secret(), OAUTH_SECRET);
        }
    }
}
