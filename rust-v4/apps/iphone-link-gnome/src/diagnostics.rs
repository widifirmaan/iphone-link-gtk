use std::path::Path;
use std::process::{Command, Stdio};

use iphone_link_apple::{airplay, amfi, mirror, physical_stream, usbmux, wifi};
use iphone_link_video::linux_decoder;

#[derive(Debug, Clone)]
pub struct DiagnosticRow {
    pub title: String,
    pub detail: String,
    pub ok: bool,
}

#[derive(Debug, Clone)]
pub struct DiagnosticSnapshot {
    pub rows: Vec<DiagnosticRow>,
    pub zero_pii_log: String,
}

pub fn collect_diagnostics(lang_en: bool, selected_udid: Option<&str>, lan_ip: Option<&str>) -> DiagnosticSnapshot {
    let usbmux_socket_ok = check_usbmuxd_socket_available();
    let usb_devs = usbmux::list_connected_usb_devices(std::time::Duration::from_millis(600)).unwrap_or_default();
    let codec_support = linux_decoder::probe_codec_support();
    let audio_probe = iphone_link_audio::wasapi_output::probe_wasapi_shared_engine();
    let airplay_audio = airplay::get_airplay_audio_snapshot();
    let has_usb = !usb_devs.is_empty();
    let is_streaming = mirror::is_mirror_streaming_fast();
    let dev_mode = amfi::resolve_developer_mode_for_diagnostics(
        selected_udid,
        has_usb,
        is_streaming,
        false,
    );
    let bt_cli_ok = command_succeeds("bluetoothctl", &["--version"]) || command_succeeds("gdbus", &["--version"]);
    let pw_ok = command_succeeds("pw-dump", &[]) || codec_support.gst_initialized;

    let screen: serde_json::Value =
        serde_json::from_str(&mirror::global_screen_status_json()).unwrap_or_default();
    let pipeline: serde_json::Value =
        serde_json::from_str(&mirror::global_video_pipeline_status_json()).unwrap_or_default();
    let phase = screen.get("phase").and_then(|v| v.as_str()).unwrap_or("idle");
    let decoded = pipeline.get("framesDecoded").and_then(|v| v.as_u64()).unwrap_or(0);
    let dropped = pipeline.get("framesDropped").and_then(|v| v.as_u64()).unwrap_or(0);

    let usb_row = DiagnosticRow {
        title: if lang_en {
            "USB & usbmuxd Service".to_string()
        } else {
            "Layanan USB & usbmuxd".to_string()
        },
        detail: if usbmux_socket_ok {
            if usb_devs.is_empty() {
                if lang_en {
                    "usbmuxd socket active; waiting for iPhone USB".to_string()
                } else {
                    "Soket usbmuxd aktif; menunggu USB iPhone".to_string()
                }
            } else if lang_en {
                format!("usbmuxd active ({} USB device(s) detected)", usb_devs.len())
            } else {
                format!("usbmuxd aktif ({} perangkat USB terdeteksi)", usb_devs.len())
            }
        } else if lang_en {
            "usbmuxd socket unavailable (/var/run/usbmuxd). Install & start usbmuxd for USB mode.".to_string()
        } else {
            "Soket usbmuxd tidak tersedia (/var/run/usbmuxd). Jalankan layanan usbmuxd untuk mode USB.".to_string()
        },
        ok: usbmux_socket_ok,
    };

    let codec_ok = codec_support.h264_ready && codec_support.hevc_ready;
    let codec_row = DiagnosticRow {
        title: if lang_en {
            "Video Codecs (H.264 & HEVC)".to_string()
        } else {
            "Codec Video (H.264 & HEVC)".to_string()
        },
        detail: format!(
            "H.264: {} | HEVC: {}",
            codec_support.h264_decoder.as_deref().unwrap_or("missing"),
            codec_support.hevc_decoder.as_deref().unwrap_or("missing")
        ),
        ok: codec_ok,
    };

    let audio_row = DiagnosticRow {
        title: if lang_en {
            "Audio Pipeline (AirPlay & Bluetooth)".to_string()
        } else {
            "Pipeline Audio (AirPlay & Bluetooth)".to_string()
        },
        detail: format!(
            "{} | AirPlay: {} | A2DP tools: {}",
            audio_probe.backend,
            if airplay_audio.active { "active" } else { "standby" },
            if bt_cli_ok && pw_ok { "ready" } else { "partial" }
        ),
        ok: audio_probe.audio_render_client_ok,
    };

    let dev_ok = dev_mode.0 == Some(true);
    let dev_detail = if lang_en {
        dev_mode.2.to_string()
    } else {
        dev_mode.3.to_string()
    };
    let dev_row = DiagnosticRow {
        title: if lang_en {
            "iOS Developer Mode (AMFI)".to_string()
        } else {
            "Developer Mode iOS (AMFI)".to_string()
        },
        detail: dev_detail,
        ok: dev_ok,
    };

    let wifi_records = wifi::wifi_paired_udids().len();
    let avahi_active = command_succeeds("systemctl", &["is-active", "--quiet", "avahi-daemon"]);
    let avahi_installed =
        command_succeeds("which", &["avahi-daemon"]) || Path::new("/usr/sbin/avahi-daemon").exists();
    let wifi_row = DiagnosticRow {
        title: if lang_en {
            "Wi-Fi Pairing, mDNS (Avahi) & Share Sheet".to_string()
        } else {
            "Pairing Wi-Fi, mDNS (Avahi) & Share Sheet".to_string()
        },
        detail: if lang_en {
            format!(
                "{wifi_records} Wi-Fi profile(s) | avahi-daemon: {} | Share Sheet: {}",
                if avahi_active {
                    "active"
                } else if avahi_installed {
                    "stopped"
                } else {
                    "builtin mDNS"
                },
                if lan_ip.is_some() { "LAN active" } else { "offline" }
            )
        } else {
            format!(
                "{wifi_records} profil Wi-Fi | avahi-daemon: {} | Share Sheet: {}",
                if avahi_active {
                    "aktif"
                } else if avahi_installed {
                    "berhenti"
                } else {
                    "mDNS bawaan"
                },
                if lan_ip.is_some() { "LAN aktif" } else { "offline" }
            )
        },
        ok: true,
    };

    let zero_pii_log = format!(
        "iPhone Link Linux Zero-PII Diagnostics (v5.0.2)\n\
         Platform: {} ({})\n\
         usbmuxd socket: {}\n\
         USB devices count: {}\n\
         Mirror phase: {phase}\n\
         Physical HID active: {}\n\
         GStreamer H.264: {:?} | HEVC: {:?}\n\
         Frames decoded/dropped: {decoded}/{dropped}\n\
         Audio backend: {} (ok={})\n\
         AirPlay audio active: {} (vol={}%, muted={}, preset={})\n\
         Bluetooth audio bridge state: {}\n\
         Wi-Fi pairing records: {wifi_records} (avahi_active={avahi_active})\n\
         Developer Mode status: {}\n\
         \n[Privacy Guard] Zero UDIDs, zero LAN IPs, zero PINs, zero clipboard values included.",
        std::env::consts::OS,
        std::env::consts::ARCH,
        usbmux_socket_ok,
        usb_devs.len(),
        physical_stream::is_physical_hid_active(),
        codec_support.h264_decoder,
        codec_support.hevc_decoder,
        audio_probe.backend,
        audio_probe.audio_render_client_ok,
        airplay_audio.active,
        airplay_audio.volume,
        airplay_audio.muted,
        airplay_audio.buffer_preset,
        iphone_link_audio::global_pc_audio_bridge_state_kind(),
        dev_mode.1
    );

    DiagnosticSnapshot {
        rows: vec![usb_row, codec_row, audio_row, dev_row, wifi_row],
        zero_pii_log,
    }
}

pub fn troubleshoot_advice(lang_en: bool) -> String {
    let usbmux_ok = check_usbmuxd_socket_available();
    let avahi_ok = command_succeeds("systemctl", &["is-active", "--quiet", "avahi-daemon"]);
    let codec = linux_decoder::probe_codec_support();
    let mut lines = Vec::new();
    if lang_en {
        lines.push("# iPhone Link Linux Troubleshooting Checklist".to_string());
    } else {
        lines.push("# Panduan Perbaikan Layanan Linux iPhone Link".to_string());
    }
    if !usbmux_ok {
        lines.push("sudo systemctl enable --now usbmuxd   # Required for USB iPhone detection".to_string());
    }
    if !avahi_ok {
        lines.push("sudo systemctl enable --now avahi-daemon   # Recommended for fast AirPlay mDNS".to_string());
    }
    if !codec.hevc_ready || !codec.h264_ready {
        lines.push(
            "# Install GStreamer H.264/HEVC codecs (Ubuntu/Debian): sudo apt install gstreamer1.0-libav gstreamer1.0-plugins-bad"
                .to_string(),
        );
    }
    lines.push("# If firewall (ufw) blocks AirPlay H.264, allow UDP 5353 and TCP/UDP 7000:7150 on your local subnet."
        .to_string());
    lines.join("\n")
}

pub fn check_usbmuxd_socket_available() -> bool {
    if let Ok(addr) = std::env::var("USBMUXD_SOCKET_ADDRESS") {
        let trimmed = addr.trim();
        if !trimmed.is_empty() {
            if trimmed.contains(':') {
                return std::net::TcpStream::connect_timeout(
                    &trimmed.parse().unwrap_or_else(|_| ([127, 0, 0, 1], 27015).into()),
                    std::time::Duration::from_millis(250),
                )
                .is_ok();
            }
            return Path::new(trimmed).exists();
        }
    }
    Path::new("/var/run/usbmuxd").exists()
}

fn command_succeeds(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}
