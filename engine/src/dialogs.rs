use std::path::PathBuf;

#[cfg(feature = "desktop")]
pub async fn pick_folder(title: &str) -> Option<PathBuf> {
    rfd::AsyncFileDialog::new().set_title(title).pick_folder().await.map(|found| found.path().to_path_buf())
}

#[cfg(feature = "desktop")]
pub async fn pick_file(title: &str, filter: Option<(&str, &[&str])>) -> Option<PathBuf> {
    let mut dialog = rfd::AsyncFileDialog::new().set_title(title);
    if let Some((name, endings)) = filter {
        dialog = dialog.add_filter(name, endings);
    }
    dialog.pick_file().await.map(|found| found.path().to_path_buf())
}

#[cfg(feature = "desktop")]
pub async fn save_file(title: &str, name: &str) -> Option<PathBuf> {
    rfd::AsyncFileDialog::new().set_title(title).set_file_name(name).save_file().await.map(|found| found.path().to_path_buf())
}

#[cfg(feature = "desktop")]
pub fn autostart(on: bool) -> Result<(), String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let launcher = auto_launch::AutoLaunchBuilder::new()
        .set_app_name("AEMU")
        .set_app_path(&program.to_string_lossy())
        .set_args(&["--autostart"])
        .build()
        .map_err(|error| error.to_string())?;
    let done = if on { launcher.enable() } else { launcher.disable() };
    done.map_err(|error| error.to_string())
}

#[cfg(feature = "desktop")]
pub fn keychain_works() -> bool {
    keyring::Entry::new("AEMU", "probe")
        .and_then(|entry| {
            entry.set_password("ok")?;
            let found = entry.get_password()?;
            let _ = entry.delete_credential();
            Ok(found == "ok")
        })
        .unwrap_or(false)
}

#[cfg(feature = "desktop")]
pub fn keychain_load(name: &str) -> Option<String> {
    if let Some(found) = keyring::Entry::new("AEMU", name).ok().and_then(|entry| entry.get_password().ok()) {
        return Some(found);
    }
    let old = keyring::Entry::new("IEMU", name).ok()?;
    let found = old.get_password().ok()?;
    keychain_save(name, Some(&found));
    let _ = old.delete_credential();
    Some(found)
}

#[cfg(feature = "desktop")]
pub fn keychain_save(name: &str, value: Option<&str>) {
    if let Ok(entry) = keyring::Entry::new("AEMU", name) {
        let _ = match value {
            Some(text) => entry.set_password(text),
            None => entry.delete_credential(),
        };
    }
}

#[cfg(not(feature = "desktop"))]
pub async fn pick_folder(_title: &str) -> Option<PathBuf> {
    None
}

#[cfg(not(feature = "desktop"))]
pub async fn pick_file(_title: &str, _filter: Option<(&str, &[&str])>) -> Option<PathBuf> {
    None
}

#[cfg(not(feature = "desktop"))]
pub async fn save_file(_title: &str, _name: &str) -> Option<PathBuf> {
    None
}

#[cfg(not(feature = "desktop"))]
pub fn autostart(_on: bool) -> Result<(), String> {
    Err("Starting with the computer is set on the desktop app".into())
}

#[cfg(not(feature = "desktop"))]
pub fn keychain_works() -> bool {
    false
}

#[cfg(not(feature = "desktop"))]
pub fn keychain_load(_name: &str) -> Option<String> {
    None
}

#[cfg(not(feature = "desktop"))]
pub fn keychain_save(_name: &str, _value: Option<&str>) {}
