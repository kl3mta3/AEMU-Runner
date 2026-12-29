use crate::core::{fail, items, random_hex, sha_hex, text, Core, Res};
use serde_json::{json, Value};

const REMOTE_OPS: [&str; 44] = [
    "state", "loginDevice", "devicePoll", "logout", "taskList", "taskSave", "taskDelete", "taskCopy", "taskRun", "taskStop", "savedList", "notifyList", "notifySave",
    "notifyDelete", "notifyTest", "historyList", "statsList", "settingsGet", "settingsSet", "deviceList", "deviceRevoke", "deviceForget", "jobStart", "jobStatus", "jobStop", "about",
    "serviceSet", "monitor", "cacheInfo", "cacheClear", "deviceInvite", "deviceRevokeTag", "secretSet", "blockClear", "relaySet", "repoList", "repoClone", "turnPass", "turnSet",
    "hookKeyPut", "hookKeyDrop", "taskPass", "ntfyPublish", "ntfyTopic",
];

fn private_host(host: &str) -> bool {
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") || host.ends_with(".internal") {
        return true;
    }
    match host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(found)) => {
            let parts = found.octets();
            found.is_loopback() || found.is_private() || found.is_link_local() || (parts[0] == 100 && (64..128).contains(&parts[1]))
        }
        Ok(std::net::IpAddr::V6(found)) => found.is_loopback() || (found.segments()[0] & 0xfe00) == 0xfc00 || (found.segments()[0] & 0xffc0) == 0xfe80,
        Err(_) => false,
    }
}

fn clean_address(given: &str) -> Res<String> {
    let typed = given.trim().trim_end_matches('/');
    if typed.is_empty() {
        return Err(fail("Enter the runner's address, such as https://runner.example.com"));
    }
    let whole = if typed.contains("://") {
        typed.to_string()
    } else {
        let host = typed.split('/').next().unwrap_or("");
        let bare = host.rsplit_once(':').filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit())).map(|(name, _)| name).unwrap_or(host);
        format!("{}://{typed}", if private_host(bare) { "http" } else { "https" })
    };
    let trimmed = whole.as_str();
    let found = reqwest::Url::parse(trimmed).map_err(|_| fail("Enter the runner's address, such as https://runner.example.com"))?;
    let host = found.host_str().unwrap_or("");
    match found.scheme() {
        "https" => {}
        "http" if private_host(host) => {}
        "http" => return Err(fail("A runner on the internet must use https://. Plain http:// is only allowed on this computer or your own network.")),
        _ => return Err(fail("The address must start with https://")),
    }
    if host.is_empty() || !found.username().is_empty() || found.password().is_some() {
        return Err(fail("That is not a valid runner address"));
    }
    Ok(trimmed.to_string())
}

impl Core {
    pub(crate) async fn remote(&self, name: &str, body: &Value) -> Res {
        match name {
            "runnerList" => Ok(Value::Array(self.db.list("runner"))),
            "runnerPair" => self.runner_pair(body).await,
            "runnerAddress" => Ok(json!({ "url": clean_address(text(body, "url"))? })),
            "runnerProbe" => {
                let address = clean_address(text(body, "url"))?;
                let about = self.runner_probe(&address).await?;
                Ok(json!({ "url": address, "about": about }))
            }
            "runnerDelete" => {
                let id = text(body, "id").to_string();
                let _ = self.runner_call(&id, "deviceForget", json!({})).await;
                self.db.remove("runner", &id)?;
                self.store.save(&format!("runner.{id}"), None);
                self.store.save(&format!("runner.{id}.secret"), None);
                for waiting in self.db.list("rrevoke") {
                    if text(&waiting, "runner") == id {
                        let _ = self.db.remove("rrevoke", text(&waiting, "id"));
                    }
                }
                Ok(json!({}))
            }
            "runnerRename" => {
                let id = text(body, "id");
                let mut doc = self.db.get("runner", id).ok_or_else(|| fail("That runner was removed"))?;
                let name: String = text(body, "name").chars().take(60).collect();
                if name.is_empty() {
                    return Err(fail("Give the runner a name"));
                }
                doc["name"] = json!(name);
                self.db.put("runner", id, &doc)?;
                Ok(doc)
            }
            "runnerCall" => self.runner_call(text(body, "id"), text(body, "op"), body.get("body").cloned().unwrap_or(json!({}))).await,
            "runnerSend" => self.runner_send(body).await,
            "runnerTurn" => {
                let mut servers = Vec::new();
                for runner in self.db.list("runner") {
                    let asked = tokio::time::timeout(std::time::Duration::from_secs(6), self.runner_call(text(&runner, "id"), "turnPass", json!({}))).await;
                    if let Ok(Ok(found)) = asked {
                        if found["urls"].is_array() {
                            servers.push(json!({ "urls": found["urls"], "username": found["username"], "credential": found["credential"], "runner": text(&runner, "name") }));
                            break;
                        }
                    }
                }
                Ok(json!({ "servers": servers }))
            }
            "runnerSecret" => {
                let secret = random_hex(32);
                self.store.save("runner.pending.secret", Some(&secret));
                Ok(json!({ "hash": sha_hex(&secret), "secret": secret }))
            }
            "runnerSecretPending" => Ok(match self.store.load("runner.pending.secret") {
                Some(secret) => json!({ "hash": sha_hex(&secret), "secret": secret }),
                None => json!({}),
            }),
            "runnerSecretDrop" => {
                self.store.save("runner.pending.secret", None);
                Ok(json!({}))
            }
            "runnerSecretShow" => {
                let id = text(body, "id");
                let secret = self.store.load(&format!("runner.{id}.secret")).ok_or_else(|| fail("This computer does not hold that runner's secret. It was paired another way."))?;
                Ok(json!({ "hash": sha_hex(&secret), "secret": secret }))
            }
            "runnerSecretRefresh" => {
                let id = text(body, "id").to_string();
                let secret = random_hex(32);
                let hash = sha_hex(&secret);
                self.runner_call(&id, "secretSet", json!({ "hash": hash })).await?;
                self.store.save(&format!("runner.{id}.secret"), Some(&secret));
                Ok(json!({ "hash": hash, "secret": secret }))
            }
            "runnerDeviceList" => Ok(json!({ "devices": self.db.list("rdevice"), "waiting": self.db.list("rrevoke") })),
            "runnerDeviceAdd" => self.runner_device_add(body).await,
            "runnerDeviceRevoke" => self.runner_device_revoke(body).await,
            "runnerRevokeFlush" => Ok(json!({ "waiting": self.runner_flush().await })),
            _ => Err(crate::core::Fail { status: 404, message: "Not found".into() }),
        }
    }

    async fn runner_probe(&self, address: &str) -> Res {
        let response = self
            .http
            .get(format!("{address}/health"))
            .timeout(std::time::Duration::from_secs(20))
            .send()
            .await
            .map_err(|error| fail(format!("Could not reach the runner at {address}: {}", error.without_url())))?;
        let status = response.status();
        let about: Value = response.json().await.map_err(|_| fail(format!("{address} answered ({}), but not like an AEMU runner. Check the address, and that the runner is the thing answering there.", status.as_u16())))?;
        if about["app"] != "aemu-runner" {
            return Err(fail(format!("{address} answered, but it is not an AEMU runner")));
        }
        Ok(about)
    }

    async fn runner_pair(&self, body: &Value) -> Res {
        let address = clean_address(text(body, "url"))?;
        let how = text(body, "how");
        let entered = text(body, "code").trim().to_string();
        if entered.is_empty() {
            return Err(fail(match how {
                "secret" => "Enter the runner's secret, or click Generate to make one",
                "key" => "Enter the device key shown by the AEMU that added this device",
                _ => "Enter the pairing code the runner printed when it started",
            }));
        }
        if how == "secret" {
            if let Some(kept) = self.store.load("runner.pending.secret") {
                if sha_hex(&kept) == entered.to_lowercase() {
                    return Err(fail("That is the hash, which belongs on the runner. Here you enter the secret. AEMU still has the secret that goes with that hash: it is shown just below, click Use this secret."));
                }
            }
        }
        let field = match how {
            "secret" => "secret",
            "key" => "key",
            _ => "code",
        };
        let wait = std::time::Duration::from_secs(20);
        let about = self.runner_probe(&address).await?;
        let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "computer".into());
        let response = self
            .http
            .post(format!("{address}/pair"))
            .timeout(wait)
            .json(&json!({ field: entered, "name": format!("AEMU on {host}") }))
            .send()
            .await
            .map_err(|error| fail(format!("Could not reach the runner: {}", error.without_url())))?;
        let status = response.status();
        let found: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(fail(found["error"].as_str().unwrap_or("The runner did not accept that").to_string()));
        }
        let (Some(id), Some(token)) = (found["runner"].as_str(), found["token"].as_str()) else {
            return Err(fail("The runner's answer was not understood"));
        };
        if !id.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(fail("The runner's answer was not understood"));
        }
        let given: String = text(body, "name").chars().take(60).collect();
        let name = if given.is_empty() { about["name"].as_str().unwrap_or("Runner").to_string() } else { given };
        let doc = json!({ "id": id, "name": name, "url": address, "version": about["version"], "owner": found["owner"] != false });
        self.db.put("runner", id, &doc)?;
        self.store.save(&format!("runner.{id}"), Some(token));
        self.store.save(&format!("runner.{id}.secret"), if how == "secret" { Some(entered.as_str()) } else { None });
        if how == "secret" && self.store.load("runner.pending.secret").as_deref() == Some(entered.as_str()) {
            self.store.save("runner.pending.secret", None);
        }
        Ok(doc)
    }

    async fn runner_device_add(&self, body: &Value) -> Res {
        let runner = text(body, "runner").to_string();
        let known = text(body, "device");
        let device = if known.is_empty() {
            let name: String = text(body, "name").trim().chars().take(80).collect();
            if name.is_empty() {
                return Err(fail("Give the device a name"));
            }
            json!({ "id": random_hex(8), "name": name, "added": chrono::Utc::now().timestamp_millis() })
        } else {
            self.db.get("rdevice", known).ok_or_else(|| fail("That device was removed"))?
        };
        let tag = text(&device, "id").to_string();
        let made = self.runner_call(&runner, "deviceInvite", json!({ "name": text(&device, "name"), "tag": tag })).await?;
        self.db.put("rdevice", &tag, &device)?;
        let _ = self.db.remove("rrevoke", &format!("{runner}x{tag}"));
        Ok(json!({ "device": device, "key": made["key"], "ends": made["ends"] }))
    }

    async fn runner_device_revoke(&self, body: &Value) -> Res {
        let tag = text(body, "id").to_string();
        let device = self.db.get("rdevice", &tag).ok_or_else(|| fail("That device was removed"))?;
        let mut done = Vec::new();
        let mut waiting = Vec::new();
        for runner in self.db.list("runner") {
            let id = text(&runner, "id").to_string();
            if runner["owner"] == false {
                continue;
            }
            match self.runner_call(&id, "deviceRevokeTag", json!({ "tag": tag })).await {
                Ok(_) => done.push(text(&runner, "name").to_string()),
                Err(error) => {
                    let key = format!("{id}x{tag}");
                    self.db.put("rrevoke", &key, &json!({ "id": key, "runner": id, "runnerName": text(&runner, "name"), "tag": tag, "name": text(&device, "name"), "why": error.message, "at": chrono::Utc::now().timestamp_millis() }))?;
                    waiting.push(text(&runner, "name").to_string());
                }
            }
        }
        self.db.remove("rdevice", &tag)?;
        Ok(json!({ "done": done, "waiting": waiting }))
    }

    pub(crate) async fn runner_flush(&self) -> usize {
        let mut left = 0;
        for waiting in self.db.list("rrevoke") {
            let key = text(&waiting, "id").to_string();
            if self.db.get("runner", text(&waiting, "runner")).is_none() {
                let _ = self.db.remove("rrevoke", &key);
                continue;
            }
            match self.runner_call(text(&waiting, "runner"), "deviceRevokeTag", json!({ "tag": text(&waiting, "tag") })).await {
                Ok(_) => {
                    let _ = self.db.remove("rrevoke", &key);
                }
                Err(_) => left += 1,
            }
        }
        left
    }

    pub(crate) async fn runner_call(&self, id: &str, op: &str, body: Value) -> Res {
        if !REMOTE_OPS.contains(&op) {
            return Err(fail("That is not something a runner can be asked to do"));
        }
        let doc = self.db.get("runner", id).ok_or_else(|| fail("That runner was removed from Settings"))?;
        let address = clean_address(text(&doc, "url"))?;
        let token = self.store.load(&format!("runner.{id}")).ok_or_else(|| fail("This computer is no longer paired with that runner. Pair it again in Settings."))?;
        let name = text(&doc, "name").to_string();
        let response = self
            .http
            .post(format!("{address}/api/{op}"))
            .timeout(std::time::Duration::from_secs(60))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .map_err(|error| fail(format!("Could not reach the runner {name}: {}", error.without_url())))?;
        let status = response.status();
        let found: Value = response.json().await.unwrap_or(Value::Null);
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(fail(format!("The runner {name} no longer accepts this computer. Pair it again in Settings.")));
        }
        if !status.is_success() {
            return Err(fail(found["error"].as_str().map(String::from).unwrap_or_else(|| format!("The runner {name} answered {}", status.as_u16()))));
        }
        Ok(found)
    }

    async fn runner_ready(&self, id: &str, event: &Value) -> Result<Value, String> {
        let mut made = if text(event, "type") == "saved" {
            let saved = self.db.get("saved", text(event, "saved")).ok_or_else(|| "A Saved Event this task uses was removed".to_string())?;
            let mut inner = saved["event"].clone();
            inner["onFail"] = event["onFail"].clone();
            if text(&inner, "title").is_empty() {
                inner["title"] = saved["name"].clone();
            }
            inner
        } else {
            event.clone()
        };
        match text(&made, "type") {
            "runner" => return Err("A runner cannot be nested inside another runner".into()),
            "script" => {
                let path = std::path::PathBuf::from(text(&made, "path"));
                if !path.is_file() && !text(&made, "scriptName").is_empty() {
                    return Ok(made);
                }
                let size = std::fs::metadata(&path).map(|found| found.len()).map_err(|_| format!("The script {} was not found on this PC", path.display()))?;
                if size > 400_000 {
                    return Err("That script is too long to send to a runner".into());
                }
                made["scriptBody"] = json!(std::fs::read_to_string(&path).map_err(|error| error.to_string())?);
                made["scriptName"] = json!(path.file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default());
            }
            "notify" => {
                let dest_id = text(&made, "dest").to_string();
                let dest = self.db.get("notify", &dest_id).ok_or_else(|| "The chosen notification was removed".to_string())?;
                let mut payload = json!({ "dest": dest });
                if let Some(secret) = self.store.load(&format!("notify.{dest_id}")) {
                    payload["secret"] = json!(secret);
                }
                if let Some(extra) = self.store.load(&format!("notify.{dest_id}.extra")) {
                    payload["extra"] = json!(extra);
                }
                self.runner_call(id, "notifySave", payload).await.map_err(|error| error.message)?;
            }
            _ => {}
        }
        Ok(made)
    }

    async fn runner_send(&self, body: &Value) -> Res {
        let id = text(body, "id").to_string();
        let mut task = body["task"].clone();
        let mut ready = Vec::new();
        for event in items(&task, "events") {
            ready.push(self.runner_ready(&id, &event).await.map_err(fail)?);
        }
        task["events"] = Value::Array(ready);
        if text(&task, "zone").is_empty() {
            task["zone"] = json!(iana_time_zone::get_timezone().unwrap_or_default());
        }
        self.runner_call(&id, "taskSave", json!({ "task": task })).await
    }

    pub(crate) async fn runner_event(&self, task: &Value, event: &Value) -> Result<String, String> {
        let id = text(event, "runner").to_string();
        let doc = self.db.get("runner", &id).ok_or_else(|| "The runner this event uses was removed from Settings".to_string())?;
        let name = text(&doc, "name").to_string();
        let nested = items(event, "events");
        if nested.is_empty() {
            return Err("The runner node has no events under it".into());
        }
        let context = json!({ "id": text(task, "id"), "name": text(task, "name"), "repo": text(task, "repo"), "branch": text(task, "branch"), "zone": if text(task, "zone").is_empty() { iana_time_zone::get_timezone().unwrap_or_default() } else { text(task, "zone").to_string() }, "origin": "desktop", "confirmed": true });
        let stop = format!("stop:{}", text(task, "id"));
        let mut said = Vec::new();
        let mut failed = 0;
        for inner in nested {
            let label = if text(&inner, "title").is_empty() { text(&inner, "type").to_string() } else { text(&inner, "title").to_string() };
            let ready = self.runner_ready(&id, &inner).await?;
            let started = self.runner_call(&id, "jobStart", json!({ "task": context, "event": ready })).await.map_err(|error| error.message)?;
            let job = text(&started, "job").to_string();
            let mut misses = 0;
            let outcome = loop {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                if self.busy.lock().unwrap().contains(&stop) {
                    let _ = self.runner_call(&id, "jobStop", json!({ "task": text(task, "id") })).await;
                    return Err("Stopped".into());
                }
                match self.runner_call(&id, "jobStatus", json!({ "job": job })).await {
                    Ok(found) if found["done"] == true => break found,
                    Ok(_) => misses = 0,
                    Err(error) => {
                        misses += 1;
                        if misses > 30 {
                            return Err(format!("Lost contact with the runner {name}: {}", error.message));
                        }
                    }
                }
            };
            let line = format!("{label} on {name}: {}", text(&outcome, "text"));
            if outcome["ok"] == true {
                said.push(line);
            } else if text(&inner, "onFail") == "continue" {
                failed += 1;
                said.push(format!("(failed) {line}"));
            } else {
                return Err(line);
            }
        }
        let _ = failed;
        Ok(said.join(" | "))
    }
}
