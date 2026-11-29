//! Wi-Fi pairing records and RemotePairing tunnels.
//!
//! USB setup enables wireless lockdown, pairs the iPhone over the USB
//! RemotePairing lockdown service, and saves a `remote_<udid>.plist` record.
//! Mirroring then opens the `_remotepairing._tcp` control channel, creates a
//! TLS-PSK data tunnel, and feeds it into the userspace TCP adapter.

use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use idevice::lockdown::LockdownClient;
use idevice::provider::{IdeviceProvider, UsbmuxdProvider};
use idevice::remote_pairing::{
    connect_tls_psk_tunnel_native, RemotePairingClient, RemotePairingLockdownService,
    RpPairingFile, RpPairingSocket,
};
use idevice::tcp::adapter::Adapter;
use idevice::tcp::handle::AdapterHandle;
use idevice::usbmuxd::{Connection, UsbmuxdAddr};
use idevice::{IdeviceService, ReadWrite};

const APP_LABEL: &str = "iphone-link";
const REMOTE_PAIRING_PORT: u16 = 49152;

pub type Control = RemotePairingClient<RpPairingSocket<Box<dyn ReadWrite>>>;

pub struct Tunnel {
    pub adapter: AdapterHandle,
    pub rsd_port: u16,
    /// Keeps the RemotePairing control channel and its device-side listener alive.
    pub control: Control,
}

#[derive(Clone, Debug)]
pub struct Record {
    pub udid: String,
    pub peer_alt_irk: [u8; 16],
    pub private_key: Vec<u8>,
    pub public_key: Vec<u8>,
    pub identifier: String,
}

pub fn hostname() -> String {
    let env = std::env::var("HOSTNAME");
    if let Ok(name) = env {
        let name = name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    for path in ["/etc/hostname", "/proc/sys/kernel/hostname"] {
        if let Ok(name) = fs::read_to_string(path) {
            let name = name.trim();
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    "iPhoneLinkHost".to_string()
}

fn host_identifier(host: &str) -> String {
    uuid::Uuid::new_v3(&uuid::Uuid::NAMESPACE_DNS, host.as_bytes())
        .to_string()
        .to_uppercase()
}

/// Directories searched for pymobiledevice3-compatible `remote_<udid>.plist`
/// records. `IPHONE_LINK_PAIRING_DIR` overrides the list.
pub fn record_dirs() -> Vec<PathBuf> {
    if let Ok(dir) = std::env::var("IPHONE_LINK_PAIRING_DIR") {
        let dir = dir.trim();
        if !dir.is_empty() {
            return vec![PathBuf::from(dir)];
        }
    }

    let mut dirs = Vec::new();
    if let Some(data) = dirs::data_dir() {
        dirs.push(data.join("iphone-link").join("pairing"));
    }
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".pymobiledevice3"));
    }
    dirs
}

fn write_dir() -> Option<PathBuf> {
    record_dirs().into_iter().next()
}

fn parse_record(path: &Path, udid: &str) -> Option<Record> {
    let value: plist::Value = plist::from_file(path).ok()?;
    let dict = value.into_dictionary()?;
    let irk = dict
        .get("peer_alt_irk")
        .or_else(|| dict.get("alt_irk"))
        .and_then(|value| value.as_data())?;
    let peer_alt_irk = <[u8; 16]>::try_from(irk).ok()?;
    let private_key = dict
        .get("private_key")
        .and_then(|value| value.as_data())
        .filter(|key| key.len() == 32)?
        .to_vec();
    let public_key = dict
        .get("public_key")
        .and_then(|value| value.as_data())
        .filter(|key| key.len() == 32)?
        .to_vec();
    let identifier = dict
        .get("identifier")
        .and_then(|value| value.as_string())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| host_identifier(&hostname()));

    Some(Record {
        udid: udid.to_string(),
        peer_alt_irk,
        private_key,
        public_key,
        identifier,
    })
}

pub fn records() -> Vec<Record> {
    let mut output = Vec::new();
    for dir in record_dirs() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Some(udid) = name
                .strip_prefix("remote_")
                .and_then(|name| name.strip_suffix(".plist"))
            else {
                continue;
            };
            if let Some(record) = parse_record(&entry.path(), udid) {
                output.push(record);
            }
        }
    }
    output
}

pub fn find_record(udid: &str) -> Option<Record> {
    records()
        .into_iter()
        .find(|record| record.udid.eq_ignore_ascii_case(udid))
}

pub fn has_record(udid: &str) -> bool {
    record_dirs().iter().any(|dir| {
        dir.join(format!("remote_{udid}.plist")).is_file()
            || dir
                .read_dir()
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .any(|entry| {
                    entry.file_name().to_str().is_some_and(|name| {
                        name.strip_prefix("remote_")
                            .and_then(|name| name.strip_suffix(".plist"))
                            .is_some_and(|name| name.eq_ignore_ascii_case(udid))
                    })
                })
    })
}

fn rp_file(record: &Record) -> Result<RpPairingFile, String> {
    let mut dict = plist::Dictionary::new();
    dict.insert(
        "public_key".into(),
        plist::Value::Data(record.public_key.clone()),
    );
    dict.insert(
        "private_key".into(),
        plist::Value::Data(record.private_key.clone()),
    );
    dict.insert(
        "identifier".into(),
        plist::Value::String(record.identifier.clone()),
    );
    dict.insert(
        "alt_irk".into(),
        plist::Value::Data(record.peer_alt_irk.to_vec()),
    );
    let mut bytes = Vec::new();
    plist::to_writer_xml(&mut bytes, &plist::Value::Dictionary(dict))
        .map_err(|error| format!("pairing record: {error}"))?;
    RpPairingFile::from_bytes(&bytes).map_err(|error| format!("pairing record: {error}"))
}

fn save_record(udid: &str, peer_alt_irk: &[u8], file: &RpPairingFile) -> Result<PathBuf, String> {
    let dir = write_dir().ok_or_else(|| "no pairing record directory is available".to_string())?;
    fs::create_dir_all(&dir)
        .map_err(|error| format!("pairing directory {}: {error}", dir.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }

    let path = dir.join(format!("remote_{udid}.plist"));
    let mut dict = plist::Dictionary::new();
    dict.insert(
        "peer_alt_irk".into(),
        plist::Value::Data(peer_alt_irk.to_vec()),
    );
    dict.insert("alt_irk".into(), plist::Value::Data(peer_alt_irk.to_vec()));
    dict.insert(
        "private_key".into(),
        plist::Value::Data(file.private_key_bytes()),
    );
    dict.insert(
        "public_key".into(),
        plist::Value::Data(file.public_key_bytes()),
    );
    dict.insert(
        "identifier".into(),
        plist::Value::String(file.identifier().to_string()),
    );

    plist::to_file_xml(&path, &plist::Value::Dictionary(dict))
        .map_err(|error| format!("write {}: {error}", path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("protect {}: {error}", path.display()))?;
    }

    Ok(path)
}

async fn usb_provider(udid: &str) -> Result<UsbmuxdProvider, String> {
    let addr = UsbmuxdAddr::from_env_var().map_err(|error| format!("usbmuxd address: {error}"))?;
    let mut mux = tokio::time::timeout(Duration::from_secs(3), addr.connect(1))
        .await
        .map_err(|_| "usbmuxd did not respond.".to_string())?
        .map_err(|error| format!("usbmuxd: {error:?}"))?;
    let devices = mux
        .get_devices()
        .await
        .map_err(|error| format!("usbmuxd devices: {error:?}"))?;
    let device = devices
        .into_iter()
        .find(|device| {
            device.connection_type == Connection::Usb && device.udid.eq_ignore_ascii_case(udid)
        })
        .ok_or_else(|| "Connect this iPhone with a USB cable to set up Wi-Fi.".to_string())?;
    Ok(device.to_provider(addr, APP_LABEL))
}

/// Enables wireless lockdown and creates the RemotePairing Wi-Fi record over USB.
pub async fn setup(udid: &str) -> Result<String, String> {
    let provider = usb_provider(udid).await?;
    let mut lockdown = LockdownClient::connect(&provider)
        .await
        .map_err(|error| format!("lockdown: {error:?}"))?;
    let pairing = provider
        .get_pairing_file()
        .await
        .map_err(|error| format!("pairing record (Trust this computer): {error:?}"))?;
    lockdown
        .start_session(&pairing)
        .await
        .map_err(|error| format!("lockdown session: {error:?}"))?;

    lockdown
        .set_value(
            "EnableWifiConnections",
            true.into(),
            Some("com.apple.mobile.wireless_lockdown"),
        )
        .await
        .map_err(|error| format!("enable Wi-Fi connections: {error:?}"))?;
    let _ = lockdown
        .set_value(
            "EnableWifiDebugging",
            true.into(),
            Some("com.apple.mobile.wireless_lockdown"),
        )
        .await;

    let host = hostname();
    let service = RemotePairingLockdownService::connect(&provider)
        .await
        .map_err(|error| format!("RemotePairing service: {error:?}"))?;
    let mut client = service
        .into_client(&host)
        .map_err(|error| format!("RemotePairing channel: {error:?}"))?;
    let mut file = match find_record(udid) {
        Some(record) => rp_file(&record)?,
        None => RpPairingFile::generate(&host),
    };
    client
        .connect(&mut file, || async { "000000".to_string() })
        .await
        .map_err(|error| {
            format!(
                "RemotePairing setup failed ({error:?}). Keep the iPhone unlocked, tap Trust, and try again."
            )
        })?;

    let Some(peer) = client.paired_peer_device().ok() else {
        return Ok("Wi-Fi is already set up. Unplug the USB cable to connect wirelessly.".into());
    };
    save_record(udid, &peer.alt_irk, &file)?;
    Ok("Wi-Fi is set up. Unplug the USB cable and refresh to connect wirelessly.".into())
}

fn pairing_port() -> u16 {
    std::env::var("IPHONE_LINK_RP_PORT")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|port| *port > 0)
        .unwrap_or(REMOTE_PAIRING_PORT)
}

fn tunnel_ip(value: &str) -> Result<IpAddr, String> {
    value
        .parse::<IpAddr>()
        .map_err(|error| format!("tunnel address {value}: {error}"))
}

fn ipv6_or_mapped(value: IpAddr) -> IpAddr {
    match value {
        IpAddr::V6(address) => IpAddr::V6(address),
        IpAddr::V4(address) => IpAddr::V6(address.to_ipv6_mapped()),
    }
}

/// Pair-verifies with the saved record and opens a TLS-PSK CoreDevice tunnel.
pub async fn connect(udid: &str, ip: IpAddr) -> Result<Tunnel, String> {
    let record = find_record(udid).ok_or_else(|| {
        "No Wi-Fi pairing record. Connect USB and choose Set Up Wi-Fi first.".to_string()
    })?;
    let mut file = rp_file(&record)?;
    let host = hostname();
    let addr = SocketAddr::new(ip, pairing_port());

    let control_stream =
        tokio::time::timeout(Duration::from_secs(4), tokio::net::TcpStream::connect(addr))
            .await
            .map_err(|_| format!("connect {addr}: timeout"))?
            .map_err(|error| format!("connect {addr}: {error}"))?;
    let _ = control_stream.set_nodelay(true);
    let boxed: Box<dyn ReadWrite> = Box::new(control_stream);
    let mut control = RemotePairingClient::new(RpPairingSocket::new(boxed), &host);
    control
        .attempt_pair_verify()
        .await
        .map_err(|error| format!("Wi-Fi RemotePairing handshake: {error:?}"))?;
    control.validate_pairing(&mut file).await.map_err(|error| {
        format!(
            "The iPhone rejected the Wi-Fi pairing record ({error:?}). Connect USB and set up Wi-Fi again."
        )
    })?;

    let data_port = control
        .create_tcp_listener()
        .await
        .map_err(|error| format!("Wi-Fi tunnel listener: {error:?}"))?;
    let data_addr = SocketAddr::new(ip, data_port);
    let data = tokio::time::timeout(
        Duration::from_secs(4),
        tokio::net::TcpStream::connect(data_addr),
    )
    .await
    .map_err(|_| format!("connect tunnel {data_addr}: timeout"))?
    .map_err(|error| format!("connect tunnel {data_addr}: {error}"))?;
    let _ = data.set_nodelay(true);

    let tunnel = connect_tls_psk_tunnel_native(data, control.encryption_key())
        .await
        .map_err(|error| format!("TLS-PSK tunnel: {error:?}"))?;
    let info = tunnel.info.clone();
    if info.server_rsd_port == 0 {
        return Err("The Wi-Fi tunnel did not report an RSD port.".into());
    }

    let host_ip = ipv6_or_mapped(tunnel_ip(&info.client_address)?);
    let peer_ip = ipv6_or_mapped(tunnel_ip(&info.server_address)?);
    let mut adapter = Adapter::new(Box::new(tunnel.into_inner()), host_ip, peer_ip);
    adapter.set_mss((info.mtu as usize).saturating_sub(60));

    Ok(Tunnel {
        adapter: adapter.to_async_handle(),
        rsd_port: info.server_rsd_port,
        control,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_identifier_is_stable() {
        assert_eq!(
            host_identifier("ZenvyChan"),
            "25C323A2-B6C8-3641-8C3D-C99D5184F57E"
        );
        assert!(!hostname().is_empty());
    }

    #[test]
    fn record_roundtrip() {
        let dir = std::env::temp_dir().join(format!("iphone-link-test-{}", uuid::Uuid::new_v4()));
        std::env::set_var("IPHONE_LINK_PAIRING_DIR", &dir);
        let host = "iphone-link-test-host";
        let file = RpPairingFile::generate(host);
        let peer = [7u8; 16];
        let path = save_record("TEST-UDID", &peer, &file).unwrap();
        assert!(path.is_file());
        assert!(has_record("test-udid"));

        let record = find_record("test-udid").unwrap();
        assert_eq!(record.peer_alt_irk, peer);
        let reparsed = rp_file(&record).unwrap();
        assert_eq!(reparsed.private_key_bytes(), file.private_key_bytes());
        assert_eq!(reparsed.public_key_bytes(), file.public_key_bytes());

        let _ = fs::remove_dir_all(&dir);
        std::env::remove_var("IPHONE_LINK_PAIRING_DIR");
    }
}
