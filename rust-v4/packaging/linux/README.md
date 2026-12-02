# Linux AppImage

Build an x86_64 AppImage with `cargo` and `linuxdeploy` plus its GTK,
GStreamer, and AppImage plugins available on `PATH`:

```sh
./packaging/linux/build-appimage.sh
```

The output is written to `target/appimage/`. GTK, Libadwaita, GStreamer, and
the GStreamer plugins installed on the build host are bundled. USB access
still depends on the host's `usbmuxd` service and device permissions; an
AppImage cannot replace that system service.

The build host needs GTK 4 development metadata, GStreamer plugins including
H.264/H.265 parsers and decoders, `patchelf`, and the usual Cargo/native build
dependencies. These are build-time requirements; GTK and GStreamer runtime
libraries and plugins are copied into the AppImage.

## GNOME port status

The GNOME/Libadwaita app provides feature parity with the Windows desktop app:

- **Core AirPlay, FairPlay v3 & Wi-Fi**: Static GPLv3 `libplayfair` FairPlay v3 decryption built in, `libc::poll`-based TCP/UDP I/O, `SO_REUSEADDR`/`SO_REUSEPORT` mDNS coexistence with `avahi-daemon`, `/proc/net/arp` private LAN IP lookup, USB/Wi-Fi discovery, and CoreDevice TLS Wi-Fi setup.
- **Mirroring & Video**: H.264/HEVC decoding via GStreamer (bundled VA-API/OpenH264/libav/libde265 plugins) with fit/crop/rotation controls, FPS overlay, and PNG frame capture.
- **120Hz Touchpad & Keyboard Bridging**: Preview pointer drag/scroll (smooth 120Hz delta accumulators), multi-touch pinch-to-zoom, desktop keyboard pass-through to iPhone HID, and configurable shortcut bindings (`F11` fullscreen, `Ctrl+L` lock, `Ctrl+V` paste-to-iPhone, `Ctrl+Shift+O` OCR, etc.).
- **Audio & Bluetooth A2DP**: GStreamer `appsrc` audio output (`pipewiresink`/`pulsesink`/`alsasink`) with `cpal` fallback, AirPlay volume/mute/buffer controls, and Bluetooth A2DP sink playback via PipeWire/WirePlumber (`pw-loopback`/`pw-dump`/`bluetoothctl`) with automatic GStreamer/BlueZ D-Bus fallbacks (`pipewiresrc`/`pulsesrc`/`gdbus`) when CLI tools are not installed.
- **Passcode & Stealth Dim**: Secret Service passcode storage (never saved to settings), automated wake/unlock HID sequences, explicit Stealth Dim / brightness restore on lock, stop, or app exit.
- **OCR, QR & Share Sheet**: Bundled offline Ocrs ONNX OCR + link extraction, QR scanning, bidirectional URL clipboard transfer, PC-clipboard-to-iPhone typing, and LAN Share Sheet receiver (port 8765 fallback).
- **Native GNOME Shell Integration**: Persistent JSON settings (`$XDG_CONFIG_HOME/iphone-link/settings.json`), English/Indonesian (`EN`/`ID`) runtime localization, 5-point local diagnostics view + AMFI Developer Mode unlock (`idevice`), GitHub AppImage update checker/installer (`reqwest` + `.AppImage` asset selection), and D-Bus `StatusNotifierItem` background tray menu.

USB access still depends on the host's `usbmuxd` daemon socket (`/var/run/usbmuxd`) and device trust permissions, and Bluetooth A2DP relies on the host BlueZ/PipeWire session; an unprivileged AppImage cannot replace those root/session daemons. A physical iPhone end-to-end test is still required to validate live device sessions on hardware.

The bundled Ocrs ONNX models are licensed under CC BY-SA 4.0. Their required
attribution is included beside the models in the AppImage.
