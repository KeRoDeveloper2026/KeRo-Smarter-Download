//! The browser talks to the program through a small helper of ours that
//! the browser starts itself ("native messaging", kero-host.exe), not
//! over the network: nothing the browser does about web pages reaching
//! this computer, and no port another program (or Windows) keeps, can
//! stop it. The helper passes everything on to the program's local API.
//!
//! install_host puts the helper in the data folder, in a folder named by
//! the first hex digits of the helper's own SHA-256 — a copy named by its
//! contents: the one a browser has open is never written over, so an
//! update never waits for the browser to close. Next to the copy go the
//! two browser manifests, the registry entries tell Chrome and Firefox
//! where they are, and host.json in the data folder tells the helper
//! which local port the program's API is on.

use anyhow::Context;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// The name every browser knows the host by; it is also the last part of
/// the registry keys below.
pub const HOST_NAME: &str = "com.kerodownload.host";

fn chrome_hosts_key() -> String {
    format!(r"Software\Google\Chrome\NativeMessagingHosts\{HOST_NAME}")
}

fn firefox_hosts_key() -> String {
    format!(r"Software\Mozilla\NativeMessagingHosts\{HOST_NAME}")
}

/// The manifest a browser reads to find and start the host: its name,
/// where the copy lives, and that it speaks over standard input/output.
/// A browser only lets the extensions named here talk to the host, so
/// allowed_origins (Chromium) and allowed_extensions (Firefox) appear
/// only when an extension id is given.
pub fn manifest_json(
    host_exe: &Path,
    chromium_extension_id: Option<&str>,
    firefox_extension_id: Option<&str>,
) -> String {
    let mut m = serde_json::Map::new();
    m.insert("name".to_string(), HOST_NAME.into());
    m.insert(
        "description".to_string(),
        "KeRo Smarter Download browser host".into(),
    );
    m.insert("path".to_string(), host_exe.display().to_string().into());
    m.insert("type".to_string(), "stdio".into());
    if let Some(id) = chromium_extension_id {
        m.insert(
            "allowed_origins".to_string(),
            serde_json::json!([format!("chrome-extension://{id}/")]),
        );
    }
    if let Some(id) = firefox_extension_id {
        m.insert(
            "allowed_extensions".to_string(),
            serde_json::json!([id]),
        );
    }
    serde_json::Value::Object(m).to_string()
}

/// Put the bundled host where the browsers can start it, write its
/// manifests and registry entries, and leave the API port for it in
/// data_dir/host.json. Returns where the host copy lives.
pub fn install_host(
    data_dir: &Path,
    bundled_host: &Path,
    chromium_extension_id: Option<&str>,
    firefox_extension_id: Option<&str>,
    api_port: u16,
) -> anyhow::Result<PathBuf> {
    let bytes = std::fs::read(bundled_host).with_context(|| {
        format!("could not read the bundled host {}", bundled_host.display())
    })?;
    let digest = Sha256::digest(&bytes);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();

    let dir = data_dir.join("host").join(&hex[..16]);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("could not make the folder {}", dir.display()))?;
    let exe = dir.join("kero-host.exe");
    // A copy whose bytes already hash to this folder's name is the copy
    // a browser may be running right now: it stays untouched.
    let already_there = exe.exists()
        && std::fs::read(&exe)
            .map(|b| Sha256::digest(&b) == digest)
            .unwrap_or(false);
    if !already_there {
        std::fs::write(&exe, &bytes)
            .with_context(|| format!("could not write the host copy {}", exe.display()))?;
    }

    let chromium_manifest = dir.join("host-manifest-chromium.json");
    std::fs::write(
        &chromium_manifest,
        manifest_json(&exe, chromium_extension_id, None),
    )
    .with_context(|| format!("could not write {}", chromium_manifest.display()))?;
    let firefox_manifest = dir.join("host-manifest-firefox.json");
    std::fs::write(
        &firefox_manifest,
        manifest_json(&exe, None, firefox_extension_id),
    )
    .with_context(|| format!("could not write {}", firefox_manifest.display()))?;

    crate::winreg::set_string(
        &chrome_hosts_key(),
        "",
        &chromium_manifest.display().to_string(),
    )?;
    crate::winreg::set_string(
        &firefox_hosts_key(),
        "",
        &firefox_manifest.display().to_string(),
    )?;

    std::fs::write(
        data_dir.join("host.json"),
        serde_json::json!({ "api_port": api_port }).to_string(),
    )
    .with_context(|| format!("could not write {}", data_dir.join("host.json").display()))?;
    Ok(exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> serde_json::Value {
        serde_json::from_str(s).expect("the manifest is JSON")
    }

    #[test]
    fn manifest_has_the_fixed_fields() {
        let v = parse(&manifest_json(
            Path::new(r"C:\data\host\0123456789abcdef\kero-host.exe"),
            None,
            None,
        ));
        assert_eq!(v["name"], "com.kerodownload.host");
        assert_eq!(v["description"], "KeRo Smarter Download browser host");
        assert_eq!(v["type"], "stdio");
        assert_eq!(v["path"], r"C:\data\host\0123456789abcdef\kero-host.exe");
        assert!(v.get("allowed_origins").is_none());
        assert!(v.get("allowed_extensions").is_none());
    }

    #[test]
    fn manifest_names_the_chromium_extension() {
        let v = parse(&manifest_json(
            Path::new("kero-host.exe"),
            Some("abcdefghijklmnopqrstuvwxyz012345"),
            None,
        ));
        assert_eq!(
            v["allowed_origins"],
            serde_json::json!(["chrome-extension://abcdefghijklmnopqrstuvwxyz012345/"])
        );
        assert!(v.get("allowed_extensions").is_none());
    }

    #[test]
    fn manifest_names_the_firefox_extension() {
        let v = parse(&manifest_json(
            Path::new("kero-host.exe"),
            None,
            Some("kero@example.com"),
        ));
        assert_eq!(
            v["allowed_extensions"],
            serde_json::json!(["kero@example.com"])
        );
        assert!(v.get("allowed_origins").is_none());
    }

    #[test]
    fn manifest_names_both_extensions() {
        let v = parse(&manifest_json(
            Path::new("kero-host.exe"),
            Some("abc"),
            Some("kero@example.com"),
        ));
        assert_eq!(
            v["allowed_origins"],
            serde_json::json!(["chrome-extension://abc/"])
        );
        assert_eq!(
            v["allowed_extensions"],
            serde_json::json!(["kero@example.com"])
        );
    }

    #[test]
    fn hosts_keys_end_with_the_host_name() {
        assert_eq!(
            chrome_hosts_key(),
            r"Software\Google\Chrome\NativeMessagingHosts\com.kerodownload.host"
        );
        assert_eq!(
            firefox_hosts_key(),
            r"Software\Mozilla\NativeMessagingHosts\com.kerodownload.host"
        );
    }
}
