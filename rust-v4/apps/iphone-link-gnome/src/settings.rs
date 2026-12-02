use std::fs;
use std::path::{Path, PathBuf};

use iphone_link_apple::{airplay, mirror};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxSettings {
    pub dark_mode: bool,
    pub language: String,
    pub transport: String,
    pub last_selected_udid: String,
    pub fit_mode: String,
    pub device_profile: String,
    pub auto_rotate: bool,
    pub stream_mode: String,
    pub crop_top: u32,
    pub crop_bottom: u32,
    pub crop_left: u32,
    pub crop_right: u32,
    pub audio_routing: String,
    pub audio_volume: u32,
    pub audio_muted: bool,
    pub audio_buffer_preset: String,
    pub lip_sync: bool,
    pub lip_sync_ms: i32,
    pub trackpad_speed: u32,
    pub keyboard_enabled: bool,
    pub cross_platform_shortcuts: bool,
    pub paste_pc_clipboard: bool,
    pub auto_unlock_on_connect: bool,
    pub auto_stealth_on_connect: bool,
    pub auto_lock_on_disconnect: bool,
    pub restore_steps: u32,
    pub auto_check_update: bool,
    pub update_channel: String,
    pub close_to_tray: bool,
    pub launch_on_startup: bool,
    pub window_width: i32,
    pub window_height: i32,
}

impl Default for LinuxSettings {
    fn default() -> Self {
        Self {
            dark_mode: false,
            language: "en".to_string(),
            transport: "usb".to_string(),
            last_selected_udid: String::new(),
            fit_mode: "auto_fit".to_string(),
            device_profile: "auto".to_string(),
            auto_rotate: true,
            stream_mode: "auto".to_string(),
            crop_top: 0,
            crop_bottom: 0,
            crop_left: 0,
            crop_right: 0,
            audio_routing: "airplay".to_string(),
            audio_volume: 100,
            audio_muted: false,
            audio_buffer_preset: "normal".to_string(),
            lip_sync: true,
            lip_sync_ms: 0,
            trackpad_speed: 100,
            keyboard_enabled: true,
            cross_platform_shortcuts: true,
            paste_pc_clipboard: true,
            auto_unlock_on_connect: true,
            auto_stealth_on_connect: true,
            auto_lock_on_disconnect: true,
            restore_steps: 4,
            auto_check_update: true,
            update_channel: "stable".to_string(),
            close_to_tray: false,
            launch_on_startup: false,
            window_width: 980,
            window_height: 740,
        }
    }
}

impl LinuxSettings {
    pub fn config_path() -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            return Some(dir.join("iphone-link").join("settings.json"));
        }
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .map(|home| home.join(".config").join("iphone-link").join("settings.json"))
    }

    pub fn load_default() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        Self::load_from_path(&path).unwrap_or_default()
    }

    pub fn save_default(&self) -> Result<(), String> {
        let Some(path) = Self::config_path() else {
            return Err("Could not determine XDG config directory.".to_string());
        };
        self.save_to_path(&path)
    }

    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path).map_err(|e| format!("Read settings failed: {e}"))?;
        let val: Value =
            serde_json::from_str(&raw).map_err(|e| format!("Parse settings failed: {e}"))?;
        let mut s = Self::default();
        if let Some(v) = val.get("darkMode").and_then(Value::as_bool) {
            s.dark_mode = v;
        }
        if let Some(v) = val.get("language").and_then(Value::as_str) {
            s.language = if v.eq_ignore_ascii_case("id") {
                "id".to_string()
            } else {
                "en".to_string()
            };
        }
        if let Some(v) = val.get("transport").and_then(Value::as_str) {
            s.transport = if v.eq_ignore_ascii_case("wifi") {
                "wifi".to_string()
            } else {
                "usb".to_string()
            };
        }
        if let Some(v) = val.get("lastSelectedUdid").and_then(Value::as_str) {
            s.last_selected_udid = v.trim().to_string();
        }
        if let Some(v) = val.get("fitMode").and_then(Value::as_str) {
            s.fit_mode = match v {
                "edge_to_edge" => "edge_to_edge".to_string(),
                "original_ratio" => "original_ratio".to_string(),
                _ => "auto_fit".to_string(),
            };
        }
        if let Some(v) = val.get("deviceProfile").and_then(Value::as_str) {
            s.device_profile = match v {
                "iphone" => "iphone".to_string(),
                "ipad" => "ipad".to_string(),
                _ => "auto".to_string(),
            };
        }
        if let Some(v) = val.get("autoRotate").and_then(Value::as_bool) {
            s.auto_rotate = v;
        }
        if let Some(v) = val.get("streamMode").and_then(Value::as_str) {
            s.stream_mode = if v.eq_ignore_ascii_case("airplay") {
                "airplay".to_string()
            } else {
                "auto".to_string()
            };
        }
        if let Some(crop) = val.get("crop") {
            s.crop_top = crop.get("top").and_then(Value::as_u64).unwrap_or(0).min(24) as u32;
            s.crop_bottom = crop.get("bottom").and_then(Value::as_u64).unwrap_or(0).min(24) as u32;
            s.crop_left = crop.get("left").and_then(Value::as_u64).unwrap_or(0).min(24) as u32;
            s.crop_right = crop.get("right").and_then(Value::as_u64).unwrap_or(0).min(24) as u32;
        }
        if let Some(v) = val.get("audioRouting").and_then(Value::as_str) {
            s.audio_routing = match v {
                "bluetooth" => "bluetooth".to_string(),
                "off" => "off".to_string(),
                _ => "airplay".to_string(),
            };
        }
        if let Some(v) = val.get("audioVolume").and_then(Value::as_u64) {
            s.audio_volume = (v as u32).min(100);
        }
        if let Some(v) = val.get("audioMuted").and_then(Value::as_bool) {
            s.audio_muted = v;
        }
        if let Some(v) = val.get("audioBufferPreset").and_then(Value::as_str) {
            s.audio_buffer_preset = match v {
                "low" => "low".to_string(),
                "high" => "high".to_string(),
                _ => "normal".to_string(),
            };
        }
        if let Some(v) = val.get("lipSync").and_then(Value::as_bool) {
            s.lip_sync = v;
        }
        if let Some(v) = val.get("lipSyncMs").and_then(Value::as_i64) {
            s.lip_sync_ms = (v as i32).clamp(-100, 100);
        }
        if let Some(v) = val.get("trackpadSpeed").and_then(Value::as_u64) {
            s.trackpad_speed = (v as u32).clamp(30, 200);
        }
        if let Some(v) = val.get("keyboardEnabled").and_then(Value::as_bool) {
            s.keyboard_enabled = v;
        }
        if let Some(v) = val.get("crossPlatformShortcuts").and_then(Value::as_bool) {
            s.cross_platform_shortcuts = v;
        }
        if let Some(v) = val.get("pastePcClipboard").and_then(Value::as_bool) {
            s.paste_pc_clipboard = v;
        }
        if let Some(v) = val.get("autoUnlockOnConnect").and_then(Value::as_bool) {
            s.auto_unlock_on_connect = v;
        }
        if let Some(v) = val.get("autoStealthOnConnect").and_then(Value::as_bool) {
            s.auto_stealth_on_connect = v;
        }
        if let Some(v) = val.get("autoLockOnDisconnect").and_then(Value::as_bool) {
            s.auto_lock_on_disconnect = v;
        }
        if let Some(v) = val.get("autoCheckUpdate").and_then(Value::as_bool) {
            s.auto_check_update = v;
        }
        if let Some(v) = val.get("updateChannel").and_then(Value::as_str) {
            s.update_channel = if v.eq_ignore_ascii_case("beta") {
                "beta".to_string()
            } else {
                "stable".to_string()
            };
        }
        if let Some(v) = val.get("closeToTray").and_then(Value::as_bool) {
            s.close_to_tray = v;
        }
        if let Some(v) = val.get("restoreSteps").and_then(Value::as_u64) {
            s.restore_steps = (v as u32).clamp(1, 16);
        }
        if let Some(v) = val.get("launchOnStartup").and_then(Value::as_bool) {
            s.launch_on_startup = v;
        }
        if let Some(v) = val.get("windowWidth").and_then(Value::as_i64) {
            s.window_width = (v as i32).clamp(480, 3840);
        }
        if let Some(v) = val.get("windowHeight").and_then(Value::as_i64) {
            s.window_height = (v as i32).clamp(520, 2160);
        }
        Ok(s)
    }

    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Create settings dir failed: {e}"))?;
        }
        // PIN is stored strictly in GNOME Secret Service, never in settings.json.
        let payload = json!({
            "version": "5.0.2",
            "darkMode": self.dark_mode,
            "language": self.language,
            "transport": self.transport,
            "lastSelectedUdid": self.last_selected_udid,
            "fitMode": self.fit_mode,
            "deviceProfile": self.device_profile,
            "autoRotate": self.auto_rotate,
            "streamMode": self.stream_mode,
            "crop": {
                "top": self.crop_top.min(24),
                "bottom": self.crop_bottom.min(24),
                "left": self.crop_left.min(24),
                "right": self.crop_right.min(24),
            },
            "audioRouting": self.audio_routing,
            "audioVolume": self.audio_volume.min(100),
            "audioMuted": self.audio_muted,
            "audioBufferPreset": self.audio_buffer_preset,
            "lipSync": self.lip_sync,
            "lipSyncMs": self.lip_sync_ms.clamp(-100, 100),
            "trackpadSpeed": self.trackpad_speed.clamp(30, 200),
            "keyboardEnabled": self.keyboard_enabled,
            "crossPlatformShortcuts": self.cross_platform_shortcuts,
            "pastePcClipboard": self.paste_pc_clipboard,
            "autoUnlockOnConnect": self.auto_unlock_on_connect,
            "autoStealthOnConnect": self.auto_stealth_on_connect,
            "autoLockOnDisconnect": self.auto_lock_on_disconnect,
            "restoreSteps": self.restore_steps.clamp(1, 16),
            "autoCheckUpdate": self.auto_check_update,
            "updateChannel": self.update_channel,
            "closeToTray": self.close_to_tray,
            "launchOnStartup": self.launch_on_startup,
            "windowWidth": self.window_width.clamp(480, 3840),
            "windowHeight": self.window_height.clamp(520, 2160),
        });
        let encoded = serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("Serialize settings failed: {e}"))?;
        let tmp_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
        fs::write(&tmp_path, encoded).map_err(|e| format!("Write temp settings failed: {e}"))?;
        fs::rename(&tmp_path, path).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            format!("Commit settings failed: {e}")
        })
    }

    pub fn apply_to_backends(&self) {
        mirror::global_update_video_presenter_config(
            Some(&self.fit_mode),
            None,
            Some(self.crop_top),
            Some(self.crop_bottom),
            Some(self.crop_left),
            Some(self.crop_right),
            None,
            None,
            None,
            None,
            None,
        );
        mirror::global_apply_orientation(None, Some(self.auto_rotate), None, None);
        airplay::apply_live_audio_config(
            Some(self.audio_volume.min(100)),
            Some(&self.audio_buffer_preset),
            Some(self.lip_sync),
            Some(self.audio_muted),
        );
        mirror::global_configure_audio(
            Some(&self.audio_routing),
            Some(i64::from(self.audio_volume.min(100))),
            Some(self.audio_muted),
            Some(&self.audio_buffer_preset),
            Some(self.lip_sync),
            None,
        );
    }

    pub fn is_en(&self) -> bool {
        self.language != "id"
    }

    pub fn autostart_desktop_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .map(|home| home.join(".config"))
            })?;
        Some(base.join("autostart").join("io.github.kelvindaniyar.iphone-link.desktop"))
    }

    pub fn is_xdg_autostart_enabled() -> bool {
        Self::autostart_desktop_path().is_some_and(|p| p.is_file())
    }

    pub fn sync_xdg_autostart(enable: bool) -> Result<bool, String> {
        let path = Self::autostart_desktop_path()
            .ok_or_else(|| "Could not determine XDG autostart directory.".to_string())?;
        let exec_path = std::env::var_os("APPIMAGE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::current_exe().ok())
            .ok_or_else(|| "Could not resolve executable path for autostart.".to_string())?;
        Self::sync_xdg_autostart_to(&path, &exec_path, enable)
    }

    pub fn sync_xdg_autostart_to(
        desktop_path: &Path,
        exec_target: &Path,
        enable: bool,
    ) -> Result<bool, String> {
        if !enable {
            match fs::remove_file(desktop_path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("Could not remove autostart entry: {e}")),
            }
            return Ok(false);
        }
        if let Some(parent) = desktop_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Could not create autostart dir: {e}"))?;
        }
        let escaped_exec = exec_target
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let entry = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=iPhone Link\n\
             Comment=USB & Wi-Fi iPhone screen mirroring and HID control\n\
             Exec=\"{escaped_exec}\" --minimized\n\
             Icon=io.github.kelvindaniyar.iphone-link\n\
             Terminal=false\n\
             Categories=Utility;\n\
             X-GNOME-Autostart-enabled=true\n"
        );
        fs::write(desktop_path, entry)
            .map_err(|e| format!("Could not write autostart desktop entry: {e}"))?;
        Ok(true)
    }

    pub fn wipe_privacy_files() {
        if let Some(cfg_path) = Self::config_path() {
            let _ = fs::remove_file(&cfg_path);
            if let Some(parent) = cfg_path.parent() {
                for name in ["typed_history.json", "wifi_state.json", "debug_metrics.json"] {
                    let _ = fs::remove_file(parent.join(name));
                }
            }
        }
        if let Some(data_dir) = iphone_link_apple::app_paths::unified_localappdata_dir() {
            for name in [
                "user_settings.json",
                "typed_history.json",
                "wifi_state.json",
                "debug_metrics.json",
            ] {
                let _ = fs::remove_file(data_dir.join(name));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_settings_without_persisting_any_pin() {
        let dir = std::env::temp_dir().join(format!(
            "iphone-link-gnome-settings-{}",
            std::process::id()
        ));
        let path = dir.join("settings.json");
        let _ = fs::remove_dir_all(&dir);

        let mut s = LinuxSettings::default();
        s.dark_mode = true;
        s.language = "id".to_string();
        s.fit_mode = "edge_to_edge".to_string();
        s.crop_top = 12;
        s.trackpad_speed = 145;
        s.lip_sync = false;
        s.lip_sync_ms = -20;
        s.auto_unlock_on_connect = false;
        s.auto_stealth_on_connect = false;
        s.auto_lock_on_disconnect = false;
        s.restore_steps = 7;
        s.launch_on_startup = true;
        s.window_width = 1120;
        s.window_height = 820;
        s.update_channel = "beta".to_string();
        s.close_to_tray = true;
        s.save_to_path(&path).unwrap();

        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("unlockPin"));
        let loaded = LinuxSettings::load_from_path(&path).unwrap();
        assert_eq!(loaded, s);

        let autostart_file = dir.join("autostart").join("test.desktop");
        assert_eq!(
            LinuxSettings::sync_xdg_autostart_to(
                &autostart_file,
                Path::new("/opt/iPhone Link.AppImage"),
                true
            ),
            Ok(true)
        );
        let entry_raw = fs::read_to_string(&autostart_file).unwrap();
        assert!(entry_raw.contains("--minimized"));
        assert_eq!(
            LinuxSettings::sync_xdg_autostart_to(
                &autostart_file,
                Path::new("/opt/iPhone Link.AppImage"),
                false
            ),
            Ok(false)
        );
        assert!(!autostart_file.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
