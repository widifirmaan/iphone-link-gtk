# iPhone Link

Native desktop client for viewing and controlling an iPhone over USB.

The repository contains the Windows application and a Linux target in the same
Cargo workspace. The Linux target is a native GTK4 and libadwaita application.
It does not use a webview, Python, Electron, or a browser engine.

## Linux target

The Linux application provides:

- Device discovery over usbmuxd.
- Device name, model, iOS version, build, battery, and developer mode.
- USB screen mirroring through the CoreDevice display service.
- Pointer input, keyboard input, Home, Lock, volume, mute, and Siri buttons.
- A native GTK4 and libadwaita interface.

The Linux target lives in rust-v4/apps/iphone-link-linux and is a member of the
rust-v4 workspace. It uses the same idevice 0.1.68 protocol crate as the Windows
application. The Windows presentation layer depends on DirectComposition, D3D11,
Media Foundation, and WASAPI; the Linux target replaces that layer with GTK4,
GStreamer, and Wayland or X11.

Device information works on iOS 17.4 and later. Screen mirroring and input
require iOS 27 or later. Apple only exposes the USB display service used by
this application on the newer CoreDevice stack. The iOS 17 to 26 developer
disk image does not provide that service, so the Screen section is disabled
for those versions.

## Requirements

Ubuntu 24.10 or later, or another distribution with GTK 4.8 or later and
libadwaita 1.6 or later. A Wayland or X11 session is required.

Runtime packages:

~~~
sudo apt install libgtk-4-1 libadwaita-1-0 usbmuxd \
    gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
    gstreamer1.0-plugins-bad gstreamer1.0-libav gstreamer1.0-gtk4
~~~

The GStreamer packages provide the H.265 parser, the software decoder, and the
GTK4 paintablesink used by the mirror window.

## Build

Build dependencies:

~~~
sudo apt install build-essential pkg-config curl libgtk-4-dev libadwaita-1-dev \
    libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev
~~~

Build the Linux binary from the rust-v4 workspace:

~~~
cd rust-v4
cargo build --release -p iphone-link-desktop-linux
./target/release/iphone-link
~~~

Build only the Linux package. Running plain cargo build at the workspace root
also selects the Windows-only desktop package, which cannot compile on Linux.

The workspace uses crates.io dependencies. The old vendor directory is not
required and is not present in this repository. The resolved versions are
recorded in rust-v4/Cargo.lock.

## AppImage

Build the AppImage with:

~~~
cd rust-v4
./apps/iphone-link-linux/packaging/build-appimage.sh
~~~

The script builds the release binary, creates an AppDir, downloads appimagetool
on first use, and writes:

~~~
rust-v4/target/iPhone-Link-x86_64.AppImage
~~~

The AppImage contains the application binary, desktop entry, icon, metainfo
file, and launcher. It uses the GTK, libadwaita, and GStreamer libraries
installed on the host. It does not bundle a display server, GStreamer plugins,
or the Apple USB service.

Run it with:

~~~
./iPhone-Link-x86_64.AppImage
~~~

Systems without libfuse2 can extract and run it:

~~~
APPIMAGE_EXTRACT_AND_RUN=1 ./iPhone-Link-x86_64.AppImage
~~~

## Pairing and first connection

1. Connect the iPhone with a USB data cable.
2. Unlock the iPhone and tap Trust when asked.
3. Start iPhone Link. It checks whether usbmuxd is already running and asks
   the desktop authentication agent to start the system service when it is
   inactive. No terminal command is needed.
4. Select the device in the sidebar.
5. To mirror without a cable, keep the USB cable connected and choose
   **Set Up Wi-Fi** on the device page. When setup finishes, unplug the cable
   and refresh; the iPhone appears as a Wi-Fi device.

The first mirroring attempt needs network access to download a developer disk
image. Images are cached in:

~~~
~/.cache/iphone-link/ddi
~~~

The application also looks for an existing image under ~/.pymobiledevice3.
Set IPHONE_LINK_DDI_BASE_URL to use a different download mirror.

Wi-Fi pairing records are pymobiledevice3-compatible and are stored in
`~/.local/share/iphone-link/pairing`. Existing records under
`~/.pymobiledevice3` are also read. Set `IPHONE_LINK_PAIRING_DIR` to use another
directory, or `IPHONE_LINK_RP_PORT` when the RemotePairing service is not on its
default port 49152.

## How it works

The Linux target uses the Rust idevice crate for the Apple protocols:

1. usbmuxd exposes the USB device and its pairing record.
2. USB uses CoreDeviceProxy; Wi-Fi uses the saved RemotePairing record and a
   TLS-PSK tunnel. Both feed the same userspace TCP adapter.
3. The tunnel carries the Remote Service Discovery handshake.
4. The developer disk image is mounted if it is not already installed.
5. The display service negotiates an H.265 stream over RTP.
6. GStreamer decodes the stream into a GTK4 paintable.
7. Indigo HID sends pointer, keyboard, and button events back over the tunnel.

The backend runs on a Tokio runtime. The GTK interface polls a bounded channel
on the main thread, so all widget access stays on the GTK thread.

The Windows device model table, web server, OCR, updater, and Windows
capture code from the Windows package are not compiled into the Linux target.
The Linux target only builds the protocol, display, input, and GTK modules it
uses.

## Limitations

- Wi-Fi requires a one-time USB setup. The app connects to the iPhone IP
  reported by usbmuxd; it does not run its own mDNS discovery.
- No audio playback. The audio stream is negotiated and discarded because the
  display service expects it to start before video.
- No clipboard, file transfer, or app management.
- No iOS 17 to 26 mirroring.
- The AppImage is not self-contained. The host must provide GTK, libadwaita,
  GStreamer, the H.265 decoder, and usbmuxd.
- The display path targets iOS 27 and later. Wi-Fi setup and the TLS-PSK
  tunnel have not been verified against a physical device in this build
  environment.

## Repository layout

~~~
rust-v4/                                  Rust workspace
rust-v4/apps/iphone-link-desktop/         Windows Slint application
rust-v4/apps/iphone-link-linux/           Linux GTK4 application
rust-v4/apps/iphone-link-linux/src/app.rs         GTK4 and libadwaita interface
rust-v4/apps/iphone-link-linux/src/backend.rs     Apple protocols, display, input
rust-v4/apps/iphone-link-linux/src/ddi.rs         Developer disk image cache
rust-v4/apps/iphone-link-linux/src/wifi.rs        Wi-Fi pairing and TLS-PSK tunnel
rust-v4/apps/iphone-link-linux/data/              Desktop entry and metadata
rust-v4/crates/iphone-link-apple/         Windows Apple protocol implementation
rust-v4/crates/iphone-link-video/         Windows D3D11 video pipeline
rust-v4/crates/iphone-link-audio/         Windows WASAPI audio pipeline
handset/                                  Legacy Windows Python application
~~~

## License

GPL-3.0-or-later. See LICENSE.
