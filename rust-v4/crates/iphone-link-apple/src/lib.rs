pub mod airplay;
pub mod amfi;
pub mod app_paths;
pub mod connection;
pub mod ddi;
pub mod diag_log;
pub mod hid;
pub mod link;
pub mod mirror;
pub mod models;
pub mod physical_stream;
pub mod rp_wifi_tls;
pub mod stream;
pub mod tunnel;
pub mod usbmux;
pub(crate) mod video_compat;
pub mod watch;
pub mod wifi;
pub mod wifi_discovery;
pub mod win_cng;

pub(crate) fn plist_to_bytes_binary(value: &plist::Value) -> Result<Vec<u8>, plist::Error> {
    let mut bytes = Vec::new();
    value.to_writer_binary(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn plist_to_bytes_xml(value: &plist::Value) -> Result<Vec<u8>, plist::Error> {
    let mut bytes = Vec::new();
    value.to_writer_xml(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn load_lockdown_pairing_file(
    udid: &str,
) -> Option<idevice::pairing_file::PairingFile> {
    let mut directories = crate::wifi::record_dirs();
    #[cfg(target_os = "linux")]
    directories.push(std::path::PathBuf::from("/var/lib/lockdown"));
    #[cfg(windows)]
    if let Some(program_data) = std::env::var_os("ProgramData") {
        directories.push(
            std::path::PathBuf::from(program_data)
                .join("Apple")
                .join("Lockdown"),
        );
    }

    directories
        .into_iter()
        .map(|directory| directory.join(format!("{udid}.plist")))
        .find_map(|path| idevice::pairing_file::PairingFile::read_from_file(path).ok())
}

/// Fetches a JSON endpoint (e.g. GitHub Releases API) using the crate's built-in `reqwest` (`rustls-tls`) client.
pub fn http_get_github_json(url: &str, timeout_ms: u64, user_agent: &str) -> Result<(u16, String), String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_millis(timeout_ms.max(1_000)))
        .build()
        .map_err(|e| format!("HTTP client init failed: {e}"))?;
    let resp = client
        .get(url)
        .header("User-Agent", user_agent)
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| format!("HTTP request failed: {e}"))?;
    let status = resp.status().as_u16();
    let body = resp.text().map_err(|e| format!("HTTP body read failed: {e}"))?;
    Ok((status, body))
}
