# iPhone Link GTK

Native GNOME (GTK 4 and Libadwaita) iPhone screen mirroring and hardware input controller built in Rust for Linux.

![Rust](https://img.shields.io/badge/Rust-2024_Edition-000000?style=flat-square&logo=rust&logoColor=white)
![GTK4](https://img.shields.io/badge/GTK-4-4A86CF?style=flat-square&logo=gtk&logoColor=white)
![Libadwaita](https://img.shields.io/badge/Libadwaita-1.8-3584E4?style=flat-square&logo=gnome&logoColor=white)
![GStreamer](https://img.shields.io/badge/GStreamer-1.0-FF6600?style=flat-square&logo=gstreamer&logoColor=white)
![License](https://img.shields.io/badge/License-GPL--3.0-2563EB?style=flat-square)

iPhone Link GTK connects non-jailbroken iPhones over USB (`usbmuxd`) or local Wi-Fi (`RemotePairing` + AirPlay fallback) from a single native Linux process without WebView, Electron, or Python. It decodes live video through GStreamer, forwards mouse, keyboard, and hardware button events via CoreDevice HID, and routes iPhone audio to PC speakers via AirPlay AAC or Bluetooth A2DP (`pw-loopback`).

## Features

- **4-Step Setup Wizard (`device_manager.rs`)**: Checks `usbmuxd`, GStreamer H.264/HEVC decoders, BlueZ/PipeWire audio tools, and `avahi-daemon`, exposes a bottom-left **Install All** action via `pkexec` when items are missing, guides USB trust, pairs Wi-Fi RemotePairing keys, and launches mirroring.
- **USB & Wi-Fi Mirroring (`physical_stream.rs`, `rp_wifi_tls.rs`, `airplay/`)**: Supports wired CoreDevice HEVC mirroring (`usbmuxd`), wireless `RemotePairing` (`SRP-6a` + `OPACK` + `ChaCha20-Poly1305`), and built-in AirPlay H.264/AAC playback, with separated USB and Wi-Fi discovery tabs and one-click forget-device cleanup.
- **Hardware Input & Shortcuts (`hid.rs`, `input_bridge.rs`, `gnome51_ui.rs`)**: Forwards touchscreen taps/swipes, 120Hz trackpad gestures, pinch-to-zoom, and Magic Keyboard HID reports (`F11` fullscreen, `Alt+H` landscape, `Alt+Left` back, `Ctrl+K` pause PC keyboard, `Alt+D` Stealth Dim, `Alt+L` lock screen, `Alt+U` wake with saved passcode, `Alt+M` mute PC audio, `Ctrl+Shift+V` / `Alt+V` type clipboard, `Alt+C` / `Alt+B` OCR text and URL extraction, `Alt+R` clear buffers).
- **Audio Forwarding (`iphone-link-audio`)**: Decodes AirPlay AAC through GStreamer (`pipewiresink`, `pulsesink`, `alsasink`, or `cpal` fallback) and connects Bluetooth A2DP Source (`0000110a`) via BlueZ D-Bus + `pw-loopback` (falling back to `bluetoothctl` and GStreamer when needed) during CoreDevice mirroring.
- **Passcode Storage, OCR & Desktop Integration**: Stores optional passcodes in GNOME Secret Service (`libsecret`), toggles Stealth Dim brightness cleanly across lock/stop/wakeup, scans offline text/URLs/QR codes with bundled `ocrs` ONNX models (CC BY-SA 4.0) and `quircs`, exposes EN/ID localization, and publishes a D-Bus `StatusNotifierItem` tray menu.

## Tech Stack

| Layer | Technology | Role |
| :--- | :--- | :--- |
| **Desktop UI** | Rust (`2024`), `gtk4` (`0.11.5`), `libadwaita` (`0.9.2`) | Native GNOME windowing, adaptive dialogs, and shortcuts |
| **Apple Protocols** | `iphone-link-apple`, vendored `idevice`, `tokio` (`1.54`) | `usbmuxd`, CoreDevice RemoteXPC, RemotePairing, AirPlay, Indigo/UHID |
| **Video Decoding** | `iphone-link-video`, GStreamer `1.0` | Hardware/software H.264 & HEVC decode to `gtk4paintablesink` |
| **Audio Forwarding** | `iphone-link-audio`, PipeWire (`pw-loopback`), BlueZ D-Bus, `cpal` | AirPlay AAC playback and automatic Bluetooth A2DP loopback |
| **OCR & Security** | `ocrs` (`0.14`), `rten` (`0.28`), `quircs` (`0.10`), `libsecret` | On-device ONNX text/QR detection and Secret Service passcode storage |

## Local Setup

### Prerequisites

On Ubuntu/Debian hosts, install build libraries and runtime services:

```bash
sudo apt install build-essential pkg-config curl git usbmuxd libimobiledevice-utils \
  libgtk-4-dev libadwaita-1-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  gstreamer1.0-libav gstreamer1.0-plugins-bad gstreamer1.0-gtk4 \
  bluez pipewire-bin avahi-daemon
```

Runtime requirements: active `usbmuxd` daemon socket (`/var/run/usbmuxd`) for USB mirroring, PipeWire/WirePlumber + paired iPhone in BlueZ for Bluetooth A2DP audio forwarding, and `avahi-daemon` (optional, built-in mDNS fallback is included).

### Quick Start

1. **Clone the repository**

   ```bash
   git clone https://github.com/widifirmaan/iphone-link-gtk.git
   cd iphone-link-gtk
   ```

2. **Verify compilation and unit tests**

   ```bash
   cargo check --manifest-path rust-v4/Cargo.toml -p iphone-link-gnome --all-targets
   cargo test --manifest-path rust-v4/Cargo.toml -p iphone-link-gnome
   cargo test --manifest-path rust-v4/Cargo.toml -p iphone-link-audio
   ```

3. **Build and run the Linux GTK4 binary**

   ```bash
   cargo build --release --manifest-path rust-v4/Cargo.toml -p iphone-link-gnome
   ./rust-v4/target/release/iphone-link
   ```

### AppImage Packaging

With `linuxdeploy`, `linuxdeploy-plugin-gtk.sh`, `linuxdeploy-plugin-gstreamer.sh`, and `linuxdeploy-plugin-appimage` on `PATH`:

```bash
./rust-v4/packaging/linux/build-appimage.sh
```

The AppImage is written to `rust-v4/target/appimage/iPhone_Link-x86_64.AppImage`. Additional packaging notes live in [rust-v4/packaging/linux/README.md](rust-v4/packaging/linux/README.md). The upstream Windows source remains under [rust-v4/apps/iphone-link-desktop](rust-v4/apps/iphone-link-desktop).

## Credits & License

- **Linux GTK4 Port Maintainer**: **Widi Firmansyah** · [widifirmaan.web.id](https://widifirmaan.web.id) · [`widifirmaan/iphone-link-gtk`](https://github.com/widifirmaan/iphone-link-gtk)
- **Original Upstream Creator**: [**Kelvin Daniyar (`@kelvindaniyar`)**](https://github.com/kelvindaniyar) · [`kelvindaniyar/iphone-link`](https://github.com/kelvindaniyar/iphone-link)
- **Upstream References**: [`jkcoxson/idevice`](https://github.com/jkcoxson/idevice), [`doronz88/pymobiledevice3`](https://github.com/doronz88/pymobiledevice3), [`teyboxv1/pane-iphone-mirror-windows`](https://github.com/teyboxv1/pane-iphone-mirror-windows)
- **License**: GNU General Public License v3.0 ([LICENSE](LICENSE))
