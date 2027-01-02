#![allow(dead_code)]

#[path = "../engine/src/core.rs"]
mod core;
#[path = "../engine/src/db.rs"]
mod db;
#[path = "../engine/src/dialogs.rs"]
mod dialogs;
#[path = "../engine/src/git.rs"]
mod git;
#[path = "../engine/src/notify.rs"]
mod notify;
#[path = "../engine/src/remote.rs"]
mod remote;
#[path = "../engine/src/schedule.rs"]
mod schedule;
mod relay;

use crate::core::{home, random_hex, sha_hex, Core, Store};
use axum::body::Bytes;
use axum::extract::ws::{WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const OPS: [&str; 26] = [
    "state", "loginDevice", "devicePoll", "logout", "taskList", "taskSave", "taskDelete", "taskCopy", "taskRun", "taskStop", "savedList", "notifyList", "notifySave",
    "notifyDelete", "notifyTest", "historyList", "statsList", "settingsGet", "settingsSet", "deviceList", "deviceRevoke", "deviceForget", "jobStart", "jobStatus", "jobStop", "about",
];
const OWN_OPS: [&str; 18] = ["serviceSet", "ntfyPublish", "ntfyTopic", "hookKeyPut", "hookKeyDrop", "taskPass", "monitor", "cacheInfo", "cacheClear", "deviceInvite", "deviceRevokeTag", "secretSet", "blockClear", "relaySet", "repoList", "repoClone", "turnPass", "turnSet"];
const OWNER_ONLY: [&str; 10] = ["serviceSet", "hookKeyPut", "hookKeyDrop", "deviceInvite", "deviceRevoke", "deviceRevokeTag", "secretSet", "blockClear", "relaySet", "turnSet"];
const PASS_MINUTES: u64 = 45;
const GIT_OPS: [&str; 24] = [
    "gitStatus", "gitDiff", "gitHistory", "gitCommitDiff", "gitCommit", "gitUndo", "gitPush", "gitPull", "gitFetch", "gitCheckout", "gitUnstash", "gitBranchNew", "gitBranchRename",
    "gitBranchDelete", "gitMerge", "gitCompare", "gitDiscard", "gitAbort", "gitRevert", "gitBranchAt", "gitTag", "gitCheckoutCommit", "gitCherryPick", "gitReset",
];
const RELAY_TRIES_A_MINUTE: u32 = 60;
const MAX_MISSES: u32 = 10;
const TRIES_A_MINUTE: usize = 5;
const SHORT_BLOCK: Duration = Duration::from_secs(15 * 60);
const LONG_BLOCK: Duration = Duration::from_secs(6 * 60 * 60);
const STRIKE_MEMORY: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_WATCHED: usize = 20_000;
const INVITE_MINUTES: i64 = 15;

struct Pairing {
    code: String,
    ends: Instant,
    misses: u32,
}

struct Invite {
    key: String,
    tag: String,
    name: String,
    ends: i64,
}

#[derive(Default)]
struct Seen {
    recent: Vec<Instant>,
    misses: u32,
    strikes: Vec<Instant>,
    until: Option<Instant>,
    long: bool,
}

struct Runner {
    core: Arc<Core>,
    id: String,
    name: String,
    pairing: Mutex<Option<Pairing>>,
    secret: Mutex<Option<String>>,
    env_hash: String,
    invites: Mutex<Vec<Invite>>,
    watch: Mutex<HashMap<IpAddr, Seen>>,
    hops: std::sync::atomic::AtomicUsize,
    probe: Mutex<String>,
    per_minute: usize,
    max_misses: u32,
    limits: bool,
    relay: relay::Relay,
    relay_on: std::sync::atomic::AtomicBool,
    relay_recent: Mutex<HashMap<IpAddr, (Instant, u32)>>,
    stun_port: u16,
    port: u16,
    host_port: Option<u16>,
    stun_host: String,
    video: relay::Video,
    ntfy_on: std::sync::atomic::AtomicBool,
    hooks_on: std::sync::atomic::AtomicBool,
    stun_on: Arc<std::sync::atomic::AtomicBool>,
}

type Shared = State<Arc<Runner>>;

fn answer(status: StatusCode, body: Value) -> Response {
    (status, [("content-type", "application/json; charset=utf-8"), ("cache-control", "no-store")], body.to_string()).into_response()
}

fn refuse(status: StatusCode, message: &str) -> Response {
    answer(status, json!({ "error": message }))
}

fn secure(headers: &HeaderMap) -> bool {
    match headers.get("x-forwarded-proto").and_then(|value| value.to_str().ok()) {
        Some(found) => matches!(found.split(',').next().map(|first| first.trim().to_ascii_lowercase()).as_deref(), Some("https") | Some("wss")),
        None => true,
    }
}

fn same(left: &str, right: &str) -> bool {
    left.len() == right.len() && left.bytes().zip(right.bytes()).fold(0u8, |sum, (a, b)| sum | (a ^ b)) == 0
}

fn caller(runner: &Runner, headers: &HeaderMap) -> Option<String> {
    known(runner, headers.get("authorization")?.to_str().ok()?.strip_prefix("Bearer ")?)
}

fn known(runner: &Runner, given: &str) -> Option<String> {
    let (id, secret) = given.split_once('.')?;
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    runner.core.db.get("device", id)?;
    let kept = runner.core.store.load(&format!("device.{id}"))?;
    same(&kept, secret).then(|| id.to_string())
}

fn hash_ok(given: &str) -> bool {
    given.len() == 64 && given.chars().all(|c| c.is_ascii_hexdigit())
}

fn plain(given: &Value) -> String {
    given.as_str().unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_uppercase()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn about(runner: &Runner) -> Value {
    json!({
        "app": "aemu-runner",
        "version": env!("CARGO_PKG_VERSION"),
        "runner": runner.id,
        "name": runner.name,
        "devices": runner.core.db.list("device").len(),
        "relay": runner.relay_on.load(std::sync::atomic::Ordering::Relaxed),
        "pairing": if runner.secret.lock().unwrap().is_some() { "secret" } else { "code" }
    })
}

async fn about_for(runner: &Runner, device: &str, owner: bool) -> Value {
    let mut found = about(runner);
    let state = runner.core.call("state", json!({})).await.unwrap_or(Value::Null);
    found["signedIn"] = state["signedIn"].clone();
    found["signedOut"] = state["signedOut"].clone();
    found["retrying"] = state["retrying"].clone();
    found["spare"] = state["spare"].clone();
    found["spareRefused"] = state["spareRefused"].clone();
    found["checks"] = state["checks"].clone();
    found["user"] = state["user"].clone();
    found["login"] = state["login"].clone();
    found["device"] = json!(device);
    found["owner"] = json!(owner);
    found
}

fn measure(runner: &Runner, peer: SocketAddr, headers: &HeaderMap) {
    let Some(given) = headers.get("x-aemu-probe").and_then(|value| value.to_str().ok()) else { return };
    let mut wanted = runner.probe.lock().unwrap();
    if wanted.is_empty() || wanted.as_str() != given {
        return;
    }
    wanted.clear();
    let found = if nearby(&peer.ip()) { headers.get_all("x-forwarded-for").iter().filter_map(|value| value.to_str().ok()).flat_map(|value| value.split(',')).filter(|part| part.trim().parse::<IpAddr>().is_ok()).count() } else { 0 };
    let before = runner.hops.swap(found, std::sync::atomic::Ordering::Relaxed);
    if before != found {
        println!("Measured {found} proxy step(s) in front of this runner (was {before}).");
    }
}

fn public_address() -> Option<String> {
    for name in ["AEMU_PUBLIC_URL", "COOLIFY_URL", "COOLIFY_FQDN"] {
        let given = std::env::var(name).unwrap_or_default();
        let first = given.split(',').next().unwrap_or("").trim().trim_end_matches('/');
        if first.is_empty() {
            continue;
        }
        return Some(if first.contains("://") { first.to_string() } else { format!("https://{first}") });
    }
    None
}

async fn self_check(runner: Arc<Runner>, address: String) {
    let mut failures = 0;
    let mut said = false;
    loop {
        tokio::time::sleep(Duration::from_secs(if failures == 0 { 5 } else { 60 })).await;
        let nonce = random_hex(16);
        *runner.probe.lock().unwrap() = nonce.clone();
        let reached = runner.core.http.get(format!("{address}/health")).timeout(Duration::from_secs(15)).header("x-aemu-probe", &nonce).send().await.map(|found| found.status().is_success()).unwrap_or(false);
        let answered = runner.probe.lock().unwrap().is_empty();
        runner.probe.lock().unwrap().clear();
        if reached && answered {
            if !said {
                said = true;
                println!("Proxies in front of this runner: {} (measured).", runner.hops.load(std::sync::atomic::Ordering::Relaxed));
            }
            failures = 0;
            tokio::time::sleep(Duration::from_secs(6 * 60 * 60)).await;
        } else {
            failures += 1;
            if failures == 3 {
                println!("Could not measure the proxies in front of this runner by calling {address}. Keeping {} step(s). Set AEMU_PROXIES to fix it by hand.", runner.hops.load(std::sync::atomic::Ordering::Relaxed));
            }
        }
    }
}

async fn health(State(runner): Shared, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap) -> Response {
    measure(&runner, peer, &headers);
    answer(StatusCode::OK, about(&runner))
}

fn nearby(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(found) => found.is_loopback() || found.is_private() || found.is_link_local(),
        IpAddr::V6(found) => found.is_loopback() || (found.segments()[0] & 0xfe00) == 0xfc00 || (found.segments()[0] & 0xffc0) == 0xfe80 || found.to_ipv4_mapped().map(|inner| inner.is_loopback() || inner.is_private()).unwrap_or(false),
    }
}

fn client(runner: &Runner, peer: SocketAddr, headers: &HeaderMap) -> IpAddr {
    let direct = peer.ip();
    let hops = runner.hops.load(std::sync::atomic::Ordering::Relaxed);
    if hops == 0 || !nearby(&direct) {
        return direct;
    }
    let chain: Vec<IpAddr> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|part| part.trim().parse::<IpAddr>().ok())
        .collect();
    if chain.len() >= hops {
        chain[chain.len() - hops]
    } else {
        chain.first().copied().unwrap_or(direct)
    }
}

fn gate(runner: &Runner, ip: IpAddr) -> Option<Response> {
    if !runner.limits {
        return None;
    }
    let now = Instant::now();
    let mut watch = runner.watch.lock().unwrap();
    if watch.len() > MAX_WATCHED {
        watch.retain(|_, seen| seen.until.map(|until| until > now).unwrap_or(false) || seen.strikes.iter().any(|at| now.duration_since(*at) < STRIKE_MEMORY));
    }
    let seen = watch.entry(ip).or_default();
    if let Some(until) = seen.until {
        if now < until {
            let message = if seen.long { "Too many wrong tries from your address. Pairing is blocked for it for 6 hours." } else { "Too many wrong tries from your address. Pairing is blocked for it for 15 minutes." };
            return Some(refuse(StatusCode::TOO_MANY_REQUESTS, message));
        }
        seen.until = None;
        seen.long = false;
    }
    seen.recent.retain(|at| now.duration_since(*at) < Duration::from_secs(60));
    if seen.recent.len() >= runner.per_minute {
        return Some(refuse(StatusCode::TOO_MANY_REQUESTS, "Too many pairing tries in a minute. Wait a minute and try again."));
    }
    seen.recent.push(now);
    None
}

fn miss(runner: &Runner, ip: IpAddr, message: &str) -> Response {
    if !runner.limits {
        println!("Wrong pairing try from {ip}: {message}");
        return refuse(StatusCode::FORBIDDEN, message);
    }
    let now = Instant::now();
    let mut watch = runner.watch.lock().unwrap();
    let seen = watch.entry(ip).or_default();
    seen.misses += 1;
    if seen.misses >= runner.max_misses {
        seen.misses = 0;
        seen.strikes.retain(|at| now.duration_since(*at) < STRIKE_MEMORY);
        seen.strikes.push(now);
        seen.long = seen.strikes.len() >= 2;
        seen.until = Some(now + if seen.long { LONG_BLOCK } else { SHORT_BLOCK });
        println!("Pairing is blocked for {ip} for {} after {} wrong tries.", if seen.long { "6 hours" } else { "15 minutes" }, runner.max_misses);
    }
    refuse(StatusCode::FORBIDDEN, message)
}

fn blocked(runner: &Runner) -> Vec<Value> {
    let now = Instant::now();
    let at = now_ms();
    runner
        .watch
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(ip, seen)| {
            let until = seen.until.filter(|until| *until > now)?;
            Some(json!({ "ip": ip.to_string(), "until": at + until.duration_since(now).as_millis() as i64, "long": seen.long }))
        })
        .collect()
}

fn folder_size(folder: &std::path::Path) -> u64 {
    let Ok(found) = std::fs::read_dir(folder) else { return 0 };
    found
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => folder_size(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map(|data| data.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

fn cache_folder() -> std::path::PathBuf {
    home().join(".aemu").join("repos")
}

fn cache_info() -> Value {
    let folder = cache_folder();
    let repos = std::fs::read_dir(&folder).map(|found| found.flatten().filter(|entry| entry.path().is_dir()).count()).unwrap_or(0);
    json!({ "bytes": folder_size(&folder), "repos": repos })
}

fn working(runner: &Runner) -> bool {
    let tasks = runner.core.busy.lock().unwrap().iter().any(|id| !id.starts_with("stop:"));
    let jobs = runner.core.jobs.lock().unwrap().values().any(|job| job["done"] != true);
    tasks || jobs
}

async fn pair(State(runner): Shared, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, body: Bytes) -> Response {
    if !secure(&headers) {
        return refuse(StatusCode::BAD_REQUEST, "Use https:// to reach this runner");
    }
    let ip = client(&runner, peer, &headers);
    if let Some(stop) = gate(&runner, ip) {
        return stop;
    }
    let given: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let secret = given["secret"].as_str().unwrap_or("").trim().to_string();
    let key = plain(&given["key"]);
    let code = plain(&given["code"]);
    let mut name: String = given["name"].as_str().unwrap_or("AEMU").chars().take(80).collect();
    let mut tag = String::new();
    let owner;
    if !secret.is_empty() {
        let Some(hash) = runner.secret.lock().unwrap().clone() else {
            return refuse(StatusCode::FORBIDDEN, "This runner has no secret set. Add AEMU_SECRET_HASH to its settings and restart it, or pair with the code from its log.");
        };
        if same(&hash, &secret.to_lowercase()) {
            return refuse(StatusCode::FORBIDDEN, "That is this runner's hash, not its secret. The hash belongs on the runner and is already there. In AEMU, enter the secret that was shown together with that hash. If you no longer have that secret, click Generate in AEMU for a new secret and hash, put the new hash on the runner, and restart it.");
        }
        if !same(&hash, &sha_hex(&secret)) {
            return miss(&runner, ip, "That secret is not right. If you are sure of it, check that AEMU_SECRET_HASH on the runner holds the hash that was generated together with this secret.");
        }
        owner = true;
    } else if !key.is_empty() {
        let now = now_ms();
        let found = {
            let mut invites = runner.invites.lock().unwrap();
            invites.retain(|invite| invite.ends > now);
            invites.iter().position(|invite| same(&invite.key, &key)).map(|at| invites.remove(at))
        };
        let Some(invite) = found else {
            return miss(&runner, ip, "That device key is not right, or it has expired");
        };
        if !invite.name.is_empty() {
            name = invite.name;
        }
        tag = invite.tag;
        owner = false;
    } else {
        let mut pairing = runner.pairing.lock().unwrap();
        let Some(open) = pairing.as_mut() else {
            let message = if runner.secret.lock().unwrap().is_some() { "Pair with this runner's secret, or with a device key from an AEMU that is already paired." } else { "This runner is not accepting new devices. Restart it to get a new pairing code." };
            return refuse(StatusCode::FORBIDDEN, message);
        };
        if Instant::now() > open.ends || (runner.limits && open.misses >= runner.max_misses) {
            *pairing = None;
            return refuse(StatusCode::FORBIDDEN, "The pairing code has expired. Restart the runner to get a new one.");
        }
        if code.is_empty() || !same(&open.code, &code) {
            open.misses += 1;
            drop(pairing);
            return miss(&runner, ip, "That pairing code is not right");
        }
        *pairing = None;
        owner = true;
    }
    if let Some(seen) = runner.watch.lock().unwrap().get_mut(&ip) {
        seen.misses = 0;
    }
    let id = random_hex(8);
    let made = random_hex(32);
    let now = now_ms();
    if runner.core.db.put("device", &id, &json!({ "id": id, "name": name, "added": now, "last": now, "owner": owner, "tag": tag })).is_err() {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, "The runner could not save the pairing");
    }
    runner.core.store.save(&format!("device.{id}"), Some(&made));
    println!("Paired with \"{name}\"{}.", if owner { "" } else { " using a device key" });
    answer(StatusCode::OK, json!({ "runner": runner.id, "name": runner.name, "token": format!("{id}.{made}"), "owner": owner }))
}

fn public_host() -> String {
    public_address().and_then(|address| reqwest::Url::parse(&address).ok()).and_then(|found| found.host_str().map(String::from)).unwrap_or_default()
}

fn relay_extra(runner: &Runner, headers: &HeaderMap) -> Value {
    if runner.stun_port == 0 || !runner.stun_on.load(std::sync::atomic::Ordering::Relaxed) {
        return json!({});
    }
    let named = if runner.stun_host.is_empty() {
        let host = headers.get("x-forwarded-host").or_else(|| headers.get("host")).and_then(|value| value.to_str().ok()).unwrap_or("");
        let host = host.split(',').next().unwrap_or("").trim();
        match host.rsplit_once(':') {
            Some((name, port)) if !name.ends_with(']') && port.chars().all(|c| c.is_ascii_digit()) && !name.contains(':') => name.to_string(),
            _ => host.to_string(),
        }
    } else {
        runner.stun_host.clone()
    };
    if named.is_empty() {
        json!({})
    } else {
        json!({ "stun": format!("{named}:{}", runner.stun_port) })
    }
}

fn barred(runner: &Runner, ip: &IpAddr) -> bool {
    if !runner.limits {
        return false;
    }
    let now = Instant::now();
    if runner.watch.lock().unwrap().get(ip).and_then(|seen| seen.until).map(|until| until > now).unwrap_or(false) {
        return true;
    }
    let mut recent = runner.relay_recent.lock().unwrap();
    if recent.len() > MAX_WATCHED {
        recent.retain(|_, (at, _)| now.duration_since(*at) < Duration::from_secs(60));
    }
    let entry = recent.entry(*ip).or_insert((now, 0));
    if now.duration_since(entry.0) >= Duration::from_secs(60) {
        *entry = (now, 0);
    }
    entry.1 += 1;
    entry.1 > RELAY_TRIES_A_MINUTE
}

async fn relay_ws(State(runner): Shared, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    if !secure(&headers) {
        return refuse(StatusCode::BAD_REQUEST, "Use https:// to reach this runner");
    }
    if !runner.relay_on.load(std::sync::atomic::Ordering::Relaxed) {
        return refuse(StatusCode::FORBIDDEN, "This runner's relay is turned off");
    }
    let ip = client(&runner, peer, &headers);
    if barred(&runner, &ip) {
        return refuse(StatusCode::TOO_MANY_REQUESTS, "Too many tries from your address. Try again later.");
    }
    let extra = relay_extra(&runner, &headers);
    upgrade.max_message_size(relay::MAX_FRAME).max_frame_size(relay::MAX_FRAME).on_upgrade(move |socket| relay_run(runner, socket, ip, extra))
}

async fn relay_run(runner: Arc<Runner>, mut socket: WebSocket, ip: IpAddr, extra: Value) {
    let Some(text) = relay::first(&mut socket).await else { return };
    match relay::read_hello(&text) {
        None => {
            let _ = miss(&runner, ip, "bad relay hello");
            relay::refuse(socket, "That is not a relay request this runner understands.").await
        }
        Some(relay::Hello::Host { room, token }) => match known(&runner, &token) {
            Some(device) => runner.relay.host(socket, room, device, extra).await,
            None => {
                let _ = miss(&runner, ip, "relay host with no pairing");
                relay::refuse(socket, "This device is not paired with the runner").await
            }
        },
        Some(relay::Hello::Attach { token, link, .. }) => match known(&runner, &token) {
            Some(_) => runner.relay.attach(socket, link).await,
            None => {
                let _ = miss(&runner, ip, "relay host with no pairing");
                relay::refuse(socket, "This device is not paired with the runner").await
            }
        },
        Some(relay::Hello::Guest { room, .. }) => runner.relay.guest(socket, room, extra).await,
    }
}

fn drop_device(runner: &Runner, id: &str) {
    runner.relay.drop_owner(id);
    runner.core.store.save(&format!("device.{id}"), None);
    let _ = runner.core.db.remove("device", id);
}

struct Feed {
    first: std::collections::VecDeque<Value>,
    rx: tokio::sync::broadcast::Receiver<Value>,
    tick: tokio::time::Interval,
    topics: Vec<String>,
    joined: String,
}

impl Feed {
    async fn next(&mut self) -> Option<Value> {
        loop {
            if let Some(found) = self.first.pop_front() {
                return Some(found);
            }
            tokio::select! {
                got = self.rx.recv() => match got {
                    Ok(found) if self.topics.iter().any(|topic| found["topic"] == topic.as_str()) => self.first.push_back(found),
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => return None,
                },
                _ = self.tick.tick() => self.first.push_back(notify::ntfy_note("keepalive", &self.joined)),
            }
        }
    }
}

async fn ntfy_ws(mut socket: WebSocket, mut feed: Feed) {
    loop {
        tokio::select! {
            found = feed.next() => match found {
                Some(found) => {
                    if socket.send(axum::extract::ws::Message::Text(found.to_string())).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            got = socket.recv() => match got {
                Some(Ok(axum::extract::ws::Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }
}

async fn ntfy(
    State(runner): Shared,
    Path((given, kind)): Path<(String, String)>,
    axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
    headers: HeaderMap,
    ws: Option<WebSocketUpgrade>,
) -> Response {
    if !secure(&headers) {
        return refuse(StatusCode::BAD_REQUEST, "Use https:// to reach this runner");
    }
    let topics: Vec<String> = given.split(',').map(String::from).collect();
    if !runner.ntfy_on.load(std::sync::atomic::Ordering::Relaxed) {
        return answer(StatusCode::NOT_FOUND, json!({ "code": 40401, "http": 404, "error": "page not found" }));
    }
    if !["json", "sse", "ws"].contains(&kind.as_str()) || topics.len() > 20 || !topics.iter().all(|topic| notify::ntfy_known(&runner.core, topic)) {
        return answer(StatusCode::NOT_FOUND, json!({ "code": 40401, "http": 404, "error": "page not found" }));
    }
    let asked = |names: [&str; 3]| -> String {
        names.iter().find_map(|name| query.get(*name).cloned().or_else(|| headers.get(format!("x-{name}")).and_then(|value| value.to_str().ok()).map(String::from))).unwrap_or_default()
    };
    let poll = ["1", "true", "yes"].contains(&asked(["poll", "po", "poll"]).as_str());
    let since = asked(["since", "si", "since"]);
    let cached = notify::ntfy_cached(&topics, &since, poll);
    if poll {
        let body: String = cached.iter().map(|found| if kind == "sse" { format!("data: {found}\n\n") } else { format!("{found}\n") }).collect();
        return (StatusCode::OK, [("content-type", if kind == "sse" { "text/event-stream; charset=utf-8" } else { "application/x-ndjson; charset=utf-8" }), ("cache-control", "no-store")], body).into_response();
    }
    let mut first: std::collections::VecDeque<Value> = std::collections::VecDeque::new();
    first.push_back(notify::ntfy_note("open", &given));
    first.extend(cached);
    let wait = Duration::from_secs(45);
    let feed = Feed { first, rx: notify::ntfy_listen(), tick: tokio::time::interval_at(tokio::time::Instant::now() + wait, wait), topics, joined: given };
    if kind == "ws" {
        return match ws {
            Some(upgrade) => upgrade.on_upgrade(move |socket| ntfy_ws(socket, feed)),
            None => refuse(StatusCode::BAD_REQUEST, "This address is for WebSocket connections"),
        };
    }
    let sse = kind == "sse";
    let stream = futures_util::stream::unfold(feed, move |mut feed| async move {
        let found = feed.next().await?;
        let line = match (sse, found["event"].as_str()) {
            (true, Some("message")) => format!("data: {found}\n\n"),
            (true, Some(event)) => format!("event: {event}\ndata: {found}\n\n"),
            _ => format!("{found}\n"),
        };
        Some((Ok::<String, std::convert::Infallible>(line), feed))
    });
    (StatusCode::OK, [("content-type", if sse { "text/event-stream; charset=utf-8" } else { "application/x-ndjson; charset=utf-8" }), ("cache-control", "no-store"), ("x-accel-buffering", "no")], axum::body::Body::from_stream(stream)).into_response()
}

async fn hook(State(runner): Shared, ConnectInfo(peer): ConnectInfo<SocketAddr>, method: axum::http::Method, uri: axum::http::Uri, headers: HeaderMap, body: Bytes) -> Response {
    if !secure(&headers) {
        return refuse(StatusCode::BAD_REQUEST, "Use https:// to reach this runner");
    }
    if !runner.hooks_on.load(std::sync::atomic::Ordering::Relaxed) {
        return refuse(StatusCode::FORBIDDEN, "Webhooks are turned off on this runner");
    }
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok()).unwrap_or("").to_string();
    let bearer = header("authorization");
    let key = if header("x-aemu-key").is_empty() { bearer.strip_prefix("Bearer ").unwrap_or("").to_string() } else { header("x-aemu-key") };
    let ask = schedule::HookAsk {
        method: method.to_string(),
        path: uri.path().strip_prefix("/hook").unwrap_or("").to_string(),
        key,
        signature: header("x-hub-signature-256"),
        event: header("x-github-event"),
        body: body.to_vec(),
        from: client(&runner, peer, &headers).to_string(),
    };
    let (status, found) = schedule::hook_http(&runner.core, ask).await;
    answer(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST), found)
}

async fn api(State(runner): Shared, headers: HeaderMap, Path(name): Path<String>, body: Bytes) -> Response {
    if !secure(&headers) {
        return refuse(StatusCode::BAD_REQUEST, "Use https:// to reach this runner");
    }
    let Some(device) = caller(&runner, &headers) else {
        return refuse(StatusCode::UNAUTHORIZED, "This device is not paired with the runner");
    };
    if !OPS.contains(&name.as_str()) && !OWN_OPS.contains(&name.as_str()) && !GIT_OPS.contains(&name.as_str()) {
        return refuse(StatusCode::NOT_FOUND, "The runner does not do that");
    }
    let given: Value = if body.is_empty() { json!({}) } else { serde_json::from_slice(&body).unwrap_or(json!({})) };
    if name.starts_with("ntfy") && !runner.ntfy_on.load(std::sync::atomic::Ordering::Relaxed) {
        return refuse(StatusCode::CONFLICT, "This runner's ntfy server is turned off. Turn it on in AEMU's Monitor.");
    }
    let mut owner = true;
    if let Some(mut doc) = runner.core.db.get("device", &device) {
        owner = doc["owner"] != false;
        let now = now_ms();
        if now - doc["last"].as_i64().unwrap_or(0) > 60_000 {
            doc["last"] = json!(now);
            let _ = runner.core.db.put("device", &device, &doc);
        }
    }
    if OWNER_ONLY.contains(&name.as_str()) && !owner {
        return refuse(StatusCode::BAD_REQUEST, "Only an AEMU that paired with this runner's secret can do that");
    }
    match name.as_str() {
        "about" => answer(StatusCode::OK, about_for(&runner, &device, owner).await),
        "monitor" => {
            let now = now_ms();
            let running: Vec<String> = runner.core.busy.lock().unwrap().iter().filter(|id| !id.starts_with("stop:")).cloned().collect();
            let jobs: Vec<Value> = runner
                .core
                .jobs
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, job)| job["done"] != true)
                .map(|(id, job)| {
                    let mut shown = job.clone();
                    shown["job"] = json!(id);
                    shown
                })
                .collect();
            let invites: Vec<Value> = {
                let mut invites = runner.invites.lock().unwrap();
                invites.retain(|invite| invite.ends > now);
                invites.iter().map(|invite| json!({ "name": invite.name, "tag": invite.tag, "ends": invite.ends })).collect()
            };
            answer(
                StatusCode::OK,
                json!({
                    "about": about_for(&runner, &device, owner).await,
                    "tasks": runner.core.db.list("task"),
                    "running": running,
                    "jobs": jobs,
                    "history": runner.core.db.history("", 30),
                    "devices": runner.core.db.list("device"),
                    "invites": invites,
                    "blocked": blocked(&runner),
                    "relay": {
                        "on": runner.relay_on.load(std::sync::atomic::Ordering::Relaxed),
                        "computers": runner.relay.counts().0,
                        "links": runner.relay.counts().1,
                        "moved": runner.relay.moved.load(std::sync::atomic::Ordering::Relaxed),
                        "stun": runner.stun_port
                    },
                    "video": { "ready": true, "on": runner.video.running(), "host": runner.video.host(), "guess": public_host(), "port": runner.video.port, "low": runner.video.low, "high": runner.video.high },
                    "services": {
                        "ntfy": runner.ntfy_on.load(std::sync::atomic::Ordering::Relaxed),
                        "hooks": runner.hooks_on.load(std::sync::atomic::Ordering::Relaxed),
                        "stun": runner.stun_on.load(std::sync::atomic::Ordering::Relaxed),
                        "stunPort": runner.stun_port
                    },
                    "ports": {
                        "web": runner.port,
                        "host": runner.host_port,
                        "stun": runner.stun_port,
                        "video": runner.video.port,
                        "low": runner.video.low,
                        "high": runner.video.high
                    },
                    "now": now
                }),
            )
        }
        "blockClear" => {
            let Ok(ip) = given["ip"].as_str().unwrap_or("").parse::<IpAddr>() else {
                return refuse(StatusCode::BAD_REQUEST, "Choose an address");
            };
            if let Some(seen) = runner.watch.lock().unwrap().get_mut(&ip) {
                seen.until = None;
                seen.long = false;
                seen.misses = 0;
                seen.recent.clear();
            }
            println!("The pairing block for {ip} was lifted from AEMU.");
            answer(StatusCode::OK, json!({}))
        }
        "relaySet" => {
            let on = given["on"] == true;
            if runner.core.db.set_setting("relayOff", &json!(!on)).is_err() {
                return refuse(StatusCode::INTERNAL_SERVER_ERROR, "The runner could not save that");
            }
            runner.relay_on.store(on, std::sync::atomic::Ordering::Relaxed);
            if !on {
                runner.relay.drop_all();
            }
            println!("The relay was turned {} from AEMU.", if on { "on" } else { "off" });
            answer(StatusCode::OK, json!({ "on": on }))
        }
        "serviceSet" => {
            let on = given["on"] == true;
            let (setting, flag, said): (&str, &std::sync::atomic::AtomicBool, &str) = match given["name"].as_str().unwrap_or("") {
                "ntfy" => ("ntfyOff", &runner.ntfy_on, "The ntfy server"),
                "hooks" => ("hooksOff", &runner.hooks_on, "Webhooks"),
                "stun" => ("stunOff", &*runner.stun_on, "Direct-connection checks"),
                _ => return refuse(StatusCode::BAD_REQUEST, "Choose what to turn on or off"),
            };
            if runner.core.db.set_setting(setting, &json!(!on)).is_err() {
                return refuse(StatusCode::INTERNAL_SERVER_ERROR, "The runner could not save that");
            }
            flag.store(on, std::sync::atomic::Ordering::Relaxed);
            println!("{said} turned {} from AEMU.", if on { "on" } else { "off" });
            answer(StatusCode::OK, json!({ "on": on }))
        }
        "turnPass" => {
            let video = &runner.video;
            match video.pass(PASS_MINUTES) {
                Some(found) => answer(StatusCode::OK, found),
                None => refuse(StatusCode::CONFLICT, "This runner's video relay is turned off"),
            }
        }
        "turnSet" => {
            let video = &runner.video;
            let on = given["on"] == true;
            if let Some(host) = given["host"].as_str() {
                let host = host.trim().trim_start_matches("https://").trim_start_matches("http://");
                let host = host.split('/').next().unwrap_or("").trim().to_string();
                if host.is_empty() || host.len() > 253 || !host.chars().all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c)) {
                    return refuse(StatusCode::BAD_REQUEST, "Enter a name or IP address that points straight at this server, such as turn.example.com or 203.0.113.10");
                }
                if runner.core.db.set_setting("videoHost", &json!(host)).is_err() {
                    return refuse(StatusCode::INTERNAL_SERVER_ERROR, "The runner could not save that");
                }
                video.rehost(host).await;
            }
            if on {
                if let Err(error) = video.start().await {
                    return refuse(StatusCode::CONFLICT, &error);
                }
            } else {
                video.stop();
            }
            let _ = runner.core.db.set_setting("videoOn", &json!(on));
            println!("The video relay was turned {} from AEMU.", if on { "on" } else { "off" });
            answer(StatusCode::OK, json!({ "on": on }))
        }
        "repoList" => {
            let folder = cache_folder();
            let mut found: Vec<Value> = std::fs::read_dir(&folder)
                .map(|entries| {
                    entries
                        .flatten()
                        .filter(|entry| entry.path().join(".git").exists())
                        .filter_map(|entry| entry.file_name().to_str().map(|name| name.replacen("__", "/", 1)))
                        .map(|repo| json!({ "repo": repo }))
                        .collect()
                })
                .unwrap_or_default();
            found.sort_by(|a, b| a["repo"].as_str().cmp(&b["repo"].as_str()));
            answer(StatusCode::OK, json!({ "repos": found }))
        }
        "repoClone" => {
            let repo = match crate::core::need_repo(&given) {
                Ok(found) => found,
                Err(error) => return refuse(StatusCode::BAD_REQUEST, &error.message),
            };
            if !runner.core.signed_in() {
                return refuse(StatusCode::CONFLICT, "Sign the runner in to GitHub first");
            }
            match runner.core.runner_copy(&repo).await {
                Ok(()) => answer(StatusCode::OK, json!({ "repo": repo })),
                Err(error) => refuse(StatusCode::BAD_REQUEST, &error),
            }
        }
        "cacheInfo" => answer(StatusCode::OK, cache_info()),
        "cacheClear" => {
            if working(&runner) {
                return refuse(StatusCode::CONFLICT, "Something is running on the runner. Stop it or wait for it to finish, then clear the cache.");
            }
            let folder = cache_folder();
            let before = folder_size(&folder);
            if folder.exists() {
                if let Err(error) = std::fs::remove_dir_all(&folder) {
                    return refuse(StatusCode::INTERNAL_SERVER_ERROR, &format!("The runner could not clear its cache: {error}"));
                }
            }
            runner.core.forget_clones(&folder);
            answer(StatusCode::OK, json!({ "freed": before }))
        }
        "deviceInvite" => {
            let label: String = given["name"].as_str().unwrap_or("").trim().chars().take(80).collect();
            let tag: String = given["tag"].as_str().unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric()).take(32).collect();
            if label.is_empty() {
                return refuse(StatusCode::BAD_REQUEST, "Give the device a name");
            }
            let key = random_hex(10).to_uppercase();
            let ends = now_ms() + INVITE_MINUTES * 60_000;
            let mut invites = runner.invites.lock().unwrap();
            invites.retain(|invite| invite.ends > now_ms() && (tag.is_empty() || invite.tag != tag));
            if invites.len() >= 20 {
                return refuse(StatusCode::BAD_REQUEST, "Too many device keys are waiting to be used. Wait for some to expire.");
            }
            invites.push(Invite { key: key.clone(), tag, name: label, ends });
            answer(StatusCode::OK, json!({ "key": key, "ends": ends }))
        }
        "deviceRevokeTag" => {
            let tag = given["tag"].as_str().unwrap_or("").to_string();
            if tag.is_empty() || !tag.chars().all(|c| c.is_ascii_alphanumeric()) {
                return refuse(StatusCode::BAD_REQUEST, "Choose a device");
            }
            runner.invites.lock().unwrap().retain(|invite| invite.tag != tag);
            let mut removed = 0;
            for doc in runner.core.db.list("device") {
                if doc["tag"].as_str() == Some(tag.as_str()) {
                    drop_device(&runner, doc["id"].as_str().unwrap_or(""));
                    removed += 1;
                }
            }
            answer(StatusCode::OK, json!({ "removed": removed }))
        }
        "secretSet" => {
            let hash = given["hash"].as_str().unwrap_or("").trim().to_lowercase();
            if !hash_ok(&hash) {
                return refuse(StatusCode::BAD_REQUEST, "That is not a secret hash");
            }
            if runner.core.db.set_setting("secretHash", &json!(hash)).is_err() || runner.core.db.set_setting("secretEnv", &json!(runner.env_hash)).is_err() {
                return refuse(StatusCode::INTERNAL_SERVER_ERROR, "The runner could not save the new secret");
            }
            *runner.secret.lock().unwrap() = Some(hash);
            *runner.pairing.lock().unwrap() = None;
            println!("The runner's secret was changed from AEMU.");
            answer(StatusCode::OK, json!({}))
        }
        "deviceForget" | "deviceRevoke" => {
            let target = if name == "deviceForget" { device } else { given["id"].as_str().unwrap_or("").to_string() };
            if target.is_empty() || !target.chars().all(|c| c.is_ascii_alphanumeric()) {
                return refuse(StatusCode::BAD_REQUEST, "Choose a device");
            }
            drop_device(&runner, &target);
            answer(StatusCode::OK, json!({}))
        }
        _ => match runner.core.call(&name, given).await {
            Ok(found) => answer(StatusCode::OK, found),
            Err(error) => {
                let status = if error.status == 401 { 409 } else { error.status };
                answer(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST), json!({ "error": error.message }))
            }
        },
    }
}

#[tokio::main]
async fn main() {
    if std::env::var("AEMU_HOME").map(|found| found.trim().is_empty()).unwrap_or(true) {
        if std::path::Path::new("/data").is_dir() {
            std::env::set_var("AEMU_HOME", "/data");
        }
    }
    if let Ok(extra) = std::env::var("AEMU_EXTRA_CA") {
        match std::fs::read_to_string(extra.trim()) {
            Ok(added) => {
                let system = ["/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/cert.pem"]
                    .iter()
                    .find_map(|file| std::fs::read_to_string(file).ok())
                    .unwrap_or_default();
                let folder = std::path::PathBuf::from(std::env::var("AEMU_HOME").unwrap_or_else(|_| ".".into())).join(".aemu");
                let _ = std::fs::create_dir_all(&folder);
                let bundle = folder.join("ca-bundle.pem");
                if std::fs::write(&bundle, format!("{system}\n{added}\n")).is_ok() {
                    std::env::set_var("SSL_CERT_FILE", &bundle);
                    std::env::set_var("GIT_SSL_CAINFO", &bundle);
                    std::env::set_var("CURL_CA_BUNDLE", &bundle);
                    println!("Trusting the extra certificate in {}.", extra.trim());
                }
            }
            Err(error) => eprintln!("The certificate file in AEMU_EXTRA_CA could not be read: {error}"),
        }
    }
    let core = Arc::new(Core::new(Store::desktop(), false));
    core.attach();
    core.set_runner();
    let id = match core.db.setting("runnerId").and_then(|value| value.as_str().map(String::from)) {
        Some(found) => found,
        None => {
            let made = random_hex(8);
            let _ = core.db.set_setting("runnerId", &json!(made));
            made
        }
    };
    let name = std::env::var("AEMU_NAME").ok().filter(|given| !given.trim().is_empty()).unwrap_or_else(|| "AEMU runner".to_string());
    let port: u16 = std::env::var("AEMU_PORT").ok().and_then(|given| given.parse().ok()).unwrap_or(4790);
    let host_port: Option<u16> = std::env::var("AEMU_HOST_PORT").ok().and_then(|given| given.trim().parse().ok());
    let _ = core.call("state", json!({})).await;
    core.fall_back().await;
    let given_secret = std::env::var("AEMU_OAUTH_SECRET").unwrap_or_default();
    if !given_secret.trim().is_empty() {
        if crate::core::oauth_secret().is_empty() {
            eprintln!("AEMU_OAUTH_SECRET does not look like a client secret, which is 40 letters and numbers. It is not used.");
        } else {
            println!("AEMU_OAUTH_SECRET is set. The runner asks GitHub before it gives up a sign-in, and cancels old sign-ins it replaces.");
        }
    }
    tokio::spawn(schedule::engine(core.clone()));
    let given_hash = std::env::var("AEMU_SECRET_HASH").unwrap_or_default().trim().to_lowercase();
    if !given_hash.is_empty() && !hash_ok(&given_hash) {
        eprintln!("AEMU_SECRET_HASH is not a secret hash (64 letters and numbers), so it is ignored. Copy the line AEMU shows when you click Generate.");
    }
    let env_hash = if hash_ok(&given_hash) { given_hash } else { String::new() };
    let kept = core.db.setting("secretHash").and_then(|value| value.as_str().map(String::from)).filter(|value| hash_ok(value));
    let seen = core.db.setting("secretEnv").and_then(|value| value.as_str().map(String::from)).unwrap_or_default();
    let secret = match kept {
        Some(found) if seen == env_hash => Some(found),
        _ => {
            let _ = core.db.set_setting("secretHash", &Value::Null);
            (!env_hash.is_empty()).then(|| env_hash.clone())
        }
    };
    let preset: String = std::env::var("AEMU_PAIR_CODE").unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_uppercase();
    let code = if preset.len() >= 8 { preset } else { random_hex(4).to_uppercase() };
    let by_secret = secret.is_some();
    let stun_port: u16 = std::env::var("AEMU_STUN_PORT").ok().and_then(|given| given.trim().parse().ok()).unwrap_or(3478);
    let turn_host = std::env::var("AEMU_TURN_HOST").unwrap_or_default().trim().to_string();
    let turn_port: u16 = std::env::var("AEMU_TURN_PORT").ok().and_then(|given| given.trim().parse().ok()).unwrap_or(3479);
    let (turn_low, turn_high) = std::env::var("AEMU_TURN_PORTS")
        .ok()
        .and_then(|given| {
            let (low, high) = given.trim().split_once('-')?;
            let (low, high) = (low.trim().parse::<u16>().ok()?, high.trim().parse::<u16>().ok()?);
            (low >= 1024 && high >= low).then_some((low, high))
        })
        .unwrap_or((49160, 49200));
    let turn_host = core.db.setting("videoHost").and_then(|found| found.as_str().map(String::from)).filter(|found| !found.is_empty()).unwrap_or(turn_host);
    let video = relay::Video::new(turn_host.clone(), turn_port, turn_low, turn_high);
    let mut video_said = format!("off, with no address yet. Turn it on in AEMU's Monitor and give it an address that points straight at this server. It needs UDP port {turn_port} and ports {turn_low} to {turn_high}");
    if !turn_host.is_empty() {
        video_said = format!("set up at {turn_host}, UDP port {turn_port} and ports {turn_low} to {turn_high}, turned off (turn it on in AEMU's Monitor)");
        if core.db.setting("videoOn") == Some(json!(true)) {
            match video.start().await {
                Ok(()) => video_said = format!("on at {turn_host}, UDP port {turn_port} and ports {turn_low} to {turn_high}"),
                Err(error) => video_said = format!("could not start: {error}"),
            }
        }
    }
    let stun_on = Arc::new(std::sync::atomic::AtomicBool::new(core.db.setting("stunOff") != Some(json!(true))));
    if stun_port != 0 {
        tokio::spawn(relay::stun(stun_port, stun_on.clone()));
    }
    let limits = !["off", "0", "false", "no"].contains(&std::env::var("AEMU_PAIR_LIMITS").unwrap_or_default().trim().to_lowercase().as_str());
    let per_minute: usize = std::env::var("AEMU_PAIR_TRIES_PER_MINUTE").ok().and_then(|given| given.trim().parse().ok()).filter(|given| *given > 0).unwrap_or(TRIES_A_MINUTE);
    let max_misses: u32 = std::env::var("AEMU_PAIR_WRONG_TRIES").ok().and_then(|given| given.trim().parse().ok()).filter(|given| *given > 0).unwrap_or(MAX_MISSES);
    let runner = Arc::new(Runner {
        core: core.clone(),
        id: id.clone(),
        name: name.clone(),
        pairing: Mutex::new((!by_secret).then(|| Pairing { code: code.clone(), ends: Instant::now() + Duration::from_secs(30 * 60), misses: 0 })),
        secret: Mutex::new(secret),
        env_hash,
        invites: Mutex::new(Vec::new()),
        watch: Mutex::new(HashMap::new()),
        hops: std::sync::atomic::AtomicUsize::new(std::env::var("AEMU_PROXIES").ok().and_then(|given| given.trim().parse().ok()).unwrap_or(1)),
        probe: Mutex::new(String::new()),
        per_minute,
        max_misses,
        limits,
        relay: relay::Relay::new(relay::Limits {
            rooms: 64,
            rooms_per_owner: 16,
            links: 64,
            links_per_room: 4,
            bytes_per_second: std::env::var("AEMU_RELAY_KB_PER_SECOND").ok().and_then(|given| given.trim().parse::<u64>().ok()).filter(|given| *given > 0).unwrap_or(2048) * 1024,
        }),
        relay_on: std::sync::atomic::AtomicBool::new(core.db.setting("relayOff") != Some(json!(true))),
        relay_recent: Mutex::new(HashMap::new()),
        stun_port,
        port,
        host_port,
        stun_host: std::env::var("AEMU_STUN_HOST").unwrap_or_default().trim().to_string(),
        video,
        ntfy_on: std::sync::atomic::AtomicBool::new(core.db.setting("ntfyOff") != Some(json!(true))),
        hooks_on: std::sync::atomic::AtomicBool::new(core.db.setting("hooksOff") != Some(json!(true))),
        stun_on,
    });
    let runner_relay_on = runner.relay_on.load(std::sync::atomic::Ordering::Relaxed);
    let hops_now = runner.hops.load(std::sync::atomic::Ordering::Relaxed);
    let hops_fixed = std::env::var("AEMU_PROXIES").map(|given| given.trim().parse::<usize>().is_ok()).unwrap_or(false);
    let upstream = std::env::var("AEMU_NTFY_UPSTREAM").unwrap_or_else(|_| "https://ntfy.sh".to_string());
    notify::ntfy_setup(public_address().as_deref().unwrap_or(""), if ["off", "none", "0", ""].contains(&upstream.trim()) { "" } else { upstream.trim() });
    let hops_said = match (hops_fixed, public_address()) {
        (true, _) => format!("Proxies in front of this runner: {hops_now} (set by AEMU_PROXIES)."),
        (false, Some(address)) => {
            let said = format!("Proxies in front of this runner: assuming {hops_now} until measured by calling {address}.");
            tokio::spawn(self_check(runner.clone(), address));
            said
        }
        (false, None) => format!("Proxies in front of this runner: assuming {hops_now}. Set AEMU_PUBLIC_URL to this runner's public address to have it measured, or AEMU_PROXIES to fix it by hand."),
    };
    let app = Router::new().route("/health", get(health)).route("/pair", post(pair)).route("/relay", get(relay_ws)).route("/api/:name", post(api)).route("/v1/health", get(|| async { answer(StatusCode::OK, json!({ "healthy": true })) })).route("/:topics/:kind", get(ntfy)).route("/hook", axum::routing::any(hook)).route("/hook/*rest", axum::routing::any(hook)).with_state(runner.clone());
    let listener = match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
        Ok(found) => found,
        Err(error) => {
            eprintln!("The AEMU runner could not listen on port {port}: {error}");
            std::process::exit(1);
        }
    };
    println!("AEMU runner \"{name}\" ({id}) is listening on port {port}.");
    println!(
        "Ports: web {}, direct-connection checks {}, video relay UDP {turn_port} and UDP {turn_low}-{turn_high}.",
        match host_port {
            Some(outer) if outer != port => format!("{outer} on the server (port {port} inside the container)"),
            _ => port.to_string(),
        },
        if stun_port == 0 { "none".to_string() } else { format!("UDP {stun_port}") }
    );
    println!("Signed in to GitHub: {}.", if core.signed_in() { "yes" } else if core.keeps_login() { "not yet, GitHub could not be reached. The sign-in is kept and tried again" } else { "not yet (sign it in from AEMU after pairing)" });
    println!("Paired devices: {}.", core.db.list("device").len());
    if limits {
        println!("Pairing limits: {per_minute} tries a minute for each address, blocked after {max_misses} wrong tries.");
    } else {
        println!("WARNING: pairing limits are OFF (AEMU_PAIR_LIMITS=off). Wrong tries are not limited and no address is blocked. Use this for testing only.");
    }
    println!("{hops_said}");
    println!("Video relay: {video_said}.");
    println!(
        "ntfy server: {}. Webhooks: {}.",
        if runner.ntfy_on.load(std::sync::atomic::Ordering::Relaxed) { "on" } else { "off (turn it on in AEMU's Monitor)" },
        if runner.hooks_on.load(std::sync::atomic::Ordering::Relaxed) { "on" } else { "off (turn them on in AEMU's Monitor)" }
    );
    println!("Relay: {}. Direct-connection checks: {}.", if runner_relay_on { "on" } else { "off (turn it on in AEMU's Monitor)" }, if stun_port == 0 { "off".to_string() } else if !runner.stun_on.load(std::sync::atomic::Ordering::Relaxed) { "off (turn them on in AEMU's Monitor)".to_string() } else { format!("UDP port {stun_port}") });
    if by_secret {
        println!("Pairing: with this runner's secret. In AEMU open Settings, Runners, click +, and enter this runner's address and the secret.");
        println!("No pairing code is printed while a secret is set.");
    } else {
        println!("Pairing code: {}-{} (valid for 30 minutes, one use).", &code[..4], &code[4..]);
        println!("In AEMU open Settings, Runners, click +, and enter this runner's address and that code.");
        println!("To pair with a secret instead, set AEMU_SECRET_HASH. AEMU makes the line for you: Settings, Runners, +, Generate.");
    }
    if let Err(error) = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await {
        eprintln!("The AEMU runner stopped: {error}");
    }
}
