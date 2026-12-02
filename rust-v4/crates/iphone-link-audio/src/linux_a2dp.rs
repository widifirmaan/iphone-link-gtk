use gstreamer as gst;
use gstreamer::prelude::*;
use serde_json::Value;
use std::io::Read;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const SOURCE_WAIT_TIMEOUT: Duration = Duration::from_secs(12);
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

    let dev_path = format!("/org/bluez/hci0/dev_{}", address.replace(':', "_"));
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

pub fn start(
    bluetooth_address: &str,
    stop: &AtomicBool,
) -> Result<(A2dpLoopback, String), String> {
    let address = normalize_bluetooth_address(bluetooth_address)
        .ok_or_else(|| "The active iPhone session has no valid Bluetooth address.".to_string())?;
    let (connect_ok, connect_detail) = connect_bluetooth_profile(&address, stop)?;

    let source_deadline = Instant::now() + SOURCE_WAIT_TIMEOUT;
    let source = loop {
        if stop.load(Ordering::SeqCst) {
            return Err("Bluetooth audio connection was cancelled.".to_string());
        }
        if let Some(source) = find_any_a2dp_source(&address)? {
            break source;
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
        return Ok((output.status.success(), command_detail(&output)));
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
            "org.bluez.Device1.ConnectProfile",
            A2DP_SOURCE_UUID,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            format!("Neither bluetoothctl nor gdbus is available to connect Bluetooth audio: {error}")
        })?;
    let output = wait_for_command(gdbus, CONNECT_TIMEOUT, stop)?;
    Ok((output.status.success(), command_detail(&output)))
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
        if properties.get("media.class").and_then(Value::as_str) != Some("Audio/Source") {
            continue;
        }
        let Some(name) = properties.get("node.name").and_then(Value::as_str) else {
            continue;
        };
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
}
