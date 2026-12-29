use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

pub const MAX_FRAME: usize = 256 * 1024;
const HELLO_WAIT: Duration = Duration::from_secs(8);
const ATTACH_WAIT: Duration = Duration::from_secs(15);
const IDLE: Duration = Duration::from_secs(150);

pub struct Limits {
    pub rooms: usize,
    pub rooms_per_owner: usize,
    pub links: usize,
    pub links_per_room: usize,
    pub bytes_per_second: u64,
}

struct Room {
    owner: String,
    notify: mpsc::Sender<String>,
    links: Arc<AtomicUsize>,
    serial: u64,
}

pub struct Relay {
    pub limits: Limits,
    rooms: Mutex<HashMap<String, Room>>,
    waiting: Mutex<HashMap<String, oneshot::Sender<(WebSocket, oneshot::Sender<()>)>>>,
    links: AtomicUsize,
    serial: AtomicU64,
    pub moved: AtomicU64,
    stop: tokio::sync::Notify,
}

pub enum Hello {
    Host { room: String, token: String },
    Attach { room: String, token: String, link: String },
    Guest { room: String, token: String },
}

fn room_ok(room: &str) -> bool {
    room.len() == 64 && room.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn read_hello(text: &str) -> Option<Hello> {
    let given: Value = serde_json::from_str(text).ok()?;
    if given["v"] != 1 {
        return None;
    }
    let room = given["room"].as_str()?.to_lowercase();
    if !room_ok(&room) {
        return None;
    }
    let token = given["token"].as_str().unwrap_or("").to_string();
    match given["role"].as_str()? {
        "host" => match given["link"].as_str() {
            Some(link) if link.len() == 32 && link.chars().all(|c| c.is_ascii_hexdigit()) => Some(Hello::Attach { room, token, link: link.to_string() }),
            Some(_) => None,
            None => Some(Hello::Host { room, token }),
        },
        "guest" => Some(Hello::Guest { room, token }),
        _ => None,
    }
}

async fn say(socket: &mut WebSocket, body: Value) -> bool {
    socket.send(Message::Text(body.to_string())).await.is_ok()
}

pub async fn refuse(mut socket: WebSocket, message: &str) {
    let _ = say(&mut socket, json!({ "error": message })).await;
    let _ = socket.close().await;
}

pub async fn first(socket: &mut WebSocket) -> Option<String> {
    match tokio::time::timeout(HELLO_WAIT, socket.recv()).await {
        Ok(Some(Ok(Message::Text(text)))) if text.len() <= 12 * 1024 => Some(text),
        _ => None,
    }
}

impl Relay {
    pub fn new(limits: Limits) -> Relay {
        Relay { limits, rooms: Mutex::new(HashMap::new()), waiting: Mutex::new(HashMap::new()), links: AtomicUsize::new(0), serial: AtomicU64::new(1), moved: AtomicU64::new(0), stop: tokio::sync::Notify::new() }
    }

    pub fn counts(&self) -> (usize, usize) {
        (self.rooms.lock().unwrap().len(), self.links.load(Ordering::Relaxed))
    }

    pub fn drop_owner(&self, owner: &str) {
        self.rooms.lock().unwrap().retain(|_, room| room.owner != owner);
    }

    pub fn drop_all(&self) {
        self.rooms.lock().unwrap().clear();
        self.waiting.lock().unwrap().clear();
        self.stop.notify_waiters();
    }

    pub fn has_room(&self, room: &str) -> bool {
        self.rooms.lock().unwrap().contains_key(room)
    }

    pub async fn host(&self, mut socket: WebSocket, room: String, owner: String, extra: Value) {
        let (notify, mut inbox) = mpsc::channel::<String>(16);
        let serial = self.serial.fetch_add(1, Ordering::Relaxed);
        let full = {
            let mut rooms = self.rooms.lock().unwrap();
            let mine = rooms.values().filter(|each| each.owner == owner).count();
            let replacing = rooms.contains_key(&room);
            if !replacing && (rooms.len() >= self.limits.rooms || mine >= self.limits.rooms_per_owner) {
                true
            } else {
                rooms.insert(room.clone(), Room { owner, notify, links: Arc::new(AtomicUsize::new(0)), serial });
                false
            }
        };
        if full {
            return refuse(socket, "This relay is full for now. Try again later.").await;
        }
        let mut hello = json!({ "ok": true, "role": "host" });
        if let (Some(base), Some(more)) = (hello.as_object_mut(), extra.as_object()) {
            for (key, value) in more {
                base.insert(key.clone(), value.clone());
            }
        }
        let mut alive = say(&mut socket, hello).await;
        while alive {
            tokio::select! {
                told = inbox.recv() => match told {
                    Some(link) => alive = say(&mut socket, json!({ "join": link })).await,
                    None => break,
                },
                got = tokio::time::timeout(IDLE, socket.recv()) => match got {
                    Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) | Err(_) => break,
                    Ok(Some(Ok(Message::Text(text)))) if text == "ping" => alive = socket.send(Message::Text("pong".into())).await.is_ok(),
                    Ok(Some(Ok(_))) => {}
                },
            }
        }
        let mut rooms = self.rooms.lock().unwrap();
        if rooms.get(&room).map(|found| found.serial == serial).unwrap_or(false) {
            rooms.remove(&room);
        }
        drop(rooms);
    }

    pub async fn guest(&self, mut socket: WebSocket, room: String, extra: Value) {
        let found = self.rooms.lock().unwrap().get(&room).map(|found| (found.notify.clone(), found.links.clone()));
        let Some((notify, counter)) = found else {
            return refuse(socket, "That computer is not connected to this relay right now.").await;
        };
        if counter.load(Ordering::Relaxed) >= self.limits.links_per_room || self.links.load(Ordering::Relaxed) >= self.limits.links {
            return refuse(socket, "Too many connections are open through this relay. Try again later.").await;
        }
        let link: String = {
            use rand::RngCore;
            let mut bytes = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut bytes);
            bytes.iter().map(|byte| format!("{byte:02x}")).collect()
        };
        let (give, take) = oneshot::channel::<(WebSocket, oneshot::Sender<()>)>();
        self.waiting.lock().unwrap().insert(link.clone(), give);
        if notify.send(link.clone()).await.is_err() {
            self.waiting.lock().unwrap().remove(&link);
            return refuse(socket, "That computer is not connected to this relay right now.").await;
        }
        let mut hello = json!({ "ok": true, "role": "guest" });
        if let (Some(base), Some(more)) = (hello.as_object_mut(), extra.as_object()) {
            for (key, value) in more {
                base.insert(key.clone(), value.clone());
            }
        }
        if !say(&mut socket, hello).await {
            self.waiting.lock().unwrap().remove(&link);
            return;
        }
        let (other, held) = match tokio::time::timeout(ATTACH_WAIT, take).await {
            Ok(Ok(found)) => found,
            _ => {
                self.waiting.lock().unwrap().remove(&link);
                return refuse(socket, "That computer did not answer in time.").await;
            }
        };
        counter.fetch_add(1, Ordering::Relaxed);
        self.links.fetch_add(1, Ordering::Relaxed);
        self.pipe(socket, other).await;
        drop(held);
        counter.fetch_sub(1, Ordering::Relaxed);
        self.links.fetch_sub(1, Ordering::Relaxed);
    }

    pub async fn attach(&self, socket: WebSocket, link: String) {
        let found = self.waiting.lock().unwrap().remove(&link);
        match found {
            Some(give) => {
                let (held, done) = oneshot::channel::<()>();
                if give.send((socket, held)).is_ok() {
                    let _ = done.await;
                }
            }
            None => refuse(socket, "That connection is no longer waiting.").await,
        }
    }

    async fn pipe(&self, mut guest: WebSocket, mut host: WebSocket) {
        if !say(&mut guest, json!({ "ready": true })).await || !say(&mut host, json!({ "ready": true })).await {
            return;
        }
        let (guest_out, guest_in) = guest.split();
        let (host_out, host_in) = host.split();
        let rate = self.limits.bytes_per_second.max(16 * 1024);
        let moved = &self.moved;
        let one_way = |mut from: futures_util::stream::SplitStream<WebSocket>, mut to: futures_util::stream::SplitSink<WebSocket, Message>| async move {
            let mut window = tokio::time::Instant::now();
            let mut used: u64 = 0;
            loop {
                let got = match tokio::time::timeout(IDLE, from.next()).await {
                    Ok(Some(Ok(found))) => found,
                    _ => break,
                };
                let size = match &got {
                    Message::Binary(bytes) => bytes.len(),
                    Message::Text(text) => text.len(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                if size > MAX_FRAME {
                    break;
                }
                if window.elapsed() >= Duration::from_secs(1) {
                    window = tokio::time::Instant::now();
                    used = 0;
                }
                used += size as u64;
                moved.fetch_add(size as u64, Ordering::Relaxed);
                if to.send(got).await.is_err() {
                    break;
                }
                if used >= rate {
                    tokio::time::sleep_until(window + Duration::from_secs(1)).await;
                    window = tokio::time::Instant::now();
                    used = 0;
                }
            }
            let _ = to.close().await;
        };
        tokio::select! {
            _ = one_way(guest_in, host_out) => {}
            _ = one_way(host_in, guest_out) => {}
            _ = self.stop.notified() => {}
        }
    }
}

pub async fn stun(port: u16, on: Arc<std::sync::atomic::AtomicBool>) {
    let Ok(socket) = tokio::net::UdpSocket::bind(("0.0.0.0", port)).await else {
        eprintln!("The relay could not listen for direct-connection checks on UDP port {port}.");
        return;
    };
    let mut buffer = [0u8; 600];
    loop {
        let Ok((size, from)) = socket.recv_from(&mut buffer).await else { continue };
        if !on.load(Ordering::Relaxed) {
            continue;
        }
        if size < 20 || size > 548 || buffer[0] != 0x00 || buffer[1] != 0x01 || buffer[4..8] != [0x21, 0x12, 0xA4, 0x42] {
            continue;
        }
        let mut reply = Vec::with_capacity(44);
        reply.extend_from_slice(&[0x01, 0x01, 0x00, 0x00, 0x21, 0x12, 0xA4, 0x42]);
        reply.extend_from_slice(&buffer[8..20]);
        let port = from.port() ^ 0x2112;
        match from.ip() {
            IpAddr::V4(found) => {
                reply.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
                reply.extend_from_slice(&port.to_be_bytes());
                let cookie = [0x21u8, 0x12, 0xA4, 0x42];
                reply.extend(found.octets().iter().zip(cookie.iter()).map(|(a, b)| a ^ b));
            }
            IpAddr::V6(found) => {
                reply.extend_from_slice(&[0x00, 0x20, 0x00, 0x14, 0x00, 0x02]);
                reply.extend_from_slice(&port.to_be_bytes());
                let mut mask = vec![0x21u8, 0x12, 0xA4, 0x42];
                mask.extend_from_slice(&buffer[8..20]);
                reply.extend(found.octets().iter().zip(mask.iter()).map(|(a, b)| a ^ b));
            }
        }
        let length = (reply.len() - 20) as u16;
        reply[2..4].copy_from_slice(&length.to_be_bytes());
        let _ = socket.send_to(&reply, from).await;
    }
}

#[cfg(windows)]
fn steady(socket: &tokio::net::UdpSocket) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{WSAIoctl, SIO_UDP_CONNRESET};
    let off: u32 = 0;
    let mut done: u32 = 0;
    unsafe {
        WSAIoctl(socket.as_raw_socket() as usize, SIO_UDP_CONNRESET, &off as *const u32 as *const core::ffi::c_void, 4, std::ptr::null_mut(), 0, &mut done, std::ptr::null_mut(), None);
    }
}

#[cfg(not(windows))]
fn steady(_socket: &tokio::net::UdpSocket) {}

struct Gate {
    secret: Arc<Mutex<String>>,
}

impl turn::auth::AuthHandler for Gate {
    fn auth_handle(&self, username: &str, realm: &str, from: std::net::SocketAddr) -> Result<Vec<u8>, turn::Error> {
        let secret = self.secret.lock().unwrap().clone();
        if secret.is_empty() {
            return Err(turn::Error::Other("the video relay is turned off".into()));
        }
        turn::auth::LongTermAuthHandler::new(secret).auth_handle(username, realm, from)
    }
}

pub struct Video {
    host: Mutex<String>,
    pub port: u16,
    pub low: u16,
    pub high: u16,
    secret: Arc<Mutex<String>>,
    server: tokio::sync::Mutex<Option<turn::server::Server>>,
}

impl Video {
    pub fn new(host: String, port: u16, low: u16, high: u16) -> Video {
        Video { host: Mutex::new(host), port, low, high, secret: Arc::new(Mutex::new(String::new())), server: tokio::sync::Mutex::new(None) }
    }

    pub fn host(&self) -> String {
        self.host.lock().unwrap().clone()
    }

    pub async fn rehost(&self, host: String) {
        if self.host() == host {
            return;
        }
        self.stop();
        let mut held = self.server.lock().await;
        if let Some(server) = held.take() {
            let _ = server.close().await;
        }
        *self.host.lock().unwrap() = host;
    }

    pub fn running(&self) -> bool {
        !self.secret.lock().unwrap().is_empty()
    }

    pub async fn start(&self) -> Result<(), String> {
        use turn::relay::relay_range::RelayAddressGeneratorRanges;
        use turn::server::config::{ConnConfig, ServerConfig};
        let mut held = self.server.lock().await;
        let host = self.host();
        if host.is_empty() {
            return Err("Enter the video relay's address first: a name or IP address that points straight at this server".into());
        }
        if held.is_none() {
            let address = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|error| format!("The video relay's address {host} could not be looked up: {error}"))?
                .map(|found| found.ip())
                .find(|ip| ip.is_ipv4())
                .ok_or_else(|| format!("The video relay's address {host} has no IPv4 address"))?;
            let socket = tokio::net::UdpSocket::bind(("0.0.0.0", self.port)).await.map_err(|error| format!("The video relay could not listen on UDP port {}: {error}", self.port))?;
            steady(&socket);
            let made = turn::server::Server::new(ServerConfig {
                conn_configs: vec![ConnConfig {
                    conn: Arc::new(socket),
                    relay_addr_generator: Box::new(RelayAddressGeneratorRanges {
                        relay_address: address,
                        min_port: self.low,
                        max_port: self.high,
                        max_retries: 20,
                        address: "0.0.0.0".to_owned(),
                        net: Arc::new(webrtc_util::vnet::net::Net::new(None)),
                    }),
                }],
                realm: "aemu".to_owned(),
                auth_handler: Arc::new(Gate { secret: self.secret.clone() }),
                channel_bind_timeout: Duration::from_secs(0),
                alloc_close_notify: None,
            })
            .await
            .map_err(|error| format!("The video relay could not start: {error}"))?;
            *held = Some(made);
        }
        let secret: String = {
            use rand::RngCore;
            let mut bytes = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut bytes);
            bytes.iter().map(|byte| format!("{byte:02x}")).collect()
        };
        *self.secret.lock().unwrap() = secret;
        Ok(())
    }

    pub fn stop(&self) {
        self.secret.lock().unwrap().clear();
    }

    pub fn pass(&self, minutes: u64) -> Option<Value> {
        let secret = self.secret.lock().unwrap().clone();
        if secret.is_empty() {
            return None;
        }
        let (username, credential) = turn::auth::generate_long_term_credentials(&secret, Duration::from_secs(minutes * 60)).ok()?;
        Some(json!({ "urls": [format!("turn:{}:{}?transport=udp", self.host(), self.port)], "username": username, "credential": credential, "minutes": minutes }))
    }
}
