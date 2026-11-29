//! Device discovery, CoreDevice display streaming, and HID input.
//!
//! Everything in this module runs on a Tokio runtime owned by Backend.
//! The GTK side only receives plain events and sends plain commands.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use idevice::amfi::AmfiClient;
use idevice::core_device::{
    build_keyframe_request, build_liveness, build_screen_audio_offer, build_screen_video_offer,
    build_start_audio_parameters, build_start_video_parameters, is_rtcp, ButtonState, CallInfoBlob,
    DigitizerEdge, DigitizerEventType, DigitizerTarget, DisplayServiceClient, HevcDepacketizer,
    IndigoHidClient, ReportBlock, RtpPacket,
};
use idevice::cryptexd::{install_ddi, installed_ddi, Cryptex1Assets};
use idevice::lockdown::LockdownClient;
use idevice::mobile_image_mounter::ImageMounter;
use idevice::provider::{IdeviceProvider, UsbmuxdProvider};
use idevice::rsd::RsdHandshake;
use idevice::tcp::handle::AdapterHandle;
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection};
use idevice::{IdeviceService, RsdService};
use tokio::sync::mpsc;

use crate::ddi::{self, Kind};
use crate::wifi;

pub const APP_LABEL: &str = "iphone-link";
const DISPLAY_SERVICE: &str = "com.apple.coredevice.displayservice";
const CLIENT_SUPPORTED_FEATURES: u64 = 140;
const AUDIO_PORT: u16 = 50000;
const VIDEO_PORT: u16 = 50001;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub udid: String,
    pub name: String,
    pub model: String,
    pub product_type: String,
    pub version: String,
    pub build: String,
    pub connection: String,
    pub battery: Option<u8>,
    pub charging: bool,
    pub developer_mode: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    Start,
    Move,
    End,
}

#[derive(Clone, Debug)]
pub enum Command {
    Refresh,
    Select(String),
    StartMirror(String),
    StopMirror,
    SetupWifi(String),
    Touch { phase: TouchPhase, x: f64, y: f64 },
    Key { usage: u16, down: bool },
    Button(String),
    VideoSize(u32, u32),
}

#[derive(Clone, Debug)]
pub enum Event {
    Devices(Vec<DeviceInfo>),
    Device(DeviceInfo),
    Status(String),
    Progress(f64, String),
    Ready,
    Error(String),
    Toast(String),
    Stopped,
}

pub struct Backend {
    pub events: async_channel::Receiver<Event>,
    pub frames: async_channel::Receiver<Vec<u8>>,
    commands: mpsc::UnboundedSender<Command>,
    _runtime: tokio::runtime::Runtime,
}

impl Backend {
    pub fn new() -> Self {
        let (event_tx, event_rx) = async_channel::unbounded();
        let (frame_tx, frame_rx) = async_channel::bounded(4);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel::<Command>();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("iphone-link")
            .enable_all()
            .build()
            .expect("tokio runtime");

        let events = event_tx.clone();
        runtime.spawn(async move {
            let mut mirror: Option<MirrorHandle> = None;
            ensure_usbmuxd(&events).await;
            refresh(&events).await;

            while let Some(command) = command_rx.recv().await {
                match command {
                    Command::Refresh => {
                        ensure_usbmuxd(&events).await;
                        refresh(&events).await;
                    }
                    Command::Select(udid) => match read_device(&udid).await {
                        Ok(info) => {
                            let _ = events.send(Event::Device(info)).await;
                        }
                        Err(error) => {
                            let _ = events.send(Event::Error(error)).await;
                        }
                    },
                    Command::StartMirror(udid) => {
                        if let Some(old) = mirror.take() {
                            old.stop();
                        }
                        mirror = Some(start_mirror(udid, events.clone(), frame_tx.clone()));
                    }
                    Command::StopMirror => {
                        if let Some(old) = mirror.take() {
                            old.stop();
                        }
                    }
                    Command::SetupWifi(udid) => {
                        let _ = events
                            .send(Event::Toast(
                                "Setting up Wi-Fi. Keep the iPhone unlocked and connected by USB."
                                    .into(),
                            ))
                            .await;
                        match wifi::setup(&udid).await {
                            Ok(message) => {
                                let _ = events.send(Event::Toast(message)).await;
                                refresh(&events).await;
                            }
                            Err(error) => {
                                let _ = events.send(Event::Error(error)).await;
                            }
                        }
                    }
                    other => {
                        if let Some(handle) = mirror.as_mut() {
                            handle.send(other);
                        }
                    }
                }
            }
        });

        Self {
            events: event_rx,
            frames: frame_rx,
            commands: command_tx,
            _runtime: runtime,
        }
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

async fn refresh(events: &async_channel::Sender<Event>) {
    match list_devices().await {
        Ok(devices) => {
            let _ = events.send(Event::Devices(devices)).await;
        }
        Err(error) => {
            let _ = events.send(Event::Devices(Vec::new())).await;
            let _ = events.send(Event::Status(error)).await;
        }
    }
}

async fn mux() -> Result<UsbmuxdConnection, String> {
    let addr = UsbmuxdAddr::from_env_var().map_err(|e| format!("usbmuxd address: {e}"))?;
    tokio::time::timeout(Duration::from_secs(2), addr.connect(1))
        .await
        .map_err(|_| "usbmuxd did not respond. Is usbmuxd running?".to_string())?
        .map_err(|e| format!("usbmuxd: {e:?}"))
}

fn command_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

fn usbmuxd_socket_exists() -> bool {
    Path::new("/run/usbmuxd").exists() || Path::new("/var/run/usbmuxd").exists()
}

/// Starts the system usbmuxd service when it is not already reachable.
///
/// The service is normally started by udev when an iPhone is plugged in. When
/// it is inactive, ask systemd (through the desktop authentication agent) to
/// start it before the first device scan. A running daemon is never restarted.
async fn ensure_usbmuxd(events: &async_channel::Sender<Event>) {
    if mux().await.is_ok() {
        return;
    }

    let _ = events
        .send(Event::Status("Starting usbmuxd...".into()))
        .await;

    let systemctl =
        command_in_path("systemctl").unwrap_or_else(|| PathBuf::from("/usr/bin/systemctl"));
    let mut command = if let Some(pkexec) = command_in_path("pkexec") {
        let mut command = tokio::process::Command::new(pkexec);
        command.arg(&systemctl).arg("start").arg("usbmuxd");
        command
    } else if systemctl.is_file() {
        let mut command = tokio::process::Command::new(&systemctl);
        command.arg("start").arg("usbmuxd");
        command
    } else {
        let _ = events
            .send(Event::Error(
                "Cannot start usbmuxd: systemctl is not available.".into(),
            ))
            .await;
        return;
    };

    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = match tokio::time::timeout(Duration::from_secs(60), command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            let _ = events
                .send(Event::Error(format!("Cannot start usbmuxd: {error}")))
                .await;
            return;
        }
        Err(_) => {
            let _ = events
                .send(Event::Error(
                    "Starting usbmuxd timed out. Authenticate the system request and try again."
                        .into(),
                ))
                .await;
            return;
        }
    };

    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let message = if detail.is_empty() {
            format!("Cannot start usbmuxd ({}).", output.status)
        } else {
            format!("Cannot start usbmuxd: {detail}")
        };
        let _ = events.send(Event::Error(message)).await;
        return;
    }

    for _ in 0..30 {
        if usbmuxd_socket_exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    if mux().await.is_err() {
        let _ = events
            .send(Event::Error(
                "usbmuxd was started but did not accept connections.".into(),
            ))
            .await;
    }
}

pub async fn list_devices() -> Result<Vec<DeviceInfo>, String> {
    let mut mux = mux().await?;
    let devices = mux
        .get_devices()
        .await
        .map_err(|e| format!("cannot list devices: {e:?}"))?;

    let mut output = Vec::new();
    for device in devices {
        let connection = match device.connection_type {
            Connection::Usb => "USB",
            Connection::Network(_) => "Wi-Fi",
            _ => "Unknown",
        };
        let base = DeviceInfo {
            udid: device.udid.clone(),
            name: "iPhone".into(),
            connection: connection.into(),
            ..DeviceInfo::default()
        };
        output.push(match read_device_with(&device).await {
            Ok(info) => info,
            Err(_) => base,
        });
    }
    Ok(output)
}

async fn provider_for(udid: &str) -> Result<UsbmuxdProvider, String> {
    let mut mux = mux().await?;
    let device = mux
        .get_device(udid)
        .await
        .map_err(|e| format!("device {udid} not found: {e:?}"))?;
    let addr = UsbmuxdAddr::from_env_var().map_err(|e| format!("usbmuxd address: {e}"))?;
    Ok(device.to_provider(addr, APP_LABEL))
}

async fn device_for(udid: &str) -> Result<idevice::usbmuxd::UsbmuxdDevice, String> {
    let mut mux = mux().await?;
    mux.get_device(udid)
        .await
        .map_err(|e| format!("device {udid} not found: {e:?}"))
}

async fn read_device(udid: &str) -> Result<DeviceInfo, String> {
    let device = device_for(udid).await?;
    read_device_with(&device).await
}

async fn read_device_with(device: &idevice::usbmuxd::UsbmuxdDevice) -> Result<DeviceInfo, String> {
    let addr = UsbmuxdAddr::from_env_var().map_err(|e| format!("usbmuxd address: {e}"))?;
    let provider = device.to_provider(addr, APP_LABEL);
    let connection = match device.connection_type {
        Connection::Usb => "USB",
        Connection::Network(_) => "Wi-Fi",
        _ => "Unknown",
    };
    read_info(&provider, &device.udid, connection).await
}

async fn read_info(
    provider: &UsbmuxdProvider,
    udid: &str,
    connection: &str,
) -> Result<DeviceInfo, String> {
    let mut lockdown =
        tokio::time::timeout(Duration::from_secs(8), LockdownClient::connect(provider))
            .await
            .map_err(|_| "iPhone did not answer. Unlock it and trust this computer.".to_string())?
            .map_err(|e| format!("lockdown: {e:?}"))?;

    if let Ok(pairing) = provider.get_pairing_file().await {
        let _ = lockdown.start_session(&pairing).await;
    }

    let name = value_string(&mut lockdown, "DeviceName", None).await;
    let product_type = value_string(&mut lockdown, "ProductType", None).await;
    let version = value_string(&mut lockdown, "ProductVersion", None).await;
    let build = value_string(&mut lockdown, "BuildVersion", None).await;
    let battery = value_uint(
        &mut lockdown,
        "BatteryCurrentCapacity",
        Some("com.apple.mobile.battery"),
    )
    .await
    .map(|value| value.min(100) as u8);
    let charging = value_bool(
        &mut lockdown,
        "BatteryIsCharging",
        Some("com.apple.mobile.battery"),
    )
    .await
    .unwrap_or(false);
    let developer_mode = value_bool(&mut lockdown, "DeveloperModeStatus", None).await;

    Ok(DeviceInfo {
        udid: udid.into(),
        name: if name.is_empty() {
            "iPhone".into()
        } else {
            name
        },
        model: friendly_model(&product_type).to_string(),
        product_type,
        version,
        build,
        connection: connection.into(),
        battery,
        charging,
        developer_mode,
    })
}

async fn value_string(lockdown: &mut LockdownClient, key: &str, domain: Option<&str>) -> String {
    lockdown
        .get_value(Some(key), domain)
        .await
        .ok()
        .and_then(|value| value.as_string().map(str::to_owned))
        .unwrap_or_default()
}

async fn value_uint(lockdown: &mut LockdownClient, key: &str, domain: Option<&str>) -> Option<u64> {
    lockdown
        .get_value(Some(key), domain)
        .await
        .ok()
        .and_then(|value| value.as_unsigned_integer())
}

async fn value_bool(
    lockdown: &mut LockdownClient,
    key: &str,
    domain: Option<&str>,
) -> Option<bool> {
    lockdown
        .get_value(Some(key), domain)
        .await
        .ok()
        .and_then(|value| value.as_boolean())
}

fn friendly_model(product_type: &str) -> &str {
    match product_type {
        "iPhone10,3" | "iPhone10,6" => "iPhone X",
        "iPhone11,2" => "iPhone XS",
        "iPhone11,4" | "iPhone11,6" => "iPhone XS Max",
        "iPhone11,8" => "iPhone XR",
        "iPhone12,1" => "iPhone 11",
        "iPhone12,3" => "iPhone 11 Pro",
        "iPhone12,5" => "iPhone 11 Pro Max",
        "iPhone12,8" => "iPhone SE (2nd gen)",
        "iPhone13,1" => "iPhone 12 mini",
        "iPhone13,2" => "iPhone 12",
        "iPhone13,3" => "iPhone 12 Pro",
        "iPhone13,4" => "iPhone 12 Pro Max",
        "iPhone14,2" => "iPhone 13 Pro",
        "iPhone14,3" => "iPhone 13 Pro Max",
        "iPhone14,4" => "iPhone 13 mini",
        "iPhone14,5" => "iPhone 13",
        "iPhone14,6" => "iPhone SE (3rd gen)",
        "iPhone14,7" => "iPhone 14",
        "iPhone14,8" => "iPhone 14 Plus",
        "iPhone15,2" => "iPhone 14 Pro",
        "iPhone15,3" => "iPhone 14 Pro Max",
        "iPhone15,4" => "iPhone 15",
        "iPhone15,5" => "iPhone 15 Plus",
        "iPhone16,1" => "iPhone 15 Pro",
        "iPhone16,2" => "iPhone 15 Pro Max",
        "iPhone17,1" => "iPhone 16 Pro",
        "iPhone17,2" => "iPhone 16 Pro Max",
        "iPhone17,3" => "iPhone 16",
        "iPhone17,4" => "iPhone 16 Plus",
        "iPhone17,5" => "iPhone 16e",
        "iPhone18,1" => "iPhone 17 Pro",
        "iPhone18,2" => "iPhone 17 Pro Max",
        "iPhone18,3" => "iPhone 17",
        "iPhone18,4" => "iPhone 17 Air",
        _ => "",
    }
}

struct MirrorHandle {
    commands: mpsc::UnboundedSender<Command>,
    stop: Arc<AtomicBool>,
}

impl MirrorHandle {
    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn start_mirror(
    udid: String,
    events: async_channel::Sender<Event>,
    frames: async_channel::Sender<Vec<u8>>,
) -> MirrorHandle {
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let stop = Arc::new(AtomicBool::new(false));
    let handle = MirrorHandle {
        commands: command_tx,
        stop: stop.clone(),
    };

    let stop_events = stop.clone();
    std::thread::Builder::new()
        .name("iphone-link-mirror".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("mirror runtime");
            runtime.block_on(async move {
                let result = mirror_session(&udid, &events, &frames, command_rx, stop).await;
                if stop_events.load(Ordering::Relaxed) {
                    return;
                }
                match result {
                    Ok(()) => {
                        let _ = events.send(Event::Stopped).await;
                    }
                    Err(error) => {
                        let _ = events.send(Event::Error(error)).await;
                        let _ = events.send(Event::Stopped).await;
                    }
                }
            });
        })
        .expect("mirror thread");
    handle
}

async fn connect_display(
    adapter: &mut AdapterHandle,
    rsd: &RsdHandshake,
) -> Result<DisplayServiceClient<Box<dyn idevice::ReadWrite>>, String> {
    let port = rsd
        .services
        .get(DISPLAY_SERVICE)
        .map(|service| service.port)
        .ok_or_else(|| "the display service is not available".to_string())?;
    let stream = adapter
        .connect(port)
        .await
        .map_err(|e| format!("display service: {e:?}"))?;
    <DisplayServiceClient<Box<dyn idevice::ReadWrite>>>::from_stream(Box::new(stream))
        .await
        .map_err(|e| format!("display service: {e:?}"))
}

async fn connect_hid(
    adapter: &mut AdapterHandle,
    rsd: &RsdHandshake,
) -> Result<IndigoHidClient<Box<dyn idevice::ReadWrite>>, String> {
    let port = rsd
        .services
        .get("com.apple.coredevice.hid.indigo")
        .map(|service| service.port)
        .ok_or_else(|| "the input service is not available".to_string())?;
    let stream = adapter
        .connect(port)
        .await
        .map_err(|e| format!("input service: {e:?}"))?;
    <IndigoHidClient<Box<dyn idevice::ReadWrite>>>::from_stream(Box::new(stream))
        .await
        .map_err(|e| format!("input service: {e:?}"))
}

struct Session {
    adapter: AdapterHandle,
    rsd: RsdHandshake,
    _wifi_control: Option<wifi::Control>,
}

async fn open_session(
    udid: &str,
    version: &str,
    events: &async_channel::Sender<Event>,
) -> Result<Session, String> {
    let device = device_for(udid).await?;
    let provider = provider_for(udid).await?;
    let (mut adapter, rsd_port, wifi_control) = match device.connection_type {
        Connection::Network(ip) => {
            let _ = events
                .send(Event::Status(
                    "Connecting to the iPhone over Wi-Fi...".into(),
                ))
                .await;
            let tunnel = wifi::connect(udid, ip).await?;
            (tunnel.adapter, tunnel.rsd_port, Some(tunnel.control))
        }
        _ => {
            let proxy = idevice::core_device_proxy::CoreDeviceProxy::connect(&provider)
                .await
                .map_err(|e| format!("CoreDeviceProxy: {e:?}. iOS 17.4 or newer is required."))?;
            let rsd_port = proxy.tunnel_info().server_rsd_port;
            let adapter = proxy
                .create_software_tunnel()
                .map_err(|e| format!("software tunnel: {e:?}"))?
                .to_async_handle();
            (adapter, rsd_port, None)
        }
    };
    let stream = adapter
        .connect(rsd_port)
        .await
        .map_err(|e| format!("RSD connect: {e:?}"))?;
    let mut rsd = RsdHandshake::new(stream)
        .await
        .map_err(|e| format!("RSD handshake: {e:?}"))?;

    if !rsd.services.contains_key(DISPLAY_SERVICE) {
        let _ = events
            .send(Event::Status(
                "Preparing the iPhone for screen sharing...".into(),
            ))
            .await;
        ensure_ddi(version, &provider, &mut adapter, &mut rsd, events).await?;

        let mut last_error = String::new();
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            match adapter.connect(rsd_port).await {
                Ok(stream) => match RsdHandshake::new(stream).await {
                    Ok(next) => {
                        rsd = next;
                        if rsd.services.contains_key(DISPLAY_SERVICE) {
                            break;
                        }
                        last_error = "display service is not available after mounting".into();
                    }
                    Err(error) => last_error = format!("RSD handshake: {error:?}"),
                },
                Err(error) => last_error = format!("RSD reconnect: {error:?}"),
            }
        }
        if !rsd.services.contains_key(DISPLAY_SERVICE) {
            return Err(format!(
                "The iPhone did not enable screen sharing. {}",
                if last_error.is_empty() {
                    "Make sure Developer Mode is on and the screen is unlocked."
                } else {
                    last_error.as_str()
                }
            ));
        }
    }

    Ok(Session {
        adapter,
        rsd,
        _wifi_control: wifi_control,
    })
}

async fn ensure_ddi(
    version: &str,
    provider: &UsbmuxdProvider,
    adapter: &mut AdapterHandle,
    rsd: &mut RsdHandshake,
    events: &async_channel::Sender<Event>,
) -> Result<(), String> {
    let kind = match Kind::for_version(version) {
        Some(kind) => kind,
        None => {
            return Err(format!(
                "iOS {version} is not supported for mirroring. iPhone Link uses the iOS 17+ developer display service."
            ))
        }
    };

    if check_developer_mode(provider).await == Some(false) {
        return Err(
            "Developer Mode is off. Open Settings, Privacy & Security, Developer Mode, turn it on, then restart the iPhone."
                .into(),
        );
    }

    if kind == Kind::Cryptex
        && tokio::time::timeout(Duration::from_secs(6), installed_ddi(adapter, rsd))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
            .is_some()
    {
        return Ok(());
    }

    let _ = events
        .send(Event::Status("Downloading the developer image...".into()))
        .await;
    let event_sender = events.clone();
    let dir = tokio::task::spawn_blocking(move || {
        ddi::ensure_downloaded(kind, |pct, message| {
            let _ = event_sender.try_send(Event::Progress(pct as f64 / 100.0, message.to_string()));
        })
    })
    .await
    .map_err(|e| format!("developer image task: {e}"))??;

    let files = ddi::read(kind, Path::new(&dir))
        .map_err(|e| format!("cannot read developer image: {e}"))?;
    let _ = events
        .send(Event::Status("Mounting the developer image...".into()))
        .await;

    match kind {
        Kind::Cryptex => {
            let manifest: plist::Dictionary = plist::from_bytes(&files.build_manifest)
                .map_err(|e| format!("BuildManifest.plist: {e}"))?;
            let identity = idevice::tss::select_cryptex_build_identity(&manifest)
                .map_err(|e| format!("build identity: {e:?}"))?
                .clone();
            let assets = Cryptex1Assets::from_parts(
                files.image,
                files.trustcache,
                files.cryptex_info,
                files.root_hash,
                identity,
            );
            tokio::time::timeout(Duration::from_secs(60), install_ddi(adapter, rsd, &assets))
                .await
                .map_err(|_| {
                    "Timed out mounting the developer image. Unlock the iPhone and retry."
                        .to_string()
                })?
                .map_err(|e| format!("Cannot mount the developer image: {e:?}"))?;
        }
        Kind::Personalized => {
            let ecid = read_ecid(provider).await?;
            tokio::time::timeout(Duration::from_secs(60), async {
                let mut mounter = ImageMounter::connect(provider)
                    .await
                    .map_err(|e| format!("image mounter: {e:?}"))?;
                mounter
                    .mount_personalized(
                        provider,
                        files.image,
                        files.trustcache,
                        &files.build_manifest,
                        None,
                        ecid,
                    )
                    .await
                    .map_err(|e| format!("mount: {e:?}"))
            })
            .await
            .map_err(|_| "Timed out mounting the developer image.".to_string())??;
        }
    }
    Ok(())
}

async fn check_developer_mode(provider: &UsbmuxdProvider) -> Option<bool> {
    let mut amfi = AmfiClient::connect(provider).await.ok()?;
    amfi.get_developer_mode_status().await.ok()
}

async fn read_ecid(provider: &UsbmuxdProvider) -> Result<u64, String> {
    let mut lockdown = LockdownClient::connect(provider)
        .await
        .map_err(|e| format!("lockdown: {e:?}"))?;
    if let Ok(pairing) = provider.get_pairing_file().await {
        let _ = lockdown.start_session(&pairing).await;
    }
    lockdown
        .get_value(Some("UniqueChipID"), None)
        .await
        .ok()
        .and_then(|value| value.as_unsigned_integer())
        .ok_or_else(|| "cannot read the chip ID from this iPhone".to_string())
}

#[derive(Clone, Copy)]
struct StreamTarget {
    ours: u32,
    theirs: u32,
    port: u16,
}

fn stream_target(answer: &plist::Value) -> Option<StreamTarget> {
    fn find<'a>(value: &'a plist::Value, key: &str) -> Option<&'a plist::Value> {
        match value {
            plist::Value::Dictionary(dict) => dict
                .get(key)
                .or_else(|| dict.values().find_map(|v| find(v, key))),
            plist::Value::Array(array) => array.iter().find_map(|v| find(v, key)),
            _ => None,
        }
    }
    let config = find(answer, "streamConfig")?;
    let number = |key: &str| {
        let value = find(config, key)?;
        value
            .as_unsigned_integer()
            .or_else(|| value.as_signed_integer().map(|v| v as u64))
    };
    Some(StreamTarget {
        ours: number("RemoteSSRC")? as u32,
        theirs: number("LocalSSRC")? as u32,
        port: number("SourcePort")? as u16,
    })
}

fn extend_seq(highest: u32, seq: u16) -> u32 {
    if highest == 0 {
        return u32::from(seq);
    }
    let mut cycles = highest >> 16;
    let last = (highest & 0xFFFF) as u16;
    if seq < last && last - seq > 0x8000 {
        cycles = cycles.wrapping_add(1);
    }
    let ext = (cycles << 16) | u32::from(seq);
    if ext.wrapping_sub(highest) < 0x8000_0000 {
        ext
    } else {
        highest
    }
}

fn short_error(error: &str) -> String {
    if error.contains("Developer Mode") || error.contains("9022") {
        return "Developer Mode is off, or the iPhone is in a call.".into();
    }
    error.chars().take(240).collect()
}

async fn mirror_session(
    udid: &str,
    events: &async_channel::Sender<Event>,
    frames: &async_channel::Sender<Vec<u8>>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let info = read_device(udid).await.unwrap_or_default();
    if info.developer_mode == Some(false) {
        return Err(
            "Developer Mode is off. Open Settings, Privacy & Security, Developer Mode, turn it on, then restart the iPhone."
                .into(),
        );
    }

    let _ = events
        .send(Event::Status("Connecting to the iPhone...".into()))
        .await;
    let mut session = open_session(udid, &info.version, events).await?;

    let _ = events
        .send(Event::Status("Starting the display stream...".into()))
        .await;
    let mut display = connect_display(&mut session.adapter, &session.rsd).await?;

    let audio_udp = session
        .adapter
        .bind_udp(0)
        .await
        .map_err(|e| format!("audio socket: {e:?}"))?;
    let video_udp = session
        .adapter
        .bind_udp(0)
        .await
        .map_err(|e| format!("video socket: {e:?}"))?;
    let host = session.adapter.host_ip().to_string();
    let peer = session.adapter.peer_ip().to_string();
    let call_info = CallInfoBlob::default();
    let session_id = uuid::Uuid::new_v4();
    let call_id = session_id.to_string().to_uppercase();

    let audio_offer = build_screen_audio_offer(&call_id, &call_info)
        .map_err(|e| format!("audio offer: {e:?}"))?;
    let audio_answer = display
        .start_media_stream(build_start_audio_parameters(
            &host,
            audio_udp.local_port(),
            &peer,
            AUDIO_PORT,
            audio_offer,
            CLIENT_SUPPORTED_FEATURES,
            session_id,
        ))
        .await;
    let audio_target = audio_answer.as_ref().ok().and_then(stream_target);

    let video_ssrc = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        & 0xFFFF_FFFF) as u32;
    let video_offer = build_screen_video_offer(&call_id, &call_info, video_ssrc)
        .map_err(|e| format!("video offer: {e:?}"))?;
    let video_answer = display
        .start_media_stream(build_start_video_parameters(
            &host,
            video_udp.local_port(),
            &peer,
            VIDEO_PORT,
            video_offer,
            CLIENT_SUPPORTED_FEATURES,
            1,
            session_id,
        ))
        .await
        .map_err(|e| short_error(&format!("start video: {e:?}")))?;
    let video_target = stream_target(&video_answer);

    let mut hid = connect_hid(&mut session.adapter, &session.rsd).await?;

    let _ = events.send(Event::Ready).await;

    let audio_task = {
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut highest = 0u32;
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        if let Some(target) = audio_target {
                            let block = ReportBlock {
                                source_ssrc: target.theirs,
                                highest_seq: highest,
                                ..ReportBlock::default()
                            };
                            let report = build_liveness(target.ours, APP_LABEL, &[block]);
                            let _ = audio_udp.send_to(target.port, report).await;
                        }
                    }
                    datagram = audio_udp.recv() => {
                        let Ok(datagram) = datagram else { break };
                        if is_rtcp(&datagram.data) { continue; }
                        if let Some(packet) = RtpPacket::parse(&datagram.data) {
                            highest = extend_seq(highest, packet.sequence_number);
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {
                        if stop.load(Ordering::Relaxed) { break; }
                    }
                }
            }
        })
    };

    let mut depacketizer = HevcDepacketizer::new();
    let mut highest_seq = 0u32;
    let mut rtcp_tick = tokio::time::interval(Duration::from_secs(1));
    let mut keyframe_tick = tokio::time::interval(Duration::from_millis(700));
    let mut video_size = (0u32, 0u32);
    let mut fir_seq = 0u8;
    let mut requested_keyframe = false;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                match command {
                    Command::Touch { phase, x, y } => {
                        let width = if video_size.0 > 0 { video_size.0 } else { 1179 };
                        let height = if video_size.1 > 0 { video_size.1 } else { 2556 };
                        let event = match phase {
                            TouchPhase::Start => DigitizerEventType::Start,
                            TouchPhase::Move => DigitizerEventType::Position,
                            TouchPhase::End => DigitizerEventType::End,
                        };
                        let point = (
                            x.clamp(0.0, 1.0) * width as f64,
                            y.clamp(0.0, 1.0) * height as f64,
                        );
                        let _ = hid
                            .send_digitizer(
                                point,
                                None,
                                event,
                                DigitizerEdge::None,
                                DigitizerTarget::MainScreen,
                            )
                            .await;
                    }
                    Command::Key { usage, down } => {
                        let state = if down { ButtonState::Down } else { ButtonState::Up };
                        let _ = hid.send_keyboard(usage as u64, state).await;
                    }
                    Command::Button(name) => {
                        let (page, code, hold) = match name.as_str() {
                            "home" => (0x0C, 0x0040, 50),
                            "lock" => (0x0C, 0x0030, 500),
                            "volume-up" => (0x0C, 0x00E9, 30),
                            "volume-down" => (0x0C, 0x00EA, 30),
                            "mute" => (0x0C, 0x00E2, 50),
                            "siri" => (0x0C, 0x00CF, 1000),
                            _ => continue,
                        };
                        let _ = hid.send_button(page, code, ButtonState::Down).await;
                        tokio::time::sleep(Duration::from_millis(hold)).await;
                        let _ = hid.send_button(page, code, ButtonState::Up).await;
                    }
                    Command::VideoSize(width, height) => {
                        video_size = (width, height);
                    }
                    Command::StopMirror => break,
                    _ => {}
                }
            }
            datagram = video_udp.recv() => {
                let Ok(datagram) = datagram else { break };
                if is_rtcp(&datagram.data) { continue; }
                let Some(packet) = RtpPacket::parse(&datagram.data) else { continue };
                highest_seq = extend_seq(highest_seq, packet.sequence_number);
                depacketizer.push(packet.sequence_number, packet.timestamp, packet.payload);
                let output = depacketizer.take_output();
                if !output.is_empty() {
                    if depacketizer.has_parameter_sets() {
                        requested_keyframe = true;
                    }
                    let _ = frames.try_send(output);
                }
            }
            _ = rtcp_tick.tick() => {
                if let Some(target) = video_target {
                    let block = ReportBlock {
                        source_ssrc: target.theirs,
                        highest_seq,
                        ..ReportBlock::default()
                    };
                    let report = build_liveness(target.ours, APP_LABEL, &[block]);
                    let _ = video_udp.send_to(target.port, report).await;
                }
            }
            _ = keyframe_tick.tick() => {
                if !requested_keyframe {
                    if let Some(target) = video_target {
                        let block = ReportBlock {
                            source_ssrc: target.theirs,
                            highest_seq,
                            ..ReportBlock::default()
                        };
                        fir_seq = fir_seq.wrapping_add(1);
                        let request = build_keyframe_request(
                            target.ours,
                            APP_LABEL,
                            target.theirs,
                            &[block],
                            fir_seq,
                        );
                        let _ = video_udp.send_to(target.port, request).await;
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }

    audio_task.abort();
    let _ = tokio::time::timeout(Duration::from_secs(3), display.stop_media_stream()).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::extend_seq;

    #[test]
    fn sequence_starts_from_first_packet() {
        assert_eq!(extend_seq(0, 42), 42);
        assert_eq!(extend_seq(42, 43), 43);
    }

    #[test]
    fn sequence_unwraps_at_16_bits() {
        assert_eq!(extend_seq(65_535, 0), 65_536);
        assert_eq!(extend_seq(65_536, 1), 65_537);
    }

    #[test]
    fn sequence_ignores_stale_packets() {
        assert_eq!(extend_seq(100, 90), 100);
    }
}
