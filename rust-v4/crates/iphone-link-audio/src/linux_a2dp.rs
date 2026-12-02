use gstreamer as gst;
use gstreamer::prelude::*;
use serde_json::Value;
use std::io::Read;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const SOURCE_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const LOOPBACK_STARTUP_WAIT: Duration = Duration::from_millis(250);
const A2DP_SOURCE_UUID: &str = "0000110a-0000-1000-8000-00805f9b34fb";

pub enum A2dpLoopback {
    Process(Child),
    GStreamer(gst::Pipeline),
}

impl A2dpLoopback {
    pub fn check_running(&mut self) -> Result<Option<String>, String> {
        match self {
            Self::Process(child) => match child.try_wait() {
                Ok(Some(status)) => {
                    let detail = child_stderr(child);
                    Ok(Some(format!(
                        "PipeWire audio loopback stopped unexpectedly ({status}): {}",
                        if detail.is_empty() {
                            "no error details provided".to_string()
                        } else {
                            detail
                        }
                    )))
                }
                Ok(None) => Ok(None),
                Err(error) => Err(format!("Could not inspect the PipeWire audio loopback: {error}")),
            },
            Self::GStreamer(pipeline) => {
                if let Some(bus) = pipeline.bus() {
                    if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]) {
                        return match msg.view() {
                            gst::MessageView::Error(err) => Ok(Some(format!(
                                "GStreamer Bluetooth audio loopback failed: {} ({:?})",
                                err.error(),
                                err.debug()
                            ))),
                            gst::MessageView::Eos(_) => {
                                Ok(Some("Bluetooth audio source stream ended.".to_string()))
                            }
                            _ => Ok(None),
                        };
                    }
                }
                Ok(None)
            }
        }
    }

    pub fn stop(&mut self) {
        match self {
            Self::Process(child) => stop_child(child),
            Self::GStreamer(pipeline) => {
                let _ = pipeline.set_state(gst::State::Null);
            }
        }
    }
}

/// Disconnects an active BlueZ Bluetooth audio session for `bluetooth_address`.
pub fn disconnect(bluetooth_address: &str) -> Result<(), String> {
    let address = normalize_bluetooth_address(bluetooth_address)
        .ok_or_else(|| "The active iPhone session has no valid Bluetooth address.".to_string())?;
    disconnect_bluetooth_profile(&address)
}

fn find_bluez_device_object_path(address: &str) -> String {
    let dev_suffix = format!("dev_{}", address.replace(':', "_"));
    let mut adapters: Vec<String> = std::fs::read_dir("/sys/class/bluetooth")
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.starts_with("hci"))
        .collect();
    adapters.sort();
    if adapters.len() > 1 {
        for hci in &adapters {
            let candidate = format!("/org/bluez/{hci}/{dev_suffix}");
            if Command::new("gdbus")
                .args([
                    "call",
                    "--system",
                    "--dest",
                    "org.bluez",
                    "--object-path",
                    &candidate,
                    "--method",
                    "org.freedesktop.DBus.Properties.Get",
                    "org.bluez.Device1",
                    "Address",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
            {
                return candidate;
            }
        }
    }
    let hci = adapters.first().map(String::as_str).unwrap_or("hci0");
    format!("/org/bluez/{hci}/{dev_suffix}")
}

/// Parses `bluetoothctl devices` output lines (`Device AA:BB:CC:DD:EE:FF Name`) into `(MAC, Name)`.
pub fn parse_bluetoothctl_devices(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("Device ")?;
            let (mac_raw, name_raw) = rest.split_once(char::is_whitespace)?;
            let mac = normalize_bluetooth_address(mac_raw)?;
            let name = name_raw.trim().to_string();
            if name.is_empty() {
                None
            } else {
                Some((mac, name))
            }
        })
        .collect()
}

/// Resolves the best paired BlueZ MAC matching `preferred_name` when `preferred_bt_mac` is absent.
pub fn match_paired_bluetooth_address(
    devices: &[(String, String)],
    preferred_name: Option<&str>,
) -> Option<String> {
    let pref = preferred_name
        .map(super::normalize_bt_friendly_name)
        .filter(|s| !s.is_empty());
    if let Some(ref target) = pref {
        if let Some((mac, _)) = devices
            .iter()
            .find(|(_, name)| super::normalize_bt_friendly_name(name) == *target)
        {
            return Some(mac.clone());
        }
        if target.len() >= 3 {
            if let Some((mac, _)) = devices.iter().find(|(_, name)| {
                let norm = super::normalize_bt_friendly_name(name);
                !norm.is_empty() && (norm.contains(target.as_str()) || target.contains(norm.as_str()))
            }) {
                return Some(mac.clone());
            }
        }
    }
    if devices.len() == 1 {
        let low = devices[0].1.to_ascii_lowercase();
        if low.contains("iphone") || low.contains("ipad") {
            return Some(devices[0].0.clone());
        }
    }
    None
}

/// Resolves an iPhone Bluetooth MAC from `preferred_bt_mac` or paired BlueZ devices by name.
pub fn resolve_bluetooth_address(
    preferred_bt_mac: Option<&str>,
    preferred_name: Option<&str>,
) -> Option<String> {
    if let Some(mac) = preferred_bt_mac.and_then(normalize_bluetooth_address) {
        return Some(mac);
    }
    for args in [&["devices", "Paired"][..], &["devices"][..]] {
        if let Ok(out) = Command::new("bluetoothctl").args(args).output() {
            if out.status.success() {
                let devices = parse_bluetoothctl_devices(&String::from_utf8_lossy(&out.stdout));
                if let Some(mac) = match_paired_bluetooth_address(&devices, preferred_name) {
                    return Some(mac);
                }
            }
        }
    }
    None
}

fn disconnect_bluetooth_profile(address: &str) -> Result<(), String> {
    if let Ok(output) = Command::new("bluetoothctl")
        .args(["--timeout", "4", "disconnect", address])
        .output()
    {
        if output.status.success() {
            return Ok(());
        }
        let detail = command_detail(&output);
        if detail.to_ascii_lowercase().contains("not connected") {
            return Ok(());
        }
    }

    let dev_path = find_bluez_device_object_path(address);
    if let Ok(output) = Command::new("gdbus")
        .args([
            "call",
            "--system",
            "--dest",
            "org.bluez",
            "--object-path",
            &dev_path,
            "--method",
            "org.bluez.Device1.Disconnect",
        ])
        .output()
    {
        if output.status.success() {
            return Ok(());
        }
    }
    Ok(())
}

fn try_connect_a2dp_profile_gdbus(address: &str, stop: &AtomicBool) -> Result<(bool, String), String> {
    let dev_path = find_bluez_device_object_path(address);
    let gdbus = Command::new("gdbus")
        .args([
            "call",
            "--system",
            "--dest",
            "org.bluez",
            "--object-path",
            &dev_path,
            "--method",
            "org.bluez.Device1.ConnectProfile",
            A2DP_SOURCE_UUID,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("Could not launch gdbus for BlueZ ConnectProfile: {error}"))?;
    let output = wait_for_command(gdbus, CONNECT_TIMEOUT, stop)?;
    let detail = command_detail(&output);
    let already = detail.to_ascii_lowercase().contains("alreadyconnected");
    Ok((output.status.success() || already, detail))
}

pub fn start(
    bluetooth_address: &str,
    stop: &AtomicBool,
) -> Result<(A2dpLoopback, String), String> {
    let address = normalize_bluetooth_address(bluetooth_address)
        .ok_or_else(|| "The active iPhone session has no valid Bluetooth address.".to_string())?;

    // Fast path: if PipeWire already exposes an A2DP Audio/Source for this iPhone, bind immediately.
    let (connect_ok, connect_detail) = if find_any_a2dp_source(&address)?.is_some() {
        (true, "Bluetooth audio source already active.".to_string())
    } else {
        connect_bluetooth_profile(&address, stop)?
    };

    let started = Instant::now();
    let source_deadline = started + SOURCE_WAIT_TIMEOUT;
    let mut profile_nudged = false;
    let source = loop {
        if stop.load(Ordering::SeqCst) {
            return Err("Bluetooth audio connection was cancelled.".to_string());
        }
        if let Some(source) = find_any_a2dp_source(&address)? {
            break source;
        }
        if !profile_nudged && started.elapsed() >= Duration::from_secs(4) {
            profile_nudged = true;
            let _ = try_connect_a2dp_profile_gdbus(&address, stop);
        }
        if Instant::now() >= source_deadline {
            return Err(if connect_ok {
                format!(
                    "Bluetooth connected, but PipeWire did not expose an A2DP audio source for the iPhone. \
                     Start audio playback on the iPhone and retry. {connect_detail}"
                )
            } else {
                format!("Could not connect the iPhone's Bluetooth audio profile. {connect_detail}")
            });
        }
        thread::sleep(Duration::from_millis(300));
    };

    match start_pw_loopback(&source) {
        Ok(child) => Ok((A2dpLoopback::Process(child), source)),
        Err(pw_err) => {
            if let Ok(pipeline) = start_gst_loopback(&source) {
                Ok((A2dpLoopback::GStreamer(pipeline), source))
            } else {
                Err(pw_err)
            }
        }
    }
}

fn connect_bluetooth_profile(address: &str, stop: &AtomicBool) -> Result<(bool, String), String> {
    // Prefer direct A2DP Source ConnectProfile first so unrelated PAN/PBAP/MAP profiles cannot fail connect.
    let last_detail = match try_connect_a2dp_profile_gdbus(address, stop) {
        Ok((true, detail)) => return Ok((true, detail)),
        Ok((false, detail)) => detail,
        Err(err) => err,
    };

    if let Ok(child) = Command::new("bluetoothctl")
        .arg("--timeout")
        .arg(CONNECT_TIMEOUT.as_secs().to_string())
        .arg("connect")
        .arg(address)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        let output = wait_for_command(child, CONNECT_TIMEOUT, stop)?;
        let detail = command_detail(&output);
        let low = detail.to_ascii_lowercase();
        let ok = output.status.success() || low.contains("connection successful");
        return Ok((ok, if detail.is_empty() { last_detail } else { detail }));
    }

    if !last_detail.is_empty() {
        return Ok((false, last_detail));
    }
    Err("Neither gdbus nor bluetoothctl is available to connect Bluetooth audio.".to_string())
}

fn start_pw_loopback(source: &str) -> Result<Child, String> {
    let mut loopback = Command::new("pw-loopback")
        .arg("--capture")
        .arg(source)
        .arg("--playback")
        .arg("@DEFAULT_SINK@")
        .arg("--name")
        .arg("iphone-link-a2dp")
        .arg("--capture-props")
        .arg(r#"{"media.role":"Music"}"#)
        .arg("--playback-props")
        .arg(r#"{"media.role":"Music","node.description":"iPhone Link Bluetooth audio"}"#)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("Could not start the PipeWire audio loopback: {error}"))?;

    thread::sleep(LOOPBACK_STARTUP_WAIT);
    if let Some(status) = loopback
        .try_wait()
        .map_err(|error| format!("Could not inspect the PipeWire audio loopback: {error}"))?
    {
        let output = loopback
            .wait_with_output()
            .map_err(|error| format!("Could not read the PipeWire loopback error: {error}"))?;
        return Err(format!(
            "PipeWire loopback exited with {status}: {}",
            command_detail(&output)
        ));
    }
    Ok(loopback)
}

fn start_gst_loopback(source: &str) -> Result<gst::Pipeline, String> {
    gst::init().map_err(|e| format!("Could not initialize GStreamer for Bluetooth audio: {e}"))?;
    let candidates = [
        format!(
            "pipewiresrc target-object={source} ! audioconvert ! audioresample ! autoaudiosink sync=false"
        ),
        format!(
            "pulsesrc device={source} ! audioconvert ! audioresample ! autoaudiosink sync=false"
        ),
    ];
    let mut last_err = String::from("No GStreamer Bluetooth audio source plugin available");
    for desc in candidates {
        match gst::parse::launch(&desc) {
            Ok(elem) => {
                if let Ok(pipeline) = elem.downcast::<gst::Pipeline>() {
                    if pipeline.set_state(gst::State::Playing).is_ok() {
                        return Ok(pipeline);
                    }
                    let _ = pipeline.set_state(gst::State::Null);
                }
            }
            Err(err) => last_err = err.to_string(),
        }
    }
    Err(last_err)
}

fn find_any_a2dp_source(address: &str) -> Result<Option<String>, String> {
    if let Ok(dump) = read_pipewire_dump() {
        return find_a2dp_source(&dump, address);
    }
    find_a2dp_source_via_gst(address)
}

fn find_a2dp_source_via_gst(bluetooth_address: &str) -> Result<Option<String>, String> {
    if gst::init().is_err() {
        return Ok(None);
    }
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(Some("Audio/Source"), None);
    if monitor.start().is_err() {
        return Ok(None);
    }
    let target = super::normalize_bt_mac(bluetooth_address);
    let mut matched = None;
    for device in monitor.devices() {
        if let Some(props) = device.properties() {
            let mut hay = device.display_name().to_string();
            for key in ["node.name", "device.name", "api.bluez5.address", "bluez5.address"] {
                if let Ok(val) = props.get::<String>(key) {
                    hay.push(' ');
                    hay.push_str(&val);
                }
            }
            if super::normalize_bt_mac(&hay).contains(&target) {
                matched = props
                    .get::<String>("node.name")
                    .ok()
                    .or_else(|| Some(device.display_name().to_string()));
                break;
            }
        }
    }
    monitor.stop();
    Ok(matched)
}

pub fn source_is_available(bluetooth_address: &str) -> Result<bool, String> {
    let address = normalize_bluetooth_address(bluetooth_address)
        .ok_or_else(|| "Invalid iPhone Bluetooth address.".to_string())?;
    Ok(find_any_a2dp_source(&address)?.is_some())
}

pub fn pair_and_trust(bluetooth_address: &str) -> Result<String, String> {
    let address = normalize_bluetooth_address(bluetooth_address)
        .ok_or_else(|| "Invalid iPhone Bluetooth address.".to_string())?;

    if let Ok(pair_out) = Command::new("bluetoothctl")
        .args(["--timeout", "12", "pair", &address])
        .output()
    {
        let _ = Command::new("bluetoothctl")
            .args(["trust", &address])
            .output();
        let conn_out = Command::new("bluetoothctl")
            .args(["--timeout", "10", "connect", &address])
            .output()
            .ok();
        let pair_detail = command_detail(&pair_out);
        let pair_already = pair_detail.to_ascii_lowercase().contains("alreadyexists");
        let conn_ok = conn_out.as_ref().is_some_and(|o| o.status.success());
        if pair_out.status.success() || pair_already || conn_ok {
            return Ok(format!(
                "Bluetooth paired & trusted ({address}). Accept the pairing prompt on iPhone if shown."
            ));
        }
        return Err(format!("Bluetooth pairing failed ({address}): {pair_detail}"));
    }

    let dev_path = format!("/org/bluez/hci0/dev_{}", address.replace(':', "_"));
    let gdbus = Command::new("gdbus")
        .args([
            "call",
            "--system",
            "--dest",
            "org.bluez",
            "--object-path",
            &dev_path,
            "--method",
            "org.bluez.Device1.Pair",
        ])
        .output()
        .map_err(|error| {
            format!("Neither bluetoothctl nor gdbus is available for Bluetooth pairing: {error}")
        })?;
    let detail = command_detail(&gdbus);
    if gdbus.status.success() || detail.to_ascii_lowercase().contains("alreadyexists") {
        let _ = Command::new("gdbus")
            .args([
                "call",
                "--system",
                "--dest",
                "org.bluez",
                "--object-path",
                &dev_path,
                "--method",
                "org.freedesktop.DBus.Properties.Set",
                "org.bluez.Device1",
                "Trusted",
                "<true>",
            ])
            .output();
        Ok(format!(
            "Bluetooth paired via BlueZ ({address}). Accept pairing on iPhone if shown."
        ))
    } else {
        Err(format!("BlueZ pairing failed ({address}): {detail}"))
    }
}

fn wait_for_command(
    mut child: Child,
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<Output, String> {
    let started = Instant::now();
    loop {
        if stop.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Bluetooth audio connection was cancelled.".to_string());
        }
        if child
            .try_wait()
            .map_err(|error| format!("Could not inspect bluetoothctl: {error}"))?
            .is_some()
        {
            return child
                .wait_with_output()
                .map_err(|error| format!("Could not read bluetoothctl output: {error}"));
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Timed out connecting the iPhone Bluetooth audio profile.".to_string());
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn read_pipewire_dump() -> Result<Value, String> {
    let output = Command::new("pw-dump")
        .output()
        .map_err(|error| format!("Could not start pw-dump: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "pw-dump could not read the PipeWire graph: {}",
            command_detail(&output)
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("pw-dump returned invalid PipeWire data: {error}"))
}

fn find_a2dp_source(dump: &Value, bluetooth_address: &str) -> Result<Option<String>, String> {
    let nodes = dump
        .as_array()
        .ok_or_else(|| "PipeWire returned a non-array graph.".to_string())?;
    let target = super::normalize_bt_mac(bluetooth_address);
    for node in nodes {
        if node.get("type").and_then(Value::as_str) != Some("PipeWire:Interface:Node") {
            continue;
        }
        let Some(properties) = node.pointer("/info/props") else {
            continue;
        };
        let Some(media_class) = properties.get("media.class").and_then(Value::as_str) else {
            continue;
        };
        if !(media_class.starts_with("Audio/Source") || media_class == "Stream/Input/Audio") {
            continue;
        }
        let Some(name) = properties.get("node.name").and_then(Value::as_str) else {
            continue;
        };
        if name.ends_with(".monitor") {
            continue;
        }
        let matches_address = [
            "api.bluez5.address",
            "bluez5.address",
            "device.name",
            "node.name",
            "node.description",
        ]
        .into_iter()
        .filter_map(|key| properties.get(key).and_then(Value::as_str))
        .any(|value| super::normalize_bt_mac(value).contains(&target));
        if matches_address {
            return Ok(Some(name.to_string()));
        }
    }
    Ok(None)
}

fn normalize_bluetooth_address(address: &str) -> Option<String> {
    let normalized = super::normalize_bt_mac(address);
    if normalized.len() != 12 {
        return None;
    }
    Some(
        normalized
            .as_bytes()
            .chunks_exact(2)
            .map(|pair| std::str::from_utf8(pair).expect("ASCII hex address"))
            .collect::<Vec<_>>()
            .join(":")
            .to_ascii_uppercase(),
    )
}

fn command_detail(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = stderr.trim();
    if detail.is_empty() {
        let detail = stdout.trim();
        if detail.is_empty() {
            "No additional details were provided.".to_string()
        } else {
            detail.to_string()
        }
    } else {
        detail.to_string()
    }
}

pub fn stop_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

pub fn child_stderr(child: &mut Child) -> String {
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    stderr.trim().to_string()
}

#[cfg(test)]
fn is_valid_address(address: &str) -> bool {
    normalize_bluetooth_address(address).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_only_the_matching_bluetooth_audio_source() {
        let graph = json!([
            {
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "media.class": "Audio/Source",
                        "node.name": "alsa_input.microphone"
                    }
                }
            },
            {
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "media.class": "Audio/Source",
                        "api.bluez5.address": "AA:BB:CC:DD:EE:FF",
                        "node.name": "bluez_input.AA_BB_CC_DD_EE_FF.0"
                    }
                }
            },
            {
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "media.class": "Audio/Source",
                        "api.bluez5.address": "11:22:33:44:55:66",
                        "node.name": "bluez_input.11_22_33_44_55_66.0"
                    }
                }
            }
        ]);
        assert_eq!(
            find_a2dp_source(&graph, "aa:bb:cc:dd:ee:ff").unwrap(),
            Some("bluez_input.AA_BB_CC_DD_EE_FF.0".to_string())
        );
        assert_eq!(
            find_a2dp_source(&graph, "00:00:00:00:00:00").unwrap(),
            None
        );
    }

    #[test]
    fn validates_bluetooth_addresses_without_accepting_partial_values() {
        assert_eq!(
            normalize_bluetooth_address("aabbccddeeff"),
            Some("AA:BB:CC:DD:EE:FF".to_string())
        );
        assert!(!is_valid_address("AA:BB:CC"));
        assert!(!is_valid_address("not-an-address"));
        assert!(disconnect("AA:BB:CC").is_err());
    }

    #[test]
    fn resolves_paired_bluetooth_device_by_name_and_ignores_monitors() {
        let parsed = parse_bluetoothctl_devices(
            "Device 1C:E2:09:7A:D2:7A Widew\nDevice 00:11:22:33:44:55 Keychron K2\n",
        );
        assert_eq!(
            match_paired_bluetooth_address(&parsed, Some("Widew")),
            Some("1C:E2:09:7A:D2:7A".to_string())
        );
        assert_eq!(match_paired_bluetooth_address(&parsed, Some("Other")), None);

        let graph = json!([
            {
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "media.class": "Audio/Source",
                        "api.bluez5.address": "1C:E2:09:7A:D2:7A",
                        "node.name": "bluez_output.1C_E2_09_7A_D2_7A.monitor"
                    }
                }
            },
            {
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "media.class": "Stream/Input/Audio",
                        "api.bluez5.address": "1C:E2:09:7A:D2:7A",
                        "node.name": "bluez_input.1C_E2_09_7A_D2_7A.a2dp-source"
                    }
                }
            }
        ]);
        assert_eq!(
            find_a2dp_source(&graph, "1C:E2:09:7A:D2:7A").unwrap(),
            Some("bluez_input.1C_E2_09_7A_D2_7A.a2dp-source".to_string())
        );
    }
}
