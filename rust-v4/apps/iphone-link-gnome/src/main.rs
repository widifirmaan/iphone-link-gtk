use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use adw::prelude::*;
use idevice::usbmuxd::{Connection, UsbmuxdAddr};
use iphone_link_apple::mirror::{self, BoundedNativeVideoQueue, NativeVideoEvent, NativeVideoSink};
use iphone_link_video::linux_decoder::{
    DecodedVideoFrame, FrameBufferPool, GStreamerVideoDecoder, VideoCodec, new_frame_buffer_pool,
    recycle_pooled_buffer,
};

mod device_manager;
mod diagnostics;
mod gnome51_ui;
#[allow(dead_code)]
#[path = "../../iphone-link-desktop/src/i18n.rs"]
mod i18n;
mod input_bridge;
#[allow(dead_code)]
#[path = "../../iphone-link-desktop/src/link_grabber.rs"]
mod link_grabber;
mod linux_clipboard;
#[allow(dead_code)]
mod linux_ocr;
#[allow(dead_code)]
#[path = "../../iphone-link-desktop/src/native_input.rs"]
mod native_input;
#[allow(dead_code, unused_imports)]
#[path = "../../iphone-link-desktop/src/ocr_engine.rs"]
mod ocr_engine;
mod settings;
mod tray;
#[allow(dead_code)]
#[path = "../../iphone-link-desktop/src/updater.rs"]
mod updater;
mod video_stage;

use input_bridge::{FrameGeometry, UiShortcutCommand};
use native_input::NativeInputConfig;

const USER_GITHUB_REPO_URL: &str = "https://github.com/widifirmaan/iphone-link-gtk";

fn escape_adw(text: &str) -> gtk::glib::GString {
    gtk::glib::markup_escape_text(text)
}

struct PooledFrameBytes {
    buf: Vec<u8>,
    pool: FrameBufferPool,
}

impl AsRef<[u8]> for PooledFrameBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.buf
    }
}

impl Drop for PooledFrameBytes {
    fn drop(&mut self) {
        let taken = std::mem::take(&mut self.buf);
        recycle_pooled_buffer(&self.pool, taken);
    }
}

thread_local! {
    static MIRROR_UI_PUMP: RefCell<Option<Rc<RefCell<dyn FnMut()>>>> = RefCell::new(None);
}

fn set_mirror_ui_pump(cb: Option<Rc<RefCell<dyn FnMut()>>>) {
    MIRROR_UI_PUMP.with(|slot| {
        *slot.borrow_mut() = cb;
    });
}

fn pump_mirror_ui_thread_local() {
    let cb = MIRROR_UI_PUMP.with(|slot| slot.borrow().clone());
    if let Some(cb) = cb {
        if let Ok(mut func) = cb.try_borrow_mut() {
            (func)();
        }
    }
}

fn request_mirror_ui_pump(wake_queued: &AtomicBool) {
    if !wake_queued.swap(true, Ordering::AcqRel) {
        gtk::glib::MainContext::default().invoke(|| {
            pump_mirror_ui_thread_local();
        });
    }
}

fn send_mirror_update(
    updates: &Sender<MirrorUpdate>,
    wake_queued: &AtomicBool,
    update: MirrorUpdate,
) {
    if updates.send(update).is_ok() {
        request_mirror_ui_pump(wake_queued);
    }
}

thread_local! {
    static BG_UI_PUMPS: RefCell<Vec<Rc<RefCell<dyn FnMut()>>>> = RefCell::new(Vec::new());
}

static BG_WAKE_QUEUED: AtomicBool = AtomicBool::new(false);

fn drain_bg_ui_pumps() {
    BG_WAKE_QUEUED.store(false, Ordering::SeqCst);
    let pumps = BG_UI_PUMPS.with(|list| list.borrow().clone());
    for pump in pumps {
        if let Ok(mut cb) = pump.try_borrow_mut() {
            (cb)();
        }
    }
}

pub(crate) fn wake_bg_ui_pumps() {
    if !BG_WAKE_QUEUED.swap(true, Ordering::AcqRel) {
        gtk::glib::MainContext::default().invoke(|| {
            drain_bg_ui_pumps();
        });
    }
}

fn register_bg_ui_pump(cb: impl FnMut() + 'static) {
    let wrapped: Rc<RefCell<dyn FnMut()>> = Rc::new(RefCell::new(cb));
    BG_UI_PUMPS.with(|list| list.borrow_mut().push(wrapped.clone()));
    if let Ok(mut f) = wrapped.try_borrow_mut() {
        (f)();
    }
}

fn replace_string_list(
    list: &gtk::StringList,
    row: &adw::ComboRow,
    items: &[&str],
    suppress: &Rc<Cell<bool>>,
) {
    let selected = row.selected();
    let count = list.n_items();
    suppress.set(true);
    list.splice(0, count, items);
    row.set_selected(selected.min(items.len().saturating_sub(1) as u32));
    suppress.set(false);
}
use settings::LinuxSettings;
use tray::{LinuxTrayHost, TrayEvent, TrayStateSnapshot};

static START_MINIMIZED: AtomicBool = AtomicBool::new(false);
static IPHONE_CLIPBOARD_SOURCE_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn resolve_airplay_hid_rotation_deg(
    airplay_native_landscape: bool,
    video_rotation_deg: u16,
) -> u32 {
    if airplay_native_landscape {
        match video_rotation_deg % 360 {
            90 => 0,
            0 => 270,
            180 => 90,
            270 => 180,
            _ => 0,
        }
    } else {
        u32::from(video_rotation_deg % 360)
    }
}

#[derive(Clone)]
struct DeviceSummary {
    udid: String,
    device_id: u32,
    name: String,
    model: String,
    ios_version: String,
    connection: &'static str,
    paired: bool,
    wifi_ip: Option<String>,
    wifi_paired: bool,
    wifi_reachable: bool,
}

enum ScanCommand {
    Refresh,
    ScanWifi,
    Stop,
}

enum MirrorCommand {
    StartUsb(String),
    StartWifi(String, Option<String>),
    SetUpWifi(String),
    Restart,
    Stop,
    Shutdown,
}

enum MirrorUpdate {
    Started(String),
    Stopped,
    Status(String),
    WifiConfigured(String),
    Error(String),
    Failed(String),
}

fn main() {
    if std::env::args().any(|arg| arg == "--device-check") {
        std::process::exit(run_device_check());
    }
    if std::env::args().any(|arg| arg == "--minimized" || arg == "--tray") {
        START_MINIMIZED.store(true, Ordering::SeqCst);
    }

    gnome51_ui::configure_desktop_backend_for_docking();

    let app = adw::Application::builder()
        .application_id("io.github.kelvindaniyar.iphone-link")
        .build();
    app.connect_activate(build_ui);
    app.run();
}

fn run_device_check() -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("USB_CHECK_ERROR: could not start async runtime: {error}");
            return 1;
        }
    };

    let mut empty_cache = std::collections::HashMap::new();
    match runtime.block_on(scan_devices_with_probe(false, true, &mut empty_cache)) {
        Ok((devices, usbmux_err)) => {
            if devices.is_empty() {
                if let Some(err) = usbmux_err {
                    eprintln!("USB_CHECK_ERROR: {err}");
                    return 1;
                }
            }
            println!("USB_CHECK_OK device_count={}", devices.len());
            for device in devices {
                println!(
                    "USB_DEVICE id={} transport={} paired={}",
                    device.device_id,
                    device.connection,
                    if device.paired { "yes" } else { "no" }
                );
            }
            0
        }
        Err(error) => {
            eprintln!("USB_CHECK_ERROR: {error}");
            1
        }
    }
}

fn build_ui(app: &adw::Application) {
    if let Some(existing) = app.active_window() {
        existing.present();
        return;
    }

    gnome51_ui::install_gnome51_css();

    let app_settings = Rc::new(RefCell::new(LinuxSettings::load_default()));
    {
        let s = app_settings.borrow();
        s.apply_to_backends();
        iphone_link_apple::airplay::apply_live_audio_config(
            Some(s.audio_volume),
            Some(&s.audio_buffer_preset),
            Some(s.lip_sync),
            Some(s.audio_muted),
        );
        iphone_link_apple::airplay::set_airplay_audio_muted(s.audio_muted);
        mirror::global_configure_audio(Some("pc"), None, None, None, None, None);
        mirror::global_apply_orientation(None, Some(false), None, None);
        let style = adw::StyleManager::default();
        style.set_color_scheme(if s.dark_mode {
            adw::ColorScheme::ForceDark
        } else {
            adw::ColorScheme::Default
        });
    }

    let selected_udid: Rc<RefCell<String>> =
        Rc::new(RefCell::new(app_settings.borrow().last_selected_udid.clone()));
    let active_transport: Rc<RefCell<String>> =
        Rc::new(RefCell::new(app_settings.borrow().transport.clone()));
    let mirror_active_flag = Rc::new(Cell::new(false));
    let mirror_active_shared = Arc::new(AtomicBool::new(false));
    let cross_shortcuts_flag = Rc::new(Cell::new(app_settings.borrow().cross_platform_shortcuts));
    let paste_pc_flag = Rc::new(Cell::new(app_settings.borrow().paste_pc_clipboard));
    let close_to_tray_flag = Rc::new(Cell::new(app_settings.borrow().close_to_tray));
    let lang_en_flag = Rc::new(Cell::new(app_settings.borrow().is_en()));
    let quitting_flag = Rc::new(Cell::new(false));
    let display_rotation_deg = Rc::new(Cell::new(0u16));
    let airplay_native_landscape = Arc::new(AtomicBool::new(false));
    let app_hold_guard: Rc<RefCell<Option<gtk::gio::ApplicationHoldGuard>>> =
        Rc::new(RefCell::new(Some(app.hold())));
    let inhibit_cookie: Rc<Cell<Option<u32>>> = Rc::new(Cell::new(None));
    let suppress_stealth_signal = Rc::new(Cell::new(false));
    let suppress_wake_lock_signal = Rc::new(Cell::new(false));
    let suppress_mute_signal = Rc::new(Cell::new(false));
    let pending_auto_stealth_sync = Arc::new(AtomicI8::new(-1));
    let suppress_landscape_signal = Rc::new(Cell::new(false));
    let suppress_combo_signal = Rc::new(Cell::new(false));
    let suppress_startup_signal = Rc::new(Cell::new(false));
    let iphone_clip_snapshot: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    let pin_saved_flag = Rc::new(Cell::new(false));

    let frame_geometry = Arc::new(Mutex::new(FrameGeometry {
        width: 0,
        height: 0,
        rotation_deg: 0,
        crop_top: app_settings.borrow().crop_top,
        crop_bottom: app_settings.borrow().crop_bottom,
        crop_left: app_settings.borrow().crop_left,
        crop_right: app_settings.borrow().crop_right,
        fit_mode_fill: false,
    }));

    // Toast + global status (single centered footer bar)
    let toast_overlay = adw::ToastOverlay::new();
    let status_message = gtk::Label::new(Some("www.widifirmaan.web.id"));
    status_message.set_xalign(0.5);
    status_message.set_hexpand(true);
    status_message.set_ellipsize(gtk::pango::EllipsizeMode::End);
    status_message.add_css_class("caption");
    status_message.add_css_class("dim-label");

    let (ui_shortcut_tx, ui_shortcut_rx) = mpsc::channel::<UiShortcutCommand>();
    let input_router = input_bridge::create_input_router(
        ui_shortcut_tx.clone(),
        NativeInputConfig {
            trackpad_speed_pct: app_settings.borrow().trackpad_speed,
            rotation_deg: 0,
            keyboard_enabled: app_settings.borrow().keyboard_enabled,
            airplay_no_hid: false,
        },
    );

    // Minimalist GNOME Header Bar (Back on Settings / Stop+Status left, Controls + Menu right)
    let content_header = adw::HeaderBar::builder()
        .show_start_title_buttons(true)
        .show_end_title_buttons(true)
        .build();
    let content_title = adw::WindowTitle::new("", "");
    content_header.set_title_widget(Some(&content_title));

    let back_to_mirror_btn = gtk::Button::from_icon_name("go-previous-symbolic");
    back_to_mirror_btn.set_tooltip_text(Some("Back to Mirror"));
    back_to_mirror_btn.add_css_class("flat");
    back_to_mirror_btn.set_visible(false);
    content_header.pack_start(&back_to_mirror_btn);

    let stop_mirror = gtk::Button::with_label("Stop");
    stop_mirror.set_tooltip_text(Some("Stop mirroring"));
    stop_mirror.add_css_class("destructive-action");
    stop_mirror.add_css_class("pill");
    stop_mirror.set_sensitive(false);
    stop_mirror.set_visible(false);
    content_header.pack_start(&stop_mirror);

    let refresh_devices_btn = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh_devices_btn.set_tooltip_text(Some("Refresh connected devices"));
    refresh_devices_btn.add_css_class("flat");
    refresh_devices_btn.add_css_class("gnome51-tab-refresh");
    refresh_devices_btn.set_valign(gtk::Align::Center);

    let primary_menu_btn = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .tooltip_text("Menu & controls")
        .build();
    primary_menu_btn.add_css_class("flat");
    content_header.pack_end(&primary_menu_btn);

    // Tab-style USB / Wi-Fi selector + refresh button live inside the discovery container
    let pathbar_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    pathbar_box.add_css_class("gnome51-pathbar");
    pathbar_box.set_hexpand(true);
    let usb_toggle = gtk::ToggleButton::with_label("USB");
    usb_toggle.set_hexpand(true);
    let wifi_toggle = gtk::ToggleButton::with_label("Wi-Fi");
    wifi_toggle.set_hexpand(true);
    wifi_toggle.set_group(Some(&usb_toggle));
    if app_settings.borrow().transport == "wifi" {
        wifi_toggle.set_active(true);
    } else {
        usb_toggle.set_active(true);
    }
    pathbar_box.append(&usb_toggle);
    pathbar_box.append(&wifi_toggle);

    let transport_tab_container = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    transport_tab_container.add_css_class("gnome51-transport-tabs");
    transport_tab_container.append(&pathbar_box);
    transport_tab_container.append(&refresh_devices_btn);

    // Hardware stage actions placed cleanly in bottom icon bar & More popover
    let build_menu_action_btn = |title: &str| -> (gtk::Button, gtk::Label) {
        let lbl = gtk::Label::new(Some(title));
        lbl.set_halign(gtk::Align::Start);
        lbl.set_xalign(0.0);
        lbl.set_hexpand(true);
        let btn = gtk::Button::builder().child(&lbl).build();
        btn.set_halign(gtk::Align::Fill);
        btn.add_css_class("flat");
        btn.add_css_class("gnome51-menu-btn");
        (btn, lbl)
    };
    let build_menu_toggle_row = |title: &str| -> (gtk::Box, gtk::Label, gtk::Switch) {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.add_css_class("gnome51-menu-toggle");
        let lbl = gtk::Label::new(Some(title));
        lbl.set_halign(gtk::Align::Start);
        lbl.set_xalign(0.0);
        lbl.set_hexpand(true);
        let sw = gtk::Switch::new();
        sw.set_valign(gtk::Align::Center);
        sw.set_sensitive(false);
        let click = gtk::GestureClick::new();
        click.connect_released({
            let sw = sw.clone();
            move |_, _, _, _| {
                if sw.is_sensitive() {
                    sw.set_active(!sw.is_active());
                }
            }
        });
        lbl.add_controller(click);
        row.append(&lbl);
        row.append(&sw);
        (row, lbl, sw)
    };
    let (restart_mirror_btn, restart_mirror_lbl) = build_menu_action_btn("Restart");
    restart_mirror_btn.set_tooltip_text(Some("Restart mirroring session"));
    restart_mirror_btn.set_sensitive(false);

    let quick_mute_btn = gtk::ToggleButton::new();
    quick_mute_btn.set_icon_name("audio-volume-muted-symbolic");
    quick_mute_btn.set_tooltip_text(Some("Mute / unmute PC audio (Alt+M)"));
    quick_mute_btn.add_css_class("gnome51-stage-icon");
    let init_muted = app_settings.borrow().audio_muted;
    quick_mute_btn.set_active(init_muted);
    if init_muted {
        quick_mute_btn.add_css_class("destructive-action");
    }

    let landscape_btn = gtk::ToggleButton::new();
    landscape_btn.set_icon_name("rotation-allowed-symbolic");
    landscape_btn.set_tooltip_text(Some("Toggle landscape orientation (Alt+H)"));
    landscape_btn.add_css_class("gnome51-stage-icon");

    let rotate_cycle_btn = gtk::Button::from_icon_name("object-rotate-right-symbolic");
    rotate_cycle_btn.set_tooltip_text(Some("Rotate display 90° clockwise"));
    rotate_cycle_btn.add_css_class("gnome51-stage-icon");

    let fullscreen_btn = gtk::ToggleButton::new();
    fullscreen_btn.set_icon_name("view-fullscreen-symbolic");
    fullscreen_btn.set_tooltip_text(Some("Toggle fullscreen (F11)"));
    fullscreen_btn.add_css_class("gnome51-stage-icon");

    // Clipboard HTTP receiver
    let (clipboard_updates_tx, clipboard_updates_rx) = mpsc::channel();
    let clipboard_server = Rc::new(RefCell::new(match linux_clipboard::ClipboardServer::start(
        clipboard_updates_tx,
    ) {
        Ok(server) => {
            if server.is_lan_reachable() {
                status_message.set_label("iPhone-to-PC Share Sheet clipboard receiver active.");
            } else {
                status_message.set_label("Clipboard receiver active (no LAN IP found).");
            }
            Some(server)
        }
        Err(error) => {
            status_message.set_label(&format!("Clipboard receiver unavailable: {error}"));
            None
        }
    }));
    linux_clipboard::attach_clipboard_updates(clipboard_updates_rx, status_message.clone());

    // Shared frame slots & channels
    let latest_frame: Arc<Mutex<Option<DecodedVideoFrame>>> = Arc::new(Mutex::new(None));
    let frame_pool = new_frame_buffer_pool();
    let mirror_ui_wake = Arc::new(AtomicBool::new(false));
    let (device_actions_tx, device_actions_rx) = mpsc::channel();

    // =========================================================================
    // PAGE 1: MIRROR (Device Discovery + Interactive Video Stage + Quick Nav)
    // =========================================================================
    let status_page = adw::StatusPage::new();
    status_page.add_css_class("compact");
    status_page.set_icon_name(Some("phone-symbolic"));
    status_page.set_title("Connect your iPhone");
    status_page.set_description(Some(
        "Connect via USB (unlock and tap Trust This Computer) or pair for Wi-Fi mirroring.",
    ));

    let device_list = gtk::ListBox::new();
    device_list.set_selection_mode(gtk::SelectionMode::None);
    device_list.set_valign(gtk::Align::Start);
    device_list.add_css_class("boxed-list");
    let device_list_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(260)
        .child(&device_list)
        .build();

    let discovery_stack = gtk::Stack::new();
    discovery_stack.set_vhomogeneous(false);
    discovery_stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    discovery_stack.set_transition_duration(160);
    discovery_stack.add_named(&status_page, Some("status"));
    discovery_stack.add_named(&device_list_scroll, Some("devices"));
    discovery_stack.set_visible_child_name("status");

    let devices_group = adw::PreferencesGroup::builder()
        .title("Connected Devices")
        .build();
    let add_device_btn = gtk::Button::new();
    let add_device_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    add_device_box.append(&gtk::Image::from_icon_name("list-add-symbolic"));
    let add_device_lbl = gtk::Label::new(Some("Add Device"));
    add_device_box.append(&add_device_lbl);
    add_device_btn.set_child(Some(&add_device_box));
    add_device_btn.add_css_class("flat");
    add_device_btn.set_tooltip_text(Some("Guided wizard to connect or pair a new iPhone"));
    devices_group.set_header_suffix(Some(&add_device_btn));
    devices_group.add(&discovery_stack);
    let wizard_hub = device_manager::DeviceWizardHub::new();

    let quick_connect_group = adw::PreferencesGroup::builder()
        .title(escape_adw("Wireless Setup"))
        .build();
    quick_connect_group.set_visible(app_settings.borrow().transport == "wifi");

    let wifi_tools_row = adw::ActionRow::builder()
        .title("Wi-Fi Pairing")
        .subtitle("Probe LAN or pair via USB")
        .build();
    let wifi_tools_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    wifi_tools_box.set_valign(gtk::Align::Center);
    let scan_wifi_btn = gtk::Button::with_label("Scan");
    scan_wifi_btn.set_tooltip_text(Some("Probe paired iPhones over local Wi-Fi mDNS/LAN"));
    let pair_wifi_btn = gtk::Button::with_label("Pair USB");
    pair_wifi_btn.set_tooltip_text(Some("Configure wireless pairing over USB first"));
    wifi_tools_box.append(&scan_wifi_btn);
    wifi_tools_box.append(&pair_wifi_btn);
    wifi_tools_row.add_suffix(&wifi_tools_box);
    quick_connect_group.add(&wifi_tools_row);

    let discovery_inner = gtk::Box::new(gtk::Orientation::Vertical, 18);
    discovery_inner.set_valign(gtk::Align::Start);
    discovery_inner.set_vexpand(true);
    discovery_inner.set_margin_top(12);
    discovery_inner.set_margin_bottom(8);
    discovery_inner.append(&transport_tab_container);
    discovery_inner.append(&devices_group);
    discovery_inner.append(&quick_connect_group);
    let discovery_box = adw::Clamp::builder()
        .maximum_size(560)
        .tightening_threshold(380)
        .child(&discovery_inner)
        .build();

    let preview = gtk::Picture::new();
    preview.set_hexpand(true);
    preview.set_vexpand(true);
    preview.set_size_request(180, 180);
    gnome51_ui::apply_picture_fit_mode(&preview, "edge_to_edge");
    preview.set_can_target(true);

    // Connecting stage overlay
    let connecting_card = gtk::Box::new(gtk::Orientation::Vertical, 12);
    connecting_card.set_halign(gtk::Align::Center);
    connecting_card.set_valign(gtk::Align::Center);
    connecting_card.set_margin_start(16);
    connecting_card.set_margin_end(16);
    connecting_card.add_css_class("card");
    connecting_card.add_css_class("gnome51-connecting-card");
    let conn_spinner = adw::Spinner::new();
    conn_spinner.set_size_request(36, 36);
    let conn_title = gtk::Label::new(Some("Connecting to iPhone..."));
    conn_title.add_css_class("title-3");
    let conn_detail = gtk::Label::new(Some("Preparing secure tunnel..."));
    conn_detail.add_css_class("dim-label");
    conn_detail.set_wrap(true);
    conn_detail.set_max_width_chars(34);
    let conn_progress = gtk::ProgressBar::new();
    conn_progress.set_size_request(200, -1);
    connecting_card.append(&conn_spinner);
    connecting_card.append(&conn_title);
    connecting_card.append(&conn_detail);
    connecting_card.append(&conn_progress);
    connecting_card.set_visible(false);

    // Anti-blank / error recovery banner
    let anti_blank_banner = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    anti_blank_banner.add_css_class("card");
    anti_blank_banner.set_margin_bottom(6);
    let anti_blank_icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
    anti_blank_icon.set_margin_start(10);
    let anti_blank_label = gtk::Label::new(Some("No video frames received yet."));
    anti_blank_label.set_hexpand(true);
    anti_blank_label.set_xalign(0.0);
    anti_blank_label.set_wrap(true);
    let anti_blank_dismiss_btn = gtk::Button::with_label("Dismiss");
    anti_blank_dismiss_btn.set_margin_end(8);
    anti_blank_dismiss_btn.set_margin_top(6);
    anti_blank_dismiss_btn.set_margin_bottom(6);
    anti_blank_banner.append(&anti_blank_icon);
    anti_blank_banner.append(&anti_blank_label);
    anti_blank_banner.append(&anti_blank_dismiss_btn);
    anti_blank_banner.set_visible(false);

    let stage_overlay = gtk::Overlay::new();
    stage_overlay.add_css_class("gnome51-stage");
    stage_overlay.set_overflow(gtk::Overflow::Hidden);
    stage_overlay.set_child(Some(&preview));
    stage_overlay.add_overlay(&connecting_card);
    stage_overlay.set_visible(true);
    stage_overlay.set_hexpand(true);
    stage_overlay.set_vexpand(true);

    // Lock stage aspect ratio dynamically to iPhone proportions
    let stage_aspect = gtk::AspectFrame::builder()
        .xalign(0.5)
        .yalign(0.5)
        .ratio(gnome51_ui::DEFAULT_IPHONE_ASPECT_RATIO as f32)
        .obey_child(false)
        .hexpand(true)
        .vexpand(true)
        .visible(false)
        .child(&stage_overlay)
        .build();

    // Quick Nav single-line icon-only bar below the stage
    let quick_nav_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    quick_nav_box.set_homogeneous(true);
    quick_nav_box.set_halign(gtk::Align::Center);
    quick_nav_box.set_visible(false);

    // Secondary hardware & stage actions inside the unified 3-dot menu (uniform left-aligned rows & toggles)
    let (wake_lock_menu_row, wake_lock_lbl, wake_lock_switch) = build_menu_toggle_row("Lock");
    let (mute_menu_row, mute_lbl, mute_switch) = build_menu_toggle_row("Mute");
    let (stealth_menu_row, stealth_quick_lbl, stealth_quick_switch) =
        build_menu_toggle_row("Stealth Dim");

    let mut hardware_buttons = Vec::new();
    let mut hid_btn_by_action: Vec<(&'static str, gtk::Button, Option<gtk::Label>)> = Vec::new();
    for (label, icon_opt, action) in [
        ("Back", Some("go-previous-symbolic"), "back"),
        ("Home", Some("go-home-symbolic"), "home"),
        ("Recent", Some("view-grid-symbolic"), "recent"),
        ("Control", Some("preferences-system-symbolic"), "control-center"),
        ("Notifications", None, "notifications"),
        ("Vol -", Some("audio-volume-low-symbolic"), "volume-down"),
        ("Vol +", Some("audio-volume-high-symbolic"), "volume-up"),
        ("Keyboard", None, "keyboard-toggle"),
    ] {
        let (btn, lbl_opt) = if let Some(icon) = icon_opt {
            let b = gtk::Button::from_icon_name(icon);
            b.add_css_class("gnome51-stage-icon");
            b.set_tooltip_text(Some(label));
            (b, None)
        } else {
            let (b, lbl) = build_menu_action_btn(label);
            (b, Some(lbl))
        };
        btn.set_sensitive(false);
        let status = status_message.clone();
        let rot_cell = display_rotation_deg.clone();
        let native_land_flag = airplay_native_landscape.clone();
        let geom = frame_geometry.clone();
        let router = input_router.clone();
        let land_btn = landscape_btn.clone();
        let suppress_land = suppress_landscape_signal.clone();
        let dev_tx = device_actions_tx.clone();
        btn.connect_clicked(move |_| {
            if matches!(action, "home" | "recent") {
                let (deg, _) = mirror::global_apply_orientation(
                    None,
                    None,
                    Some(if action == "home" { "home" } else { "recent" }),
                    None,
                );
                let clean_deg = (deg % 360) as u16;
                let native_land = native_land_flag.load(Ordering::Relaxed);
                let hid_rot = resolve_airplay_hid_rotation_deg(native_land, clean_deg);
                let is_land = if native_land {
                    clean_deg == 0 || clean_deg == 180
                } else {
                    clean_deg == 90 || clean_deg == 270
                };
                rot_cell.set(clean_deg);
                if let Ok(mut g) = geom.lock() {
                    g.rotation_deg = hid_rot;
                }
                router.update_config(|c| c.rotation_deg = hid_rot);
                iphone_link_apple::hid::set_active_rotation_deg(hid_rot);
                suppress_land.set(true);
                land_btn.set_active(is_land);
                suppress_land.set(false);
            }
            status.set_label(&format!("Sending {action} to iPhone..."));
            let tx = dev_tx.clone();
            let _ = thread::Builder::new()
                .name("iphone-quick-hid".to_string())
                .spawn(move || {
                    let result = match perform_device_action(action) {
                        Ok(true) => Ok(format!("{action} sent to iPhone.")),
                        Ok(false) => Err("HID control unavailable for this session/transport.".into()),
                        Err(error) => Err(error),
                    };
                    let _ = tx.send(DeviceActionUpdate {
                        action_id: usize::MAX,
                        result,
                    });
                    wake_bg_ui_pumps();
                });
        });
        hid_btn_by_action.push((action, btn.clone(), lbl_opt));
        hardware_buttons.push(btn);
    }

    // Single line: Full, Rotate, Landscape, Back, Home, Recent, Control, Vol -, Vol +, Mute (icons-only)
    let find_hid = |name: &str| -> gtk::Button {
        hid_btn_by_action
            .iter()
            .find(|(a, _, _)| *a == name)
            .map(|(_, b, _)| b.clone())
            .expect("registered hid button")
    };
    let find_hid_label = |name: &str| -> gtk::Label {
        hid_btn_by_action
            .iter()
            .find(|(a, _, _)| *a == name)
            .and_then(|(_, _, l)| l.clone())
            .expect("registered hid menu label")
    };
    let menu_notif_lbl = find_hid_label("notifications");
    let menu_kbd_lbl = find_hid_label("keyboard-toggle");

    quick_nav_box.append(&fullscreen_btn);
    quick_nav_box.append(&rotate_cycle_btn);
    quick_nav_box.append(&landscape_btn);
    quick_nav_box.append(&find_hid("back"));
    quick_nav_box.append(&find_hid("home"));
    quick_nav_box.append(&find_hid("recent"));
    quick_nav_box.append(&find_hid("control-center"));
    quick_nav_box.append(&find_hid("volume-down"));
    quick_nav_box.append(&find_hid("volume-up"));
    quick_nav_box.append(&quick_mute_btn);

    let more_controls_section = gtk::Box::new(gtk::Orientation::Vertical, 2);
    more_controls_section.append(&restart_mirror_btn);
    for extra_action in ["notifications", "keyboard-toggle"] {
        more_controls_section.append(&find_hid(extra_action));
    }
    more_controls_section.append(&wake_lock_menu_row);
    more_controls_section.append(&mute_menu_row);
    more_controls_section.append(&stealth_menu_row);
    more_controls_section.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    more_controls_section.set_visible(false);

    let (menu_prefs_btn, menu_prefs_lbl) = build_menu_action_btn("Preferences");
    let (menu_shortcuts_btn, menu_shortcuts_lbl) = build_menu_action_btn("Keyboard Shortcuts");
    let (menu_about_btn, menu_about_lbl) = build_menu_action_btn("About iPhone Link GTK");
    let (menu_quit_btn, menu_quit_lbl) = build_menu_action_btn("Quit");

    let unified_menu_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    unified_menu_box.set_width_request(210);
    unified_menu_box.set_margin_start(6);
    unified_menu_box.set_margin_end(6);
    unified_menu_box.set_margin_top(6);
    unified_menu_box.set_margin_bottom(6);
    unified_menu_box.append(&more_controls_section);
    unified_menu_box.append(&menu_prefs_btn);
    unified_menu_box.append(&menu_shortcuts_btn);
    unified_menu_box.append(&menu_about_btn);
    unified_menu_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    unified_menu_box.append(&menu_quit_btn);

    let unified_popover = gtk::Popover::builder().child(&unified_menu_box).build();
    primary_menu_btn.set_popover(Some(&unified_popover));

    // Mirror status syncs cleanly to the single bottom bar instead of creating a duplicate footer
    let mirror_status = gtk::Label::new(Some("Mirroring is idle."));
    mirror_status.connect_label_notify({
        let status = status_message.clone();
        move |lbl| {
            status.set_label(&lbl.label());
        }
    });

    let mirror_page = gtk::Box::new(gtk::Orientation::Vertical, 10);
    mirror_page.set_margin_start(14);
    mirror_page.set_margin_end(14);
    mirror_page.set_margin_top(8);
    mirror_page.set_margin_bottom(8);
    mirror_page.append(&anti_blank_banner);
    mirror_page.append(&discovery_box);
    mirror_page.append(&stage_aspect);
    mirror_page.append(&quick_nav_box);

    // =========================================================================
    // PAGE 2: SETTINGS, PRIVACY, DIAGNOSTICS & UPDATES
    // =========================================================================
    let settings_page = adw::PreferencesPage::new();

    let display_group = adw::PreferencesGroup::builder()
        .title(escape_adw("Display & Stream"))
        .build();
    let profile_model = gtk::StringList::new(&["Auto", "iPhone", "iPad"]);
    let profile_row = adw::ComboRow::builder()
        .title("Device aspect profile")
        .model(&profile_model)
        .selected(match app_settings.borrow().device_profile.as_str() {
            "iphone" => 1,
            "ipad" => 2,
            _ => 0,
        })
        .build();
    display_group.add(&profile_row);

    let crop_row = adw::ActionRow::builder()
        .title("Edge crop (0–24 px)")
        .subtitle("Top / Bottom / Left / Right")
        .build();
    let crop_top_spin = gtk::SpinButton::with_range(0.0, 24.0, 1.0);
    let crop_bottom_spin = gtk::SpinButton::with_range(0.0, 24.0, 1.0);
    let crop_left_spin = gtk::SpinButton::with_range(0.0, 24.0, 1.0);
    let crop_right_spin = gtk::SpinButton::with_range(0.0, 24.0, 1.0);
    crop_top_spin.set_value(f64::from(app_settings.borrow().crop_top));
    crop_bottom_spin.set_value(f64::from(app_settings.borrow().crop_bottom));
    crop_left_spin.set_value(f64::from(app_settings.borrow().crop_left));
    crop_right_spin.set_value(f64::from(app_settings.borrow().crop_right));
    let crop_reset_btn = gtk::Button::with_label("Reset");
    for w in [&crop_top_spin, &crop_bottom_spin, &crop_left_spin, &crop_right_spin] {
        w.set_width_chars(2);
        prevent_spin_scroll_when_unfocused(w);
    }
    display_group.add(&crop_row);
    display_group.add(&gnome51_ui::build_action_strip_row(
        &[
            crop_top_spin.upcast_ref(),
            crop_bottom_spin.upcast_ref(),
            crop_left_spin.upcast_ref(),
            crop_right_spin.upcast_ref(),
            crop_reset_btn.upcast_ref(),
        ],
        5,
    ));
    settings_page.add(&display_group);

    let appearance_group = adw::PreferencesGroup::builder()
        .title(escape_adw("Appearance & Behavior"))
        .build();
    let dark_mode_row = adw::ActionRow::builder()
        .title("Dark appearance")
        .build();
    let dark_mode_switch = gtk::Switch::new();
    dark_mode_switch.set_valign(gtk::Align::Center);
    dark_mode_switch.set_active(app_settings.borrow().dark_mode);
    dark_mode_row.add_suffix(&dark_mode_switch);
    dark_mode_row.set_activatable_widget(Some(&dark_mode_switch));
    appearance_group.add(&dark_mode_row);

    let lang_model = gtk::StringList::new(&["English", "Bahasa Indonesia"]);
    let lang_row = adw::ComboRow::builder()
        .title("Language")
        .model(&lang_model)
        .selected(if app_settings.borrow().language == "id" {
            1
        } else {
            0
        })
        .build();
    appearance_group.add(&lang_row);

    let close_to_tray_row = adw::ActionRow::builder()
        .title("Close window hides to system tray")
        .build();
    let close_to_tray_switch = gtk::Switch::new();
    close_to_tray_switch.set_valign(gtk::Align::Center);
    close_to_tray_switch.set_active(app_settings.borrow().close_to_tray);
    close_to_tray_row.add_suffix(&close_to_tray_switch);
    close_to_tray_row.set_activatable_widget(Some(&close_to_tray_switch));
    appearance_group.add(&close_to_tray_row);

    let launch_startup_row = adw::ActionRow::builder()
        .title("Launch on system startup")
        .subtitle("Start minimized to system tray via XDG autostart")
        .build();
    let launch_startup_switch = gtk::Switch::new();
    launch_startup_switch.set_valign(gtk::Align::Center);
    let initial_autostart =
        LinuxSettings::is_xdg_autostart_enabled() || app_settings.borrow().launch_on_startup;
    app_settings.borrow_mut().launch_on_startup = initial_autostart;
    launch_startup_switch.set_active(initial_autostart);
    launch_startup_row.add_suffix(&launch_startup_switch);
    launch_startup_row.set_activatable_widget(Some(&launch_startup_switch));
    appearance_group.add(&launch_startup_row);

    let reset_window_row = adw::ActionRow::builder()
        .title("Window layout")
        .build();
    let reset_window_btn = gtk::Button::with_label("Reset window size");
    reset_window_btn.set_valign(gtk::Align::Center);
    reset_window_row.add_suffix(&reset_window_btn);
    appearance_group.add(&reset_window_row);
    settings_page.add(&appearance_group);

    let privacy_group = adw::PreferencesGroup::builder()
        .title(escape_adw("PIN, Stealth & Privacy"))
        .build();
    let passcode_row = adw::ActionRow::builder()
        .title("iPhone passcode (4–8 digits)")
        .subtitle("Stored in GNOME Secret Service")
        .build();
    let passcode_entry = gtk::PasswordEntry::new();
    passcode_entry.set_show_peek_icon(true);
    passcode_entry.set_placeholder_text(Some("PIN"));
    passcode_entry.set_valign(gtk::Align::Center);
    passcode_entry.set_width_chars(10);
    let save_pin_btn = gtk::Button::with_label("Save");
    save_pin_btn.set_valign(gtk::Align::Center);
    let remove_pin_btn = gtk::Button::with_label("Remove");
    remove_pin_btn.set_valign(gtk::Align::Center);
    let wake_unlock_btn = gtk::Button::with_label("Wake + Unlock");
    wake_unlock_btn.set_valign(gtk::Align::Center);
    passcode_row.add_suffix(&passcode_entry);
    privacy_group.add(&passcode_row);
    privacy_group.add(&gnome51_ui::build_action_strip_row(
        &[
            save_pin_btn.upcast_ref(),
            remove_pin_btn.upcast_ref(),
            wake_unlock_btn.upcast_ref(),
        ],
        3,
    ));

    let stealth_row = adw::ActionRow::builder()
        .title(escape_adw("Stealth dim & privacy data"))
        .subtitle("Minimum iPhone screen brightness during mirroring")
        .build();
    let dim_iphone_btn = gtk::Button::with_label("Stealth dim");
    let restore_iphone_btn = gtk::Button::with_label("Restore brightness");
    let wipe_privacy_btn = gtk::Button::with_label("Wipe privacy data");
    wipe_privacy_btn.add_css_class("destructive-action");
    privacy_group.add(&stealth_row);
    privacy_group.add(&gnome51_ui::build_action_strip_row(
        &[
            dim_iphone_btn.upcast_ref(),
            restore_iphone_btn.upcast_ref(),
            wipe_privacy_btn.upcast_ref(),
        ],
        2,
    ));

    let auto_unlock_row = adw::ActionRow::builder()
        .title("Auto-unlock on connect")
        .subtitle("Wakes and unlocks with saved Secret Service PIN once HID is active")
        .build();
    let auto_unlock_switch = gtk::Switch::new();
    auto_unlock_switch.set_valign(gtk::Align::Center);
    auto_unlock_switch.set_active(app_settings.borrow().auto_unlock_on_connect);
    auto_unlock_row.add_suffix(&auto_unlock_switch);
    auto_unlock_row.set_activatable_widget(Some(&auto_unlock_switch));
    privacy_group.add(&auto_unlock_row);

    let auto_stealth_row = adw::ActionRow::builder()
        .title("Auto Stealth Dim on connect")
        .subtitle("Dims iPhone screen brightness automatically once mirroring is connected")
        .build();
    let auto_stealth_switch = gtk::Switch::new();
    auto_stealth_switch.set_valign(gtk::Align::Center);
    auto_stealth_switch.set_active(app_settings.borrow().auto_stealth_on_connect);
    auto_stealth_row.add_suffix(&auto_stealth_switch);
    auto_stealth_row.set_activatable_widget(Some(&auto_stealth_switch));
    privacy_group.add(&auto_stealth_row);

    let auto_lock_row = adw::ActionRow::builder()
        .title("Auto-lock iPhone on disconnect")
        .subtitle("Restores brightness and locks iPhone when stopping or closing")
        .build();
    let auto_lock_switch = gtk::Switch::new();
    auto_lock_switch.set_valign(gtk::Align::Center);
    auto_lock_switch.set_active(app_settings.borrow().auto_lock_on_disconnect);
    auto_lock_row.add_suffix(&auto_lock_switch);
    auto_lock_row.set_activatable_widget(Some(&auto_lock_switch));
    privacy_group.add(&auto_lock_row);

    let restore_steps_row = adw::ActionRow::builder()
        .title("Brightness restore steps (1–16)")
        .subtitle("Steps applied when restoring iPhone brightness after Stealth Dim")
        .build();
    let restore_steps_spin = gtk::SpinButton::with_range(1.0, 16.0, 1.0);
    restore_steps_spin.set_valign(gtk::Align::Center);
    restore_steps_spin.set_value(f64::from(app_settings.borrow().restore_steps));
    prevent_spin_scroll_when_unfocused(&restore_steps_spin);
    restore_steps_row.add_suffix(&restore_steps_spin);
    privacy_group.add(&restore_steps_row);
    settings_page.add(&privacy_group);

    // 5-Point Diagnostics & AMFI Developer Mode
    let diag_group = adw::PreferencesGroup::builder()
        .title(escape_adw("Diagnostics & iOS Developer Mode"))
        .build();
    let diag_rows: Rc<Vec<(adw::ActionRow, gtk::Image)>> = Rc::new(
        (0..5)
            .map(|_| {
                let row = adw::ActionRow::builder().title("Checking...").build();
                let icon = gtk::Image::from_icon_name("content-loading-symbolic");
                row.add_prefix(&icon);
                diag_group.add(&row);
                (row, icon)
            })
            .collect(),
    );
    let diag_actions_row = adw::ActionRow::builder()
        .title(escape_adw("Diagnostic & AMFI tools"))
        .build();
    let unlock_devmode_btn = gtk::Button::with_label("Unlock Developer Mode");
    let refresh_diag_btn = gtk::Button::with_label("Refresh");
    let copy_diag_btn = gtk::Button::with_label("Copy Zero-PII Log");
    let copy_fixes_btn = gtk::Button::with_label("Copy Setup Fixes");
    diag_group.add(&diag_actions_row);
    diag_group.add(&gnome51_ui::build_action_strip_row(
        &[
            unlock_devmode_btn.upcast_ref(),
            refresh_diag_btn.upcast_ref(),
            copy_diag_btn.upcast_ref(),
            copy_fixes_btn.upcast_ref(),
        ],
        2,
    ));
    settings_page.add(&diag_group);

    // Software Updates
    let update_group = adw::PreferencesGroup::builder()
        .title("Software Updates")
        .build();
    let channel_model = gtk::StringList::new(&["Stable", "Beta"]);
    let update_channel_row = adw::ComboRow::builder()
        .title("Release channel")
        .model(&channel_model)
        .selected(if app_settings.borrow().update_channel == "beta" {
            1
        } else {
            0
        })
        .build();
    update_group.add(&update_channel_row);

    let auto_update_row = adw::ActionRow::builder()
        .title("Check for updates automatically")
        .build();
    let auto_update_switch = gtk::Switch::new();
    auto_update_switch.set_valign(gtk::Align::Center);
    auto_update_switch.set_active(app_settings.borrow().auto_check_update);
    auto_update_row.add_suffix(&auto_update_switch);
    auto_update_row.set_activatable_widget(Some(&auto_update_switch));
    update_group.add(&auto_update_row);

    let update_status_row = adw::ActionRow::builder()
        .title(&format!("iPhone Link GTK v{}", updater::CURRENT_VERSION))
        .subtitle("Ready to check for AppImage updates on GitHub")
        .build();
    let check_update_btn = gtk::Button::with_label("Check now");
    let open_release_btn = gtk::Button::with_label("Download AppImage");
    open_release_btn.set_sensitive(false);
    update_group.add(&update_status_row);
    update_group.add(&gnome51_ui::build_action_strip_row(
        &[check_update_btn.upcast_ref(), open_release_btn.upcast_ref()],
        2,
    ));
    settings_page.add(&update_group);

    // =========================================================================
    // MINIMALIST GNOME 51 COMPANION SHELL (Single-Pane ToolbarView, No Sidebar)
    // =========================================================================
    let views = gtk::Stack::new();
    views.set_hhomogeneous(false);
    views.set_transition_type(gtk::StackTransitionType::Crossfade);
    views.set_transition_duration(180);
    views.set_vexpand(true);
    views.add_named(&mirror_page, Some("mirror"));
    views.add_named(&settings_page, Some("settings"));
    views.set_visible_child_name("mirror");

    let bottom_status_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    bottom_status_bar.add_css_class("gnome51-bottom-bar");
    bottom_status_bar.append(&status_message);

    let content_toolbar = adw::ToolbarView::new();
    content_toolbar.add_css_class("gnome51-content-pane");
    content_toolbar.set_top_bar_style(adw::ToolbarStyle::Flat);
    content_toolbar.add_top_bar(&content_header);
    content_toolbar.set_content(Some(&views));
    content_toolbar.add_bottom_bar(&bottom_status_bar);

    toast_overlay.set_child(Some(&content_toolbar));

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("iPhone Link GTK")
        .resizable(false)
        .content(&toast_overlay)
        .build();
    let initial_aspect = gnome51_ui::resolve_profile_aspect_ratio(
        &app_settings.borrow().device_profile,
        gnome51_ui::DEFAULT_IPHONE_ASPECT_RATIO,
    );
    let initial_area = gnome51_ui::query_monitor_work_area(None);
    if let Some(area) = initial_area {
        let (init_w, init_h) = gnome51_ui::compute_companion_window_size(area, initial_aspect);
        window.set_size_request(init_w, init_h);
        window.set_default_size(init_w, init_h);
    } else {
        let (init_min_w, init_min_h) = gnome51_ui::compute_dynamic_min_size(None);
        window.set_size_request(init_min_w, init_min_h);
    }
    window.add_css_class("view");
    window.add_css_class("gnome51-window");

    // Dynamically match active monitor remaining height (preserving dock & topbar) & dock right
    let snapped_on_startup = Rc::new(Cell::new(false));
    window.connect_map({
        let snapped = snapped_on_startup.clone();
        let settings = app_settings.clone();
        move |win| {
            if snapped.replace(true) {
                return;
            }
            let win_ref = win.clone();
            let startup_aspect = gnome51_ui::resolve_profile_aspect_ratio(
                &settings.borrow().device_profile,
                gnome51_ui::DEFAULT_IPHONE_ASPECT_RATIO,
            );
            gtk::glib::timeout_add_local_once(Duration::from_millis(60), move || {
                if let Some(area) = gnome51_ui::query_monitor_work_area(Some(&win_ref)) {
                    let (target_w, target_h) =
                        gnome51_ui::compute_companion_window_size(area, startup_aspect);
                    gnome51_ui::apply_locked_window_size(&win_ref, area, target_w, target_h);
                }
            });
        }
    });

    let switch_page: Rc<dyn Fn(&str)> = {
        let views = views.clone();
        let content_title = content_title.clone();
        let lang = lang_en_flag.clone();
        let back_btn = back_to_mirror_btn.clone();
        let stop_btn = stop_mirror.clone();
        let menu_btn = primary_menu_btn.clone();
        let mirror_active = mirror_active_flag.clone();
        Rc::new(move |page_id: &str| {
            views.set_visible_child_name(page_id);
            let on_settings = page_id == "settings";
            back_btn.set_visible(on_settings);
            menu_btn.set_visible(!on_settings);
            if on_settings {
                stop_btn.set_visible(false);
                content_title.set_title(gnome51_ui::page_title("settings", lang.get()));
            } else {
                let active = mirror_active.get();
                stop_btn.set_visible(active);
                content_title.set_title("");
            }
        })
    };

    back_to_mirror_btn.connect_clicked({
        let switch = switch_page.clone();
        move |_| switch("mirror")
    });

    // =========================================================================
    // WIRE ALL SIGNALS, SETTINGS, DIAGNOSTICS, UPDATER, INPUT, TRAY, MIRROR
    // =========================================================================
    let show_toast = {
        let overlay = toast_overlay.clone();
        Rc::new(move |msg: &str| {
            let toast = adw::Toast::new(msg);
            toast.set_timeout(3);
            overlay.add_toast(toast);
        })
    };

    // Window SimpleActions & unified menu button bindings
    {
        let action_prefs = gtk::gio::SimpleAction::new("preferences", None);
        action_prefs.connect_activate({
            let switch = switch_page.clone();
            move |_, _| {
                switch("settings");
            }
        });
        menu_prefs_btn.connect_clicked({
            let pop = unified_popover.clone();
            let act = action_prefs.clone();
            move |_| {
                pop.popdown();
                act.activate(None);
            }
        });
        window.add_action(&action_prefs);

        let action_shortcuts = gtk::gio::SimpleAction::new("shortcuts", None);
        action_shortcuts.connect_activate({
            let win = window.clone();
            let lang = lang_en_flag.clone();
            move |_, _| {
                gnome51_ui::present_shortcuts_dialog(&win, lang.get());
            }
        });
        menu_shortcuts_btn.connect_clicked({
            let pop = unified_popover.clone();
            let act = action_shortcuts.clone();
            move |_| {
                pop.popdown();
                act.activate(None);
            }
        });
        window.add_action(&action_shortcuts);

        let action_about = gtk::gio::SimpleAction::new("about", None);
        action_about.connect_activate({
            let win = window.clone();
            move |_, _| {
                gnome51_ui::present_about_dialog(
                    &win,
                    updater::CURRENT_VERSION,
                    USER_GITHUB_REPO_URL,
                );
            }
        });
        menu_about_btn.connect_clicked({
            let pop = unified_popover.clone();
            let act = action_about.clone();
            move |_| {
                pop.popdown();
                act.activate(None);
            }
        });
        window.add_action(&action_about);

        let action_quit = gtk::gio::SimpleAction::new("quit", None);
        action_quit.connect_activate({
            let win = window.clone();
            let quitting = quitting_flag.clone();
            move |_, _| {
                quitting.set(true);
                win.close();
            }
        });
        menu_quit_btn.connect_clicked({
            let pop = unified_popover.clone();
            let act = action_quit.clone();
            move |_| {
                pop.popdown();
                act.activate(None);
            }
        });
        window.add_action(&action_quit);
    }

    // Helper to save settings
    let persist_settings = {
        let settings = app_settings.clone();
        Rc::new(move || {
            if let Err(err) = settings.borrow().save_default() {
                eprintln!("{err}");
            }
        })
    };

    // Cached scan snapshot & tab-rerender callback hook (populated right after attach_scan_updates)
    let rerender_scan_tabs: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));

    // Theme & Language & Close-to-tray
    dark_mode_switch.connect_active_notify({
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        move |sw| {
            let dark = sw.is_active();
            adw::StyleManager::default().set_color_scheme(if dark {
                adw::ColorScheme::ForceDark
            } else {
                adw::ColorScheme::Default
            });
            settings.borrow_mut().dark_mode = dark;
            persist();
        }
    });

    let apply_language_copy = {
        let lang_en_flag = lang_en_flag.clone();
        let pin_saved = pin_saved_flag.clone();
        let views = views.clone();
        let content_title = content_title.clone();
        let back_to_mirror_btn = back_to_mirror_btn.clone();
        let primary_menu_btn = primary_menu_btn.clone();
        let menu_prefs_lbl = menu_prefs_lbl.clone();
        let menu_shortcuts_lbl = menu_shortcuts_lbl.clone();
        let menu_about_lbl = menu_about_lbl.clone();
        let menu_quit_lbl = menu_quit_lbl.clone();
        let fullscreen_btn = fullscreen_btn.clone();
        let rotate_cycle_btn = rotate_cycle_btn.clone();
        let quick_mute_btn = quick_mute_btn.clone();
        let landscape_btn = landscape_btn.clone();
        let status_page = status_page.clone();
        let devices_group = devices_group.clone();
        let add_device_btn = add_device_btn.clone();
        let add_device_lbl = add_device_lbl.clone();
        let quick_connect_group = quick_connect_group.clone();
        let wifi_tools_row = wifi_tools_row.clone();
        let stop_mirror = stop_mirror.clone();
        let restart_mirror_btn = restart_mirror_btn.clone();
        let restart_mirror_lbl = restart_mirror_lbl.clone();
        let menu_notif_lbl = menu_notif_lbl.clone();
        let menu_kbd_lbl = menu_kbd_lbl.clone();
        let wake_lock_lbl = wake_lock_lbl.clone();
        let mute_lbl = mute_lbl.clone();
        let scan_wifi_btn = scan_wifi_btn.clone();
        let pair_wifi_btn = pair_wifi_btn.clone();
        let stealth_quick_lbl = stealth_quick_lbl.clone();
        let display_group = display_group.clone();
        let profile_row = profile_row.clone();
        let crop_row = crop_row.clone();
        let appearance_group = appearance_group.clone();
        let dark_mode_row = dark_mode_row.clone();
        let lang_row = lang_row.clone();
        let close_to_tray_row = close_to_tray_row.clone();
        let privacy_group = privacy_group.clone();
        let passcode_row = passcode_row.clone();
        let save_pin_btn = save_pin_btn.clone();
        let remove_pin_btn = remove_pin_btn.clone();
        let wake_unlock_btn = wake_unlock_btn.clone();
        let stealth_row = stealth_row.clone();
        let dim_iphone_btn = dim_iphone_btn.clone();
        let restore_iphone_btn = restore_iphone_btn.clone();
        let wipe_privacy_btn = wipe_privacy_btn.clone();
        let diag_group = diag_group.clone();
        let diag_actions_row = diag_actions_row.clone();
        let unlock_devmode_btn = unlock_devmode_btn.clone();
        let refresh_diag_btn = refresh_diag_btn.clone();
        let copy_diag_btn = copy_diag_btn.clone();
        let update_group = update_group.clone();
        let update_channel_row = update_channel_row.clone();
        let channel_model = channel_model.clone();
        let auto_update_row = auto_update_row.clone();
        let update_status_row = update_status_row.clone();
        let check_update_btn = check_update_btn.clone();
        let open_release_btn = open_release_btn.clone();
        let profile_model = profile_model.clone();
        let suppress_combo = suppress_combo_signal.clone();
        let anti_blank_dismiss_btn = anti_blank_dismiss_btn.clone();
        let reset_window_row = reset_window_row.clone();
        let reset_window_btn = reset_window_btn.clone();
        let launch_startup_row = launch_startup_row.clone();
        let restore_steps_row = restore_steps_row.clone();
        let auto_unlock_row = auto_unlock_row.clone();
        let auto_stealth_row = auto_stealth_row.clone();
        let auto_lock_row = auto_lock_row.clone();
        let copy_fixes_btn = copy_fixes_btn.clone();
        let mirror_status = mirror_status.clone();
        let mirror_active = mirror_active_flag.clone();
        let hardware_buttons = hardware_buttons.clone();

        Rc::new(move |en: bool| {
            lang_en_flag.set(en);
            let hw_en = [
                "Back",
                "Home",
                "Recent",
                "Control Center",
                "Notifications",
                "Volume -",
                "Volume +",
                "Keyboard",
            ];
            let hw_id = [
                "Kembali",
                "Beranda",
                "Terbaru",
                "Pusat Kontrol",
                "Notifikasi",
                "Volume -",
                "Volume +",
                "Keyboard",
            ];
            let hw_labels = if en { &hw_en } else { &hw_id };
            for (btn, lbl) in hardware_buttons.iter().zip(hw_labels.iter()) {
                btn.set_tooltip_text(Some(lbl));
            }

            if views.visible_child_name().as_deref() == Some("settings") {
                content_title.set_title(gnome51_ui::page_title("settings", en));
            }
            back_to_mirror_btn.set_tooltip_text(Some(if en {
                "Back to Mirror"
            } else {
                "Kembali ke Layar"
            }));
            menu_prefs_lbl.set_label(if en { "Preferences" } else { "Pengaturan" });
            menu_shortcuts_lbl.set_label(if en {
                "Keyboard Shortcuts"
            } else {
                "Pintasan Keyboard"
            });
            menu_about_lbl.set_label(if en {
                "About iPhone Link GTK"
            } else {
                "Tentang iPhone Link GTK"
            });
            menu_quit_lbl.set_label(if en { "Quit" } else { "Keluar" });
            primary_menu_btn.set_tooltip_text(Some(if en {
                "Menu & controls"
            } else {
                "Menu & kontrol"
            }));
            fullscreen_btn.set_tooltip_text(Some(if en {
                "Toggle fullscreen (F11)"
            } else {
                "Layar penuh (F11)"
            }));
            rotate_cycle_btn.set_tooltip_text(Some(if en {
                "Rotate display 90° clockwise"
            } else {
                "Putar tampilan 90° searah jarum jam"
            }));
            quick_mute_btn.set_tooltip_text(Some(if en {
                "Mute / unmute PC audio (Alt+M)"
            } else {
                "Bisukan / aktifkan audio PC (Alt+M)"
            }));
            landscape_btn.set_tooltip_text(Some(if en {
                "Toggle landscape orientation (Alt+H)"
            } else {
                "Mode lanskap (Alt+H)"
            }));

            if en {
                devices_group.set_title(&escape_adw("Connected Devices"));
                add_device_lbl.set_label("Add Device");
                add_device_btn.set_tooltip_text(Some("Guided wizard to connect or pair a new iPhone"));
                quick_connect_group.set_title(&escape_adw("Wireless Setup"));
                wifi_tools_row.set_title(&escape_adw("Wi-Fi Pairing"));
                wifi_tools_row.set_subtitle(&escape_adw("Probe LAN or pair via USB"));
                status_page.set_title("Connect your iPhone");
                status_page.set_description(Some(
                    "Connect via USB (unlock and tap Trust This Computer) or pair for Wi-Fi mirroring.",
                ));
                stop_mirror.set_label("Stop");
                restart_mirror_lbl.set_label("Restart");
                restart_mirror_btn.set_tooltip_text(Some("Restart mirroring session"));
                menu_notif_lbl.set_label("Notifications");
                menu_kbd_lbl.set_label("Keyboard");
                wake_lock_lbl.set_label("Lock");
                mute_lbl.set_label("Mute");
                scan_wifi_btn.set_label("Scan");
                pair_wifi_btn.set_label("Pair USB");
                anti_blank_dismiss_btn.set_label("Dismiss");
                stealth_quick_lbl.set_label("Stealth Dim");
                if !mirror_active.get() {
                    mirror_status.set_label("Idle — select a paired iPhone");
                }
                display_group.set_title(&escape_adw("Display & Stream"));
                profile_row.set_title(&escape_adw("Device aspect profile"));
                replace_string_list(
                    &profile_model,
                    &profile_row,
                    &["Auto", "iPhone", "iPad"],
                    &suppress_combo,
                );
                crop_row.set_title(&escape_adw("Edge crop (0–24 px)"));
                crop_row.set_subtitle(&escape_adw("Top / Bottom / Left / Right"));
                appearance_group.set_title(&escape_adw("Appearance & Behavior"));
                dark_mode_row.set_title(&escape_adw("Dark appearance"));
                lang_row.set_title(&escape_adw("Language"));
                close_to_tray_row.set_title(&escape_adw("Close window hides to system tray"));
                launch_startup_row.set_title(&escape_adw("Launch on system startup"));
                launch_startup_row.set_subtitle(&escape_adw(
                    "Start minimized to system tray via XDG autostart",
                ));
                reset_window_row.set_title(&escape_adw("Window layout"));
                reset_window_btn.set_label("Reset window size");
                privacy_group.set_title(&escape_adw("PIN, Stealth & Privacy"));
                passcode_row.set_title(&escape_adw("iPhone passcode (4–8 digits)"));
                passcode_row.set_subtitle(&escape_adw(if pin_saved.get() {
                    "PIN saved in GNOME Secret Service"
                } else {
                    "Not saved yet (stored in GNOME Secret Service)"
                }));
                save_pin_btn.set_label("Save");
                remove_pin_btn.set_label("Remove");
                wake_unlock_btn.set_label("Wake + Unlock");
                stealth_row.set_title(&escape_adw("Stealth dim & privacy data"));
                stealth_row.set_subtitle(&escape_adw(
                    "Minimum iPhone screen brightness during mirroring",
                ));
                dim_iphone_btn.set_label("Stealth dim");
                restore_iphone_btn.set_label("Restore brightness");
                wipe_privacy_btn.set_label("Wipe privacy data");
                auto_unlock_row.set_title(&escape_adw("Auto-unlock on connect"));
                auto_unlock_row.set_subtitle(&escape_adw(
                    "Wakes and unlocks with saved Secret Service PIN once HID is active",
                ));
                auto_stealth_row.set_title(&escape_adw("Auto Stealth Dim on connect"));
                auto_stealth_row.set_subtitle(&escape_adw(
                    "Dims iPhone screen brightness automatically once mirroring is connected",
                ));
                auto_lock_row.set_title(&escape_adw("Auto-lock iPhone on disconnect"));
                auto_lock_row.set_subtitle(&escape_adw(
                    "Restores brightness and locks iPhone when stopping or closing",
                ));
                restore_steps_row.set_title(&escape_adw("Brightness restore steps (1–16)"));
                restore_steps_row.set_subtitle(&escape_adw(
                    "Steps applied when restoring iPhone brightness after Stealth Dim",
                ));
                diag_group.set_title(&escape_adw("Diagnostics & iOS Developer Mode"));
                diag_actions_row.set_title(&escape_adw("Diagnostic & AMFI tools"));
                unlock_devmode_btn.set_label("Unlock Developer Mode");
                refresh_diag_btn.set_label("Refresh");
                copy_diag_btn.set_label("Copy Zero-PII Log");
                copy_fixes_btn.set_label("Copy Setup Fixes");
                update_group.set_title(&escape_adw("Software Updates"));
                update_channel_row.set_title(&escape_adw("Release channel"));
                replace_string_list(
                    &channel_model,
                    &update_channel_row,
                    &["Stable", "Beta"],
                    &suppress_combo,
                );
                auto_update_row.set_title(&escape_adw("Check for updates automatically"));
                update_status_row.set_subtitle(&escape_adw(
                    "Ready to check for AppImage updates on GitHub",
                ));
                check_update_btn.set_label("Check now");
                open_release_btn.set_label("Download AppImage");
            } else {
                devices_group.set_title(&escape_adw("Perangkat Terhubung"));
                add_device_lbl.set_label("Tambah");
                add_device_btn.set_tooltip_text(Some("Panduan langkah demi langkah tambah iPhone baru"));
                quick_connect_group.set_title(&escape_adw("Pengaturan Nirkabel"));
                wifi_tools_row.set_title(&escape_adw("Pairing Wi-Fi"));
                wifi_tools_row.set_subtitle(&escape_adw("Pindai LAN atau pasangkan via USB"));
                status_page.set_title("Hubungkan iPhone Anda");
                status_page.set_description(Some(
                    "Sambungkan via USB (buka kunci & ketuk Percayai Komputer Ini) atau pasangkan untuk mirroring Wi-Fi.",
                ));
                stop_mirror.set_label("Berhenti");
                restart_mirror_lbl.set_label("Mulai Ulang");
                restart_mirror_btn.set_tooltip_text(Some("Mulai ulang sesi mirroring"));
                menu_notif_lbl.set_label("Notifikasi");
                menu_kbd_lbl.set_label("Papan Ketik");
                wake_lock_lbl.set_label("Kunci");
                mute_lbl.set_label("Bisukan");
                scan_wifi_btn.set_label("Pindai");
                pair_wifi_btn.set_label("Atur USB");
                anti_blank_dismiss_btn.set_label("Tutup");
                stealth_quick_lbl.set_label("Stealth Dim");
                if !mirror_active.get() {
                    mirror_status.set_label("Siaga — pilih iPhone yang terhubung");
                }
                display_group.set_title(&escape_adw("Tampilan & Stream"));
                profile_row.set_title(&escape_adw("Profil rasio perangkat"));
                replace_string_list(
                    &profile_model,
                    &profile_row,
                    &["Otomatis", "iPhone", "iPad"],
                    &suppress_combo,
                );
                crop_row.set_title(&escape_adw("Potong tepi layar (0–24 px)"));
                crop_row.set_subtitle(&escape_adw("Atas / Bawah / Kiri / Kanan"));
                appearance_group.set_title(&escape_adw("Tampilan & Perilaku"));
                dark_mode_row.set_title(&escape_adw("Mode gelap"));
                lang_row.set_title(&escape_adw("Bahasa"));
                close_to_tray_row.set_title(&escape_adw("Tutup jendela sembunyikan ke tray"));
                launch_startup_row.set_title(&escape_adw("Jalankan saat startup sistem"));
                launch_startup_row.set_subtitle(&escape_adw(
                    "Buka tersembunyi di tray via autostart XDG",
                ));
                reset_window_row.set_title(&escape_adw("Tata letak jendela"));
                reset_window_btn.set_label("Reset ukuran jendela");
                privacy_group.set_title(&escape_adw("PIN, Layar Redup & Privasi"));
                passcode_row.set_title(&escape_adw("Kode sandi iPhone (4–8 digit)"));
                passcode_row.set_subtitle(&escape_adw(if pin_saved.get() {
                    "PIN tersimpan di GNOME Secret Service"
                } else {
                    "Belum tersimpan (disimpan di GNOME Secret Service)"
                }));
                save_pin_btn.set_label("Simpan");
                remove_pin_btn.set_label("Hapus");
                wake_unlock_btn.set_label("Bangunkan + Buka");
                stealth_row.set_title(&escape_adw("Layar redup & hapus privasi"));
                stealth_row.set_subtitle(&escape_adw(
                    "Turunkan kecerahan layar iPhone saat mirroring",
                ));
                dim_iphone_btn.set_label("Redupkan");
                restore_iphone_btn.set_label("Pulihkan kecerahan");
                wipe_privacy_btn.set_label("Hapus data privasi");
                auto_unlock_row.set_title(&escape_adw("Buka kunci otomatis saat terhubung"));
                auto_unlock_row.set_subtitle(&escape_adw(
                    "Bangunkan & buka kunci memakai PIN Secret Service saat HID aktif",
                ));
                auto_stealth_row.set_title(&escape_adw("Stealth Dim otomatis saat terhubung"));
                auto_stealth_row.set_subtitle(&escape_adw(
                    "Redupkan layar iPhone otomatis setelah mirroring terhubung",
                ));
                auto_lock_row.set_title(&escape_adw("Kunci iPhone otomatis saat terputus"));
                auto_lock_row.set_subtitle(&escape_adw(
                    "Pulihkan kecerahan dan kunci iPhone saat berhenti atau menutup aplikasi",
                ));
                restore_steps_row.set_title(&escape_adw("Langkah pulihkan kecerahan (1–16)"));
                restore_steps_row.set_subtitle(&escape_adw(
                    "Jumlah langkah kecerahan saat memulihkan layar dari Stealth Dim",
                ));
                diag_group.set_title(&escape_adw("Diagnostik & Developer Mode iOS"));
                diag_actions_row.set_title(&escape_adw("Alat diagnostik & AMFI"));
                unlock_devmode_btn.set_label("Buka Developer Mode");
                refresh_diag_btn.set_label("Segarkan");
                copy_diag_btn.set_label("Salin Log Zero-PII");
                copy_fixes_btn.set_label("Salin Perintah Perbaikan");
                update_group.set_title(&escape_adw("Pembaruan Aplikasi"));
                update_channel_row.set_title(&escape_adw("Kanal rilis"));
                replace_string_list(
                    &channel_model,
                    &update_channel_row,
                    &["Stabil", "Beta"],
                    &suppress_combo,
                );
                auto_update_row.set_title(&escape_adw("Periksa pembaruan otomatis"));
                update_status_row.set_subtitle(&escape_adw(
                    "Siap memeriksa pembaruan AppImage di GitHub",
                ));
                check_update_btn.set_label("Periksa");
                open_release_btn.set_label("Unduh AppImage");
            }
        })
    };
    apply_language_copy(lang_en_flag.get());

    lang_row.connect_selected_notify({
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        let apply_lang = apply_language_copy.clone();
        let refresh_diag = refresh_diag_btn.clone();
        move |row| {
            let is_id = row.selected() == 1;
            settings.borrow_mut().language = if is_id { "id" } else { "en" }.to_string();
            apply_lang(!is_id);
            refresh_diag.emit_clicked();
            persist();
        }
    });

    close_to_tray_switch.connect_active_notify({
        let flag = close_to_tray_flag.clone();
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        move |sw| {
            let active = sw.is_active();
            flag.set(active);
            settings.borrow_mut().close_to_tray = active;
            persist();
        }
    });

    launch_startup_switch.connect_active_notify({
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        let status = status_message.clone();
        let suppress = suppress_startup_signal.clone();
        move |sw| {
            if suppress.get() {
                return;
            }
            let want = sw.is_active();
            match LinuxSettings::sync_xdg_autostart(want) {
                Ok(enabled) => {
                    settings.borrow_mut().launch_on_startup = enabled;
                    persist();
                    status.set_label(if enabled {
                        "Autostart enabled (~/.config/autostart/)."
                    } else {
                        "Autostart disabled."
                    });
                }
                Err(err) => {
                    suppress.set(true);
                    sw.set_active(!want);
                    suppress.set(false);
                    status.set_label(&err);
                }
            }
        }
    });

    window.connect_default_width_notify({
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        let mirror_active = mirror_active_flag.clone();
        move |win| {
            if mirror_active.get() {
                return;
            }
            let w = win.default_width();
            if w >= 480 && settings.borrow().window_width != w {
                settings.borrow_mut().window_width = w;
                persist();
            }
        }
    });
    window.connect_default_height_notify({
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        let mirror_active = mirror_active_flag.clone();
        move |win| {
            if mirror_active.get() {
                return;
            }
            let h = win.default_height();
            if h >= 520 && settings.borrow().window_height != h {
                settings.borrow_mut().window_height = h;
                persist();
            }
        }
    });

    reset_window_btn.connect_clicked({
        let win = window.clone();
        let stage = stage_aspect.clone();
        let mirror_active = mirror_active_flag.clone();
        let status = status_message.clone();
        let toast = show_toast.clone();
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        move |_| {
            win.unfullscreen();
            let Some(area) = gnome51_ui::query_monitor_work_area(Some(&win)) else {
                status.set_label("Unable to query active monitor work area.");
                return;
            };
            let aspect = if mirror_active.get() {
                gnome51_ui::resolve_profile_aspect_ratio(
                    &settings.borrow().device_profile,
                    f64::from(stage.ratio()),
                )
            } else {
                gnome51_ui::resolve_profile_aspect_ratio(
                    &settings.borrow().device_profile,
                    gnome51_ui::DEFAULT_IPHONE_ASPECT_RATIO,
                )
            };
            let (rw, rh) = gnome51_ui::compute_companion_window_size_for_stage(
                area,
                aspect,
                gnome51_ui::DEFAULT_VERTICAL_CHROME,
                gnome51_ui::HORIZONTAL_STAGE_MARGINS,
                mirror_active.get(),
            );
            gnome51_ui::apply_locked_window_size(&win, area, rw, rh);
            {
                let mut s = settings.borrow_mut();
                s.window_width = rw;
                s.window_height = rh;
            }
            persist();
            let msg = format!("Window snapped to {rw}×{rh} (docked right).");
            status.set_label(&msg);
            toast(&msg);
        }
    });

    // Display settings (profile, auto-rotate, 4-edge crop)
    profile_row.connect_selected_notify({
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        let suppress = suppress_combo_signal.clone();
        let win = window.clone();
        let stage = stage_aspect.clone();
        let mirror_active = mirror_active_flag.clone();
        move |row| {
            if suppress.get() {
                return;
            }
            let prof = match row.selected() {
                1 => "iphone",
                2 => "ipad",
                _ => "auto",
            };
            settings.borrow_mut().device_profile = prof.to_string();
            persist();
            let aspect = gnome51_ui::resolve_profile_aspect_ratio(
                prof,
                if mirror_active.get() {
                    f64::from(stage.ratio())
                } else {
                    gnome51_ui::DEFAULT_IPHONE_ASPECT_RATIO
                },
            );
            stage.set_ratio(aspect as f32);
            if !win.is_fullscreen() {
                if let Some(area) = gnome51_ui::query_monitor_work_area(Some(&win)) {
                    let (rw, rh) = gnome51_ui::compute_companion_window_size_for_stage(
                        area,
                        aspect,
                        gnome51_ui::DEFAULT_VERTICAL_CHROME,
                        gnome51_ui::HORIZONTAL_STAGE_MARGINS,
                        mirror_active.get(),
                    );
                    gnome51_ui::apply_locked_window_size(&win, area, rw, rh);
                }
            }
        }
    });

    for (edge_idx, spin) in [
        (0, &crop_top_spin),
        (1, &crop_bottom_spin),
        (2, &crop_left_spin),
        (3, &crop_right_spin),
    ] {
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        let geom = frame_geometry.clone();
        spin.connect_value_changed(move |s| {
            let val = s.value_as_int().clamp(0, 24) as u32;
            {
                let mut st = settings.borrow_mut();
                match edge_idx {
                    0 => st.crop_top = val,
                    1 => st.crop_bottom = val,
                    2 => st.crop_left = val,
                    _ => st.crop_right = val,
                }
            }
            if let Ok(mut g) = geom.lock() {
                match edge_idx {
                    0 => g.crop_top = val,
                    1 => g.crop_bottom = val,
                    2 => g.crop_left = val,
                    _ => g.crop_right = val,
                }
            }
            match edge_idx {
                0 => mirror::global_update_video_presenter_config(
                    None, None, Some(val), None, None, None, None, None, None, None, None,
                ),
                1 => mirror::global_update_video_presenter_config(
                    None, None, None, Some(val), None, None, None, None, None, None, None,
                ),
                2 => mirror::global_update_video_presenter_config(
                    None, None, None, None, Some(val), None, None, None, None, None, None,
                ),
                _ => mirror::global_update_video_presenter_config(
                    None, None, None, None, None, Some(val), None, None, None, None, None,
                ),
            };
            persist();
        });
    }
    crop_reset_btn.connect_clicked({
        let t = crop_top_spin.clone();
        let b = crop_bottom_spin.clone();
        let l = crop_left_spin.clone();
        let r = crop_right_spin.clone();
        move |_| {
            t.set_value(0.0);
            b.set_value(0.0);
            l.set_value(0.0);
            r.set_value(0.0);
        }
    });

    // Fullscreen, Rotate 90° & Landscape
    fullscreen_btn.connect_toggled({
        let win = window.clone();
        let content_toolbar = content_toolbar.clone();
        let mirror_active = mirror_active_flag.clone();
        let stage = stage_aspect.clone();
        move |btn| {
            if btn.is_active() {
                btn.set_icon_name("view-restore-symbolic");
                if mirror_active.get() {
                    content_toolbar.set_reveal_bottom_bars(false);
                }
                win.set_resizable(true);
                let (min_w, min_h) = gnome51_ui::compute_dynamic_min_size(
                    gnome51_ui::query_monitor_work_area(Some(&win)),
                );
                win.set_size_request(min_w, min_h);
                win.fullscreen();
            } else {
                btn.set_icon_name("view-fullscreen-symbolic");
                win.unfullscreen();
                content_toolbar.set_reveal_bottom_bars(true);
                let win_ref = win.clone();
                let stage_ref = stage.clone();
                let mirror_flag = mirror_active.clone();
                gtk::glib::timeout_add_local_once(Duration::from_millis(60), move || {
                    if let Some(area) = gnome51_ui::query_monitor_work_area(Some(&win_ref)) {
                        let ratio = if mirror_flag.get() {
                            f64::from(stage_ref.ratio())
                        } else {
                            gnome51_ui::DEFAULT_IPHONE_ASPECT_RATIO
                        };
                        let (tw, th) = gnome51_ui::compute_companion_window_size_for_stage(
                            area,
                            ratio,
                            gnome51_ui::DEFAULT_VERTICAL_CHROME,
                            gnome51_ui::HORIZONTAL_STAGE_MARGINS,
                            mirror_flag.get(),
                        );
                        gnome51_ui::apply_locked_window_size(&win_ref, area, tw, th);
                    } else {
                        win_ref.set_resizable(false);
                    }
                });
            }
        }
    });
    let apply_manual_rotation = {
        let geom = frame_geometry.clone();
        let router = input_router.clone();
        let rot_deg_cell = display_rotation_deg.clone();
        let native_land_flag = airplay_native_landscape.clone();
        let land_btn = landscape_btn.clone();
        let suppress_land = suppress_landscape_signal.clone();
        let status = status_message.clone();
        Rc::new(move |deg: u16| {
            let clean_deg = (deg / 90) * 90 % 360;
            let native_land = native_land_flag.load(Ordering::Relaxed);
            let hid_rot = resolve_airplay_hid_rotation_deg(native_land, clean_deg);
            let is_land = if native_land {
                clean_deg == 0 || clean_deg == 180
            } else {
                clean_deg == 90 || clean_deg == 270
            };
            rot_deg_cell.set(clean_deg);
            if let Ok(mut g) = geom.lock() {
                g.rotation_deg = hid_rot;
            }
            router.update_config(|c| c.rotation_deg = hid_rot);
            iphone_link_apple::hid::set_active_rotation_deg(hid_rot);
            mirror::global_apply_orientation(Some(u32::from(clean_deg)), Some(false), None, None);
            suppress_land.set(true);
            land_btn.set_active(is_land);
            suppress_land.set(false);
            status.set_label(&format!("Display rotation set to {clean_deg}°."));
        })
    };
    rotate_cycle_btn.connect_clicked({
        let rot_deg_cell = display_rotation_deg.clone();
        let native_land_flag = airplay_native_landscape.clone();
        let land_btn = landscape_btn.clone();
        let apply = apply_manual_rotation.clone();
        move |_| {
            let next = if native_land_flag.load(Ordering::Relaxed) {
                if !land_btn.is_active() {
                    0
                } else if rot_deg_cell.get() == 0 {
                    180
                } else {
                    90
                }
            } else {
                (rot_deg_cell.get() + 90) % 360
            };
            apply(next);
        }
    });
    landscape_btn.connect_toggled({
        let suppress_land = suppress_landscape_signal.clone();
        let native_land_flag = airplay_native_landscape.clone();
        let apply = apply_manual_rotation.clone();
        move |btn| {
            if suppress_land.get() {
                return;
            }
            let deg = if native_land_flag.load(Ordering::Relaxed) {
                if btn.is_active() { 0 } else { 90 }
            } else if btn.is_active() {
                270
            } else {
                0
            };
            apply(deg);
        }
    });

    // Audio Controls
    quick_mute_btn.connect_toggled({
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        move |btn| {
            let muted = btn.is_active();
            if muted {
                btn.add_css_class("destructive-action");
            } else {
                btn.remove_css_class("destructive-action");
            }
            iphone_link_apple::airplay::set_airplay_audio_muted(muted);
            if muted
                && (iphone_link_audio::is_global_pc_audio_bridge_active()
                    || iphone_link_audio::is_global_pc_audio_bridge_connecting())
            {
                let _ = thread::Builder::new()
                    .name("iphone-bt-mute".to_string())
                    .spawn(|| iphone_link_audio::stop_global_pc_audio_bridge());
            }
            settings.borrow_mut().audio_muted = muted;
            persist();
            wake_bg_ui_pumps();
        }
    });

    let trigger_paste_pc = {
        let status = status_message.clone();
        let toast = show_toast.clone();
        Rc::new(move || {
            let Some(display) = gtk::gdk::Display::default() else {
                status.set_label("Desktop clipboard is unavailable.");
                return;
            };
            let status = status.clone();
            let toast = toast.clone();
            display
                .clipboard()
                .read_text_async(None::<&gtk::gio::Cancellable>, move |result| match result {
                    Ok(Some(text)) if !text.is_empty() => {
                        let (steps, skipped) =
                            iphone_link_apple::hid::generate_key_steps_for_text(&text);
                        if iphone_link_apple::hid::dispatch_physical_key_steps(&steps) {
                            let msg = format!(
                                "Clipboard typed on iPhone ({skipped} unsupported char(s) skipped)."
                            );
                            status.set_label(&msg);
                            toast(&msg);
                        } else {
                            status.set_label(
                                "Could not type clipboard text over the active HID session.",
                            );
                        }
                    }
                    Ok(_) => status.set_label("PC clipboard is empty."),
                    Err(error) => status.set_label(&format!("Clipboard read failed: {error}")),
                });
        })
    };

    // PIN & Stealth Privacy
    {
        let (pin_tx, pin_rx) = mpsc::channel::<bool>();
        let _ = thread::Builder::new()
            .name("iphone-pin-probe".to_string())
            .spawn(move || {
                let _ = pin_tx.send(iphone_link_apple::hid::has_stored_pin());
                wake_bg_ui_pumps();
            });
        let pin_flag = pin_saved_flag.clone();
        let row = passcode_row.clone();
        let lang = lang_en_flag.clone();
        register_bg_ui_pump(move || {
            while let Ok(saved) = pin_rx.try_recv() {
                pin_flag.set(saved);
                let text = match (saved, lang.get()) {
                    (true, true) => "PIN saved in GNOME Secret Service",
                    (false, true) => "Not saved yet (stored in GNOME Secret Service)",
                    (true, false) => "PIN tersimpan di GNOME Secret Service",
                    (false, false) => "Belum tersimpan (disimpan di GNOME Secret Service)",
                };
                row.set_subtitle(&escape_adw(text));
            }
        });
    }

    save_pin_btn.connect_clicked({
        let entry = passcode_entry.clone();
        let status = status_message.clone();
        let updates = device_actions_tx.clone();
        let btn = save_pin_btn.clone();
        let pin_flag = pin_saved_flag.clone();
        let row = passcode_row.clone();
        let lang = lang_en_flag.clone();
        move |_| {
            let raw_pin = entry.text().to_string();
            let pin = match validate_passcode(&raw_pin) {
                Ok(pin) => pin,
                Err(error) => {
                    status.set_label(&error);
                    return;
                }
            };
            entry.set_text("");
            status.set_label("Saving PIN to GNOME Secret Service...");
            let pin_flag = pin_flag.clone();
            let row = row.clone();
            let en = lang.get();
            pin_flag.set(true);
            row.set_subtitle(&escape_adw(if en {
                "PIN saved in GNOME Secret Service"
            } else {
                "PIN tersimpan di GNOME Secret Service"
            }));
            spawn_device_action(0, btn.clone(), status.clone(), updates.clone(), move || {
                let result = iphone_link_apple::hid::store_encrypted_pin(&pin)
                    .map(|_| "Auto-unlock PIN saved securely in GNOME Secret Service.".to_string())
                    .map_err(|error| format!("Could not save PIN: {error}"));
                drop(pin);
                result
            });
        }
    });
    passcode_entry.connect_has_focus_notify({
        let router = input_router.clone();
        move |entry| {
            router.set_pin_editing(entry.has_focus());
        }
    });
    passcode_entry.connect_activate({
        let btn = save_pin_btn.clone();
        move |_| btn.emit_clicked()
    });
    remove_pin_btn.connect_clicked({
        let status = status_message.clone();
        let updates = device_actions_tx.clone();
        let btn = remove_pin_btn.clone();
        let pin_flag = pin_saved_flag.clone();
        let row = passcode_row.clone();
        let lang = lang_en_flag.clone();
        move |_| {
            status.set_label("Removing saved PIN...");
            pin_flag.set(false);
            row.set_subtitle(&escape_adw(if lang.get() {
                "Not saved yet (stored in GNOME Secret Service)"
            } else {
                "Belum tersimpan (disimpan di GNOME Secret Service)"
            }));
            spawn_device_action(1, btn.clone(), status.clone(), updates.clone(), || {
                iphone_link_apple::hid::clear_stored_pin_checked()
                    .map(|_| "Saved iPhone PIN removed from Secret Service.".to_string())
                    .map_err(|error| format!("Could not remove PIN: {error}"))
            });
        }
    });
    wake_unlock_btn.connect_clicked({
        let entry = passcode_entry.clone();
        let status = status_message.clone();
        let updates = device_actions_tx.clone();
        let btn = wake_unlock_btn.clone();
        move |_| {
            let typed_pin = entry.text().to_string();
            let inline_pin = if typed_pin.trim().is_empty() {
                None
            } else {
                match validate_passcode(typed_pin.trim()) {
                    Ok(valid) => {
                        entry.set_text("");
                        Some(valid)
                    }
                    Err(error) => {
                        status.set_label(&error);
                        return;
                    }
                }
            };
            status.set_label("Waking and unlocking iPhone...");
            spawn_device_action(2, btn.clone(), status.clone(), updates.clone(), move || {
                if !iphone_link_apple::physical_stream::is_physical_hid_active() {
                    return Err(
                        "Start a paired mirroring session before waking or unlocking.".into(),
                    );
                }
                let pin = match inline_pin {
                    Some(p) => p,
                    None => iphone_link_apple::hid::load_decrypted_pin()
                        .map_err(|error| format!("Could not load saved PIN: {error}"))?
                        .ok_or_else(|| "No PIN is saved in GNOME Secret Service.".to_string())?,
                };
                validate_passcode(&pin)?;
                let result = iphone_link_apple::hid::wake_and_unlock_iphone(&pin);
                drop(pin);
                if result.dispatched {
                    Ok("Wake & unlock HID sequence dispatched; confirm iPhone unlocked.".into())
                } else {
                    Err("The iPhone did not accept the wake and unlock HID sequence.".into())
                }
            });
        }
    });
    dim_iphone_btn.connect_clicked({
        let status = status_message.clone();
        let updates = device_actions_tx.clone();
        let btn = dim_iphone_btn.clone();
        let quick = stealth_quick_switch.clone();
        let suppress = suppress_stealth_signal.clone();
        let settings = app_settings.clone();
        move |_| {
            let rs = settings.borrow().restore_steps;
            status.set_label("Dimming iPhone display...");
            suppress.set(true);
            quick.set_active(true);
            suppress.set(false);
            let op_gen = next_stealth_op_gen();
            spawn_device_action(3, btn.clone(), status.clone(), updates.clone(), move || {
                set_iphone_stealth_dim_serialized(true, rs, op_gen)
            });
        }
    });
    restore_iphone_btn.connect_clicked({
        let status = status_message.clone();
        let updates = device_actions_tx.clone();
        let btn = restore_iphone_btn.clone();
        let quick = stealth_quick_switch.clone();
        let suppress = suppress_stealth_signal.clone();
        let settings = app_settings.clone();
        move |_| {
            let rs = settings.borrow().restore_steps;
            status.set_label("Restoring iPhone brightness...");
            suppress.set(true);
            quick.set_active(false);
            suppress.set(false);
            let op_gen = next_stealth_op_gen();
            spawn_device_action(4, btn.clone(), status.clone(), updates.clone(), move || {
                set_iphone_stealth_dim_serialized(false, rs, op_gen)
            });
        }
    });
    restore_steps_spin.connect_value_changed({
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        move |spin| {
            settings.borrow_mut().restore_steps = spin.value_as_int().clamp(1, 16) as u32;
            persist();
        }
    });
    auto_unlock_switch.connect_state_set({
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        move |_, active| {
            settings.borrow_mut().auto_unlock_on_connect = active;
            persist();
            gtk::glib::Propagation::Proceed
        }
    });
    auto_stealth_switch.connect_state_set({
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        move |_, active| {
            settings.borrow_mut().auto_stealth_on_connect = active;
            persist();
            gtk::glib::Propagation::Proceed
        }
    });
    auto_lock_switch.connect_state_set({
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        move |_, active| {
            settings.borrow_mut().auto_lock_on_disconnect = active;
            persist();
            gtk::glib::Propagation::Proceed
        }
    });
    wake_lock_switch.connect_active_notify({
        let status = status_message.clone();
        let updates = device_actions_tx.clone();
        let suppress = suppress_wake_lock_signal.clone();
        let stealth_sync = pending_auto_stealth_sync.clone();
        let settings = app_settings.clone();
        move |sw| {
            if suppress.get() {
                return;
            }
            let want_lock = sw.is_active();
            let rs = settings.borrow().restore_steps;
            let op_gen = next_wake_lock_op_gen();
            let sync_slot = stealth_sync.clone();
            let upd = updates.clone();
            status.set_label(if want_lock {
                "Locking iPhone..."
            } else {
                "Waking, unlocking & enabling Stealth Dim..."
            });
            let _ = thread::Builder::new()
                .name("iphone-lock-toggle".to_string())
                .spawn(move || {
                    let result =
                        match set_iphone_wake_or_lock_serialized(want_lock, rs, op_gen) {
                            Ok((msg, stealth_state_opt)) => {
                                if let Some(active) = stealth_state_opt {
                                    sync_slot.store(if active { 1 } else { 0 }, Ordering::SeqCst);
                                }
                                Ok(msg)
                            }
                            Err(e) => Err(e),
                        };
                    let _ = upd.send(DeviceActionUpdate {
                        action_id: usize::MAX,
                        result,
                    });
                    wake_bg_ui_pumps();
                });
        }
    });
    register_bg_ui_pump({
        let stealth_sync = pending_auto_stealth_sync.clone();
        let stealth_sw = stealth_quick_switch.clone();
        let suppress_stealth = suppress_stealth_signal.clone();
        move || {
            let sync_val = stealth_sync.swap(-1, Ordering::SeqCst);
            if sync_val >= 0 {
                suppress_stealth.set(true);
                stealth_sw.set_active(sync_val == 1);
                suppress_stealth.set(false);
            }
        }
    });
    mute_switch.connect_active_notify({
        let status = status_message.clone();
        let updates = device_actions_tx.clone();
        let suppress = suppress_mute_signal.clone();
        move |sw| {
            if suppress.get() {
                return;
            }
            let want_mute = sw.is_active();
            let upd = updates.clone();
            status.set_label(if want_mute {
                "Muting iPhone..."
            } else {
                "Unmuting iPhone..."
            });
            let _ = thread::Builder::new()
                .name("iphone-mute-toggle".to_string())
                .spawn(move || {
                    let result = set_iphone_mute_serialized(want_mute);
                    let _ = upd.send(DeviceActionUpdate {
                        action_id: usize::MAX,
                        result,
                    });
                    wake_bg_ui_pumps();
                });
        }
    });
    stealth_quick_switch.connect_active_notify({
        let status = status_message.clone();
        let updates = device_actions_tx.clone();
        let btn = dim_iphone_btn.clone();
        let suppress = suppress_stealth_signal.clone();
        let settings = app_settings.clone();
        move |sw| {
            if suppress.get() {
                return;
            }
            let want = sw.is_active();
            let rs = settings.borrow().restore_steps;
            let op_gen = next_stealth_op_gen();
            spawn_device_action(3, btn.clone(), status.clone(), updates.clone(), move || {
                set_iphone_stealth_dim_serialized(want, rs, op_gen)
            });
        }
    });
    wipe_privacy_btn.connect_clicked({
        let status = status_message.clone();
        let toast = show_toast.clone();
        let pin_flag = pin_saved_flag.clone();
        let row = passcode_row.clone();
        let lang = lang_en_flag.clone();
        let entry = passcode_entry.clone();
        let settings = app_settings.clone();
        let stealth_sw = stealth_quick_switch.clone();
        let suppress_stealth = suppress_stealth_signal.clone();
        let auto_unlock_sw = auto_unlock_switch.clone();
        let auto_stealth_sw = auto_stealth_switch.clone();
        let auto_lock_sw = auto_lock_switch.clone();
        move |_| {
            let _ = iphone_link_apple::hid::clear_stored_pin_checked();
            iphone_link_apple::hid::clear_typed_lines_buffer();
            iphone_link_apple::hid::reset_hid_runtime_state();
            LinuxSettings::wipe_privacy_files();
            entry.set_text("");
            pin_flag.set(false);
            suppress_stealth.set(true);
            stealth_sw.set_active(false);
            suppress_stealth.set(false);
            row.set_subtitle(&escape_adw(if lang.get() {
                "Not saved yet (stored in GNOME Secret Service)"
            } else {
                "Belum tersimpan (disimpan di GNOME Secret Service)"
            }));
            let defaults = LinuxSettings::default();
            auto_unlock_sw.set_active(defaults.auto_unlock_on_connect);
            auto_stealth_sw.set_active(defaults.auto_stealth_on_connect);
            auto_lock_sw.set_active(defaults.auto_lock_on_disconnect);
            *settings.borrow_mut() = defaults;
            status.set_label("Privacy data wiped (PIN, typed buffer, settings).");
            toast("Privacy data wiped.");
        }
    });

    attach_device_action_updates(
        device_actions_rx,
        status_message.clone(),
        vec![
            save_pin_btn,
            remove_pin_btn,
            wake_unlock_btn.clone(),
            dim_iphone_btn,
            restore_iphone_btn,
        ],
    );

    // Diagnostics & AMFI Developer Mode Unlock (async worker to keep GTK main thread 0 ms non-blocking)
    let latest_zero_pii_log = Rc::new(RefCell::new(String::new()));
    let (diag_tx, diag_rx) = mpsc::channel::<(u64, diagnostics::DiagnosticSnapshot)>();
    let diag_gen = Rc::new(Cell::new(0u64));
    let diag_pending_action: Rc<Cell<Option<&'static str>>> = Rc::new(Cell::new(None));
    let refresh_diagnostics_ui = {
        let lang_en = lang_en_flag.clone();
        let selected_udid = selected_udid.clone();
        let lan_ep: Option<String> = clipboard_server
            .borrow()
            .as_ref()
            .and_then(|s| s.endpoint_url().map(str::to_string));
        let tx = diag_tx.clone();
        let gen_cell = diag_gen.clone();
        Rc::new(move || {
            let next_gen = gen_cell.get().wrapping_add(1);
            gen_cell.set(next_gen);
            let en = lang_en.get();
            let udid = selected_udid.borrow().clone();
            let ep = lan_ep.clone();
            let tx = tx.clone();
            let _ = thread::Builder::new()
                .name("iphone-diag-probe".to_string())
                .spawn(move || {
                    let udid_opt = (!udid.trim().is_empty()).then_some(udid.as_str());
                    let snap = diagnostics::collect_diagnostics(en, udid_opt, ep.as_deref());
                    let _ = tx.send((next_gen, snap));
                    wake_bg_ui_pumps();
                });
        })
    };
    register_bg_ui_pump({
        let diag_rows = diag_rows.clone();
        let log_slot = latest_zero_pii_log.clone();
        let gen_cell = diag_gen.clone();
        let pending_action = diag_pending_action.clone();
        let status = status_message.clone();
        let toast = show_toast.clone();
        move || {
            let mut latest = None;
            while let Ok(item) = diag_rx.try_recv() {
                latest = Some(item);
            }
            if let Some((item_gen, snap)) = latest {
                if item_gen != gen_cell.get() {
                    return;
                }
                for (idx, item) in snap.rows.iter().enumerate() {
                    if let Some((row, icon)) = diag_rows.get(idx) {
                        row.set_title(&escape_adw(&item.title));
                        row.set_subtitle(&escape_adw(&item.detail));
                        icon.set_icon_name(Some(if item.ok {
                            "emblem-ok-symbolic"
                        } else {
                            "dialog-warning-symbolic"
                        }));
                    }
                }
                *log_slot.borrow_mut() = snap.zero_pii_log;
                if let Some(action) = pending_action.take() {
                    if action == "copy_log" {
                        let txt = log_slot.borrow().clone();
                        set_clipboard_text(&txt, &status, "Zero-PII diagnostic report copied.");
                        toast("Diagnostic log copied.");
                    }
                }
            }
        }
    });
    refresh_diagnostics_ui();
    refresh_diag_btn.connect_clicked({
        let refresh = refresh_diagnostics_ui.clone();
        move |_| refresh()
    });
    copy_diag_btn.connect_clicked({
        let log_slot = latest_zero_pii_log.clone();
        let refresh = refresh_diagnostics_ui.clone();
        let pending_action = diag_pending_action.clone();
        let status = status_message.clone();
        let toast = show_toast.clone();
        move |_| {
            let current = log_slot.borrow().clone();
            if current.is_empty() {
                pending_action.set(Some("copy_log"));
                status.set_label("Collecting Zero-PII diagnostic report...");
            } else {
                set_clipboard_text(&current, &status, "Zero-PII diagnostic report copied.");
                toast("Diagnostic log copied.");
            }
            refresh();
        }
    });
    copy_fixes_btn.connect_clicked({
        let lang = lang_en_flag.clone();
        let status = status_message.clone();
        let toast = show_toast.clone();
        move |_| {
            let advice = diagnostics::troubleshoot_advice(lang.get());
            set_clipboard_text(&advice, &status, "Linux service & firewall checklist copied.");
            toast("Setup troubleshooting checklist copied.");
        }
    });

    let (amfi_tx, amfi_rx) = mpsc::channel::<(bool, String)>();
    unlock_devmode_btn.connect_clicked({
        let btn = unlock_devmode_btn.clone();
        let selected = selected_udid.clone();
        let lang_en = lang_en_flag.clone();
        let tx = amfi_tx.clone();
        let status = status_message.clone();
        move |_| {
            btn.set_sensitive(false);
            status.set_label("Revealing iOS Developer Mode menu via USB AMFI...");
            let udid = selected.borrow().clone();
            let en = lang_en.get();
            let tx = tx.clone();
            thread::spawn(move || {
                let udid_opt = (!udid.trim().is_empty()).then_some(udid.as_str());
                match iphone_link_apple::amfi::unlock_developer_mode_menu(udid_opt, true) {
                    Ok(res) => {
                        let msg = if en { res.message_en } else { res.message_id };
                        let _ = tx.send((res.ok, msg));
                    }
                    Err(err) => {
                        let _ = tx.send((false, format!("AMFI unlock failed: {err}")));
                    }
                }
                wake_bg_ui_pumps();
            });
        }
    });
    register_bg_ui_pump({
        let btn = unlock_devmode_btn.clone();
        let status = status_message.clone();
        let refresh = refresh_diagnostics_ui.clone();
        move || {
            while let Ok((_ok, msg)) = amfi_rx.try_recv() {
                btn.set_sensitive(true);
                status.set_label(&msg);
                refresh();
            }
        }
    });

    // Software Updater
    let latest_download_url = Rc::new(RefCell::new(String::new()));
    let (update_tx, update_rx) = mpsc::channel::<updater::UpdateStateCache>();
    let trigger_update_check = {
        let btn = check_update_btn.clone();
        let settings = app_settings.clone();
        let tx = update_tx.clone();
        let status = update_status_row.clone();
        Rc::new(move || {
            btn.set_sensitive(false);
            status.set_subtitle("Checking GitHub Releases...");
            let ch = settings.borrow().update_channel.clone();
            let tx = tx.clone();
            thread::spawn(move || {
                let res = updater::check_github_updates_native(&ch, None);
                let _ = tx.send(res);
                wake_bg_ui_pumps();
            });
        })
    };
    check_update_btn.connect_clicked({
        let trigger = trigger_update_check.clone();
        move |_| trigger()
    });
    update_channel_row.connect_selected_notify({
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        let suppress = suppress_combo_signal.clone();
        move |row| {
            if suppress.get() {
                return;
            }
            settings.borrow_mut().update_channel =
                if row.selected() == 1 { "beta" } else { "stable" }.to_string();
            persist();
        }
    });
    auto_update_switch.connect_active_notify({
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        move |sw| {
            settings.borrow_mut().auto_check_update = sw.is_active();
            persist();
        }
    });
    open_release_btn.connect_clicked({
        let win = window.clone();
        let dl_slot = latest_download_url.clone();
        let status = status_message.clone();
        move |_| {
            let url = dl_slot.borrow().clone();
            if updater::is_allowed_github_release_url(&url) {
                gnome51_ui::launch_external_uri(&win, &url);
                status.set_label("Opened GitHub release link in browser.");
            } else {
                status.set_label("Release URL failed security allowlist validation.");
            }
        }
    });
    register_bg_ui_pump({
        let btn = check_update_btn.clone();
        let open_btn = open_release_btn.clone();
        let status_row = update_status_row.clone();
        let dl_slot = latest_download_url.clone();
        move || {
            while let Ok(cache) = update_rx.try_recv() {
                btn.set_sensitive(true);
                if cache.update_available {
                    status_row.set_subtitle(&escape_adw(&format!(
                        "New version available: v{} ({})",
                        cache.latest_version, cache.channel
                    )));
                    let target = if !cache.download_url.is_empty() {
                        cache.download_url.clone()
                    } else {
                        cache.release_url.clone()
                    };
                    let allowed = updater::is_allowed_github_release_url(&target);
                    *dl_slot.borrow_mut() = if allowed { target } else { String::new() };
                    open_btn.set_sensitive(allowed);
                } else if cache.offline_fallback {
                    status_row.set_subtitle(&escape_adw(&format!(
                        "v{} (offline or GitHub unreachable)",
                        updater::CURRENT_VERSION
                    )));
                    open_btn.set_sensitive(false);
                } else {
                    status_row.set_subtitle(&escape_adw(&format!(
                        "v{} is up to date ({} channel)",
                        updater::CURRENT_VERSION, cache.channel
                    )));
                    open_btn.set_sensitive(false);
                }
            }
        }
    });
    if app_settings.borrow().auto_check_update
        && std::env::var("IPHONE_LINK_TEST_LOOPBACK_ONLY").is_err()
    {
        trigger_update_check();
    }

    // Device scanner + Mirror controller threads
    let (scan_updates_tx, scan_updates_rx) = mpsc::channel();
    let (scan_commands_tx, scan_commands_rx) = mpsc::channel();
    let close_scan_commands = scan_commands_tx.clone();
    let scan_mirror_active = mirror_active_shared.clone();
    match thread::Builder::new()
        .name("iphone-usbmux-scan".to_string())
        .spawn(move || scan_loop(scan_updates_tx, scan_commands_rx, scan_mirror_active))
    {
        Ok(_) => {
            refresh_devices_btn.connect_clicked({
                let tx = scan_commands_tx.clone();
                let active_tr = active_transport.clone();
                let status = status_message.clone();
                move |_| {
                    if active_tr.borrow().as_str() == "wifi" {
                        status.set_label("Scanning local Wi-Fi network for paired iPhones...");
                        let _ = tx.send(ScanCommand::ScanWifi);
                    } else {
                        status.set_label("Refreshing connected USB devices...");
                        let _ = tx.send(ScanCommand::Refresh);
                    }
                }
            });
            usb_toggle.connect_toggled({
                let active_tr = active_transport.clone();
                let settings = app_settings.clone();
                let persist = persist_settings.clone();
                let tx = scan_commands_tx.clone();
                let rerender = rerender_scan_tabs.clone();
                let wireless_grp = quick_connect_group.clone();
                let status_lbl = status_message.clone();
                let en_flag = lang_en_flag.clone();
                move |btn| {
                    if btn.is_active() {
                        *active_tr.borrow_mut() = "usb".to_string();
                        settings.borrow_mut().transport = "usb".to_string();
                        persist();
                        wireless_grp.set_visible(false);
                        status_lbl.set_label(if en_flag.get() {
                            "USB tab selected. Checking USB devices..."
                        } else {
                            "Tab USB dipilih. Memeriksa perangkat USB..."
                        });
                        if let Some(ref f) = *rerender.borrow() {
                            f();
                        }
                        let _ = tx.send(ScanCommand::Refresh);
                    }
                }
            });
            wifi_toggle.connect_toggled({
                let active_tr = active_transport.clone();
                let settings = app_settings.clone();
                let persist = persist_settings.clone();
                let tx = scan_commands_tx.clone();
                let rerender = rerender_scan_tabs.clone();
                let wireless_grp = quick_connect_group.clone();
                let status_lbl = status_message.clone();
                let en_flag = lang_en_flag.clone();
                move |btn| {
                    if btn.is_active() {
                        *active_tr.borrow_mut() = "wifi".to_string();
                        settings.borrow_mut().transport = "wifi".to_string();
                        persist();
                        wireless_grp.set_visible(true);
                        status_lbl.set_label(if en_flag.get() {
                            "Wi-Fi tab selected. Scanning LAN devices..."
                        } else {
                            "Tab Wi-Fi dipilih. Memindai perangkat LAN..."
                        });
                        if let Some(ref f) = *rerender.borrow() {
                            f();
                        }
                        let _ = tx.send(ScanCommand::ScanWifi);
                    }
                }
            });
            scan_wifi_btn.connect_clicked({
                let tx = scan_commands_tx.clone();
                let status = status_message.clone();
                move |_| {
                    status.set_label("Scanning local Wi-Fi network for paired iPhones...");
                    let _ = tx.send(ScanCommand::ScanWifi);
                }
            });
        }
        Err(error) => {
            status_page.set_title("Device scan unavailable");
            status_page.set_description(Some(&format!(
                "Could not start USB/Wi-Fi scanner: {error}"
            )));
        }
    }

    let (mirror_commands_tx, mirror_commands_rx) = mpsc::channel();
    let (mirror_updates_tx, mirror_updates_rx) = mpsc::channel();
    let close_mirror_commands = mirror_commands_tx.clone();

    pair_wifi_btn.connect_clicked({
        let tx = mirror_commands_tx.clone();
        let selected = selected_udid.clone();
        let status = mirror_status.clone();
        move |_| {
            let udid = selected.borrow().clone();
            status.set_label("Configuring Wi-Fi pairing over USB. Keep iPhone unlocked...");
            let _ = tx.send(MirrorCommand::SetUpWifi(udid));
        }
    });

    anti_blank_dismiss_btn.connect_clicked({
        let banner = anti_blank_banner.clone();
        move |_| {
            banner.set_visible(false);
        }
    });

    // Attach Preview Input (Touch/Drag + 120Hz Scroll + Pinch + Window Keyboard)
    input_bridge::attach_preview_input(
        &preview,
        frame_geometry.clone(),
        input_router.clone(),
        mirror_active_flag.clone(),
        status_message.clone(),
    );
    let is_text_focused: Rc<dyn Fn() -> bool> = {
        let win = window.clone();
        let pe = passcode_entry.clone();
        Rc::new(move || {
            if pe.has_focus() {
                return true;
            }
            gtk::prelude::GtkWindowExt::focus(&win).is_some_and(|w| {
                w.is::<gtk::Editable>()
                    || w.is::<gtk::Text>()
                    || w.is::<gtk::Entry>()
                    || w.is::<gtk::PasswordEntry>()
                    || w.is::<gtk::SpinButton>()
                    || w.ancestor(gtk::SpinButton::static_type()).is_some()
                    || w.ancestor(gtk::Entry::static_type()).is_some()
                    || w.ancestor(gtk::PasswordEntry::static_type()).is_some()
            })
        })
    };
    input_bridge::attach_window_keyboard(
        &window,
        input_router.clone(),
        ui_shortcut_tx.clone(),
        mirror_active_flag.clone(),
        is_text_focused,
        cross_shortcuts_flag.clone(),
        paste_pc_flag.clone(),
    );

    let dispatch_wizard_start: Rc<dyn Fn(String, bool, Option<String>)> = {
        let start_commands = mirror_commands_tx.clone();
        let start_status = mirror_status.clone();
        let sel_udid = selected_udid.clone();
        let settings = app_settings.clone();
        let persist = persist_settings.clone();
        let mirror_active = mirror_active_flag.clone();
        Rc::new(move |udid: String, use_wifi: bool, wifi_ip: Option<String>| {
            if mirror_active.get() {
                start_status.set_label("Stop the current mirroring session before starting another.");
                return;
            }
            *sel_udid.borrow_mut() = udid.clone();
            settings.borrow_mut().last_selected_udid = udid.clone();
            persist();
            start_status.set_label(if use_wifi {
                "Connecting over Wi-Fi..."
            } else {
                "Starting USB mirroring..."
            });
            let cmd = if use_wifi {
                MirrorCommand::StartWifi(udid, wifi_ip)
            } else {
                MirrorCommand::StartUsb(udid)
            };
            if start_commands.send(cmd).is_err() {
                start_status.set_label("Mirroring controller unavailable.");
            }
        })
    };

    let (deps_install_tx, deps_install_rx) = mpsc::channel::<Result<String, String>>();
    register_bg_ui_pump({
        let hub = wizard_hub.clone();
        move || {
            while let Ok(res) = deps_install_rx.try_recv() {
                match res {
                    Ok(msg) => hub.notify_deps_install_result(true, msg),
                    Err(err) => hub.notify_deps_install_result(false, err),
                }
            }
        }
    });

    add_device_btn.connect_clicked({
        let parent = window.clone();
        let hub = wizard_hub.clone();
        let lang = lang_en_flag.clone();
        let scan_tx = scan_commands_tx.clone();
        let mirror_tx = mirror_commands_tx.clone();
        let status = mirror_status.clone();
        let start_fn = dispatch_wizard_start.clone();
        let deps_tx = deps_install_tx.clone();
        move |_| {
            let actions = device_manager::WizardActions {
                on_install_deps: {
                    let tx = deps_tx.clone();
                    Rc::new(move |script| {
                        let tx = tx.clone();
                        let _ = thread::Builder::new()
                            .name("iphone-deps-install".to_string())
                            .spawn(move || {
                                let res = diagnostics::install_missing_dependencies_with_pkexec(
                                    &script,
                                );
                                let _ = tx.send(res);
                                wake_bg_ui_pumps();
                            });
                    })
                },
                on_refresh: {
                    let stx = scan_tx.clone();
                    Rc::new(move || {
                        let _ = stx.send(ScanCommand::Refresh);
                    })
                },
                on_setup_wifi: {
                    let mtx = mirror_tx.clone();
                    let st = status.clone();
                    Rc::new(move |udid| {
                        st.set_label("Configuring Wi-Fi pairing over USB. Keep iPhone unlocked...");
                        let _ = mtx.send(MirrorCommand::SetUpWifi(udid));
                    })
                },
                on_start_mirror: start_fn.clone(),
            };
            device_manager::open_add_device_wizard(&parent, &hub, lang.get(), actions);
        }
    });

    let tab_hook = attach_scan_updates(
        scan_updates_rx,
        window.clone(),
        wizard_hub.clone(),
        discovery_stack,
        status_page.clone(),
        device_list,
        anti_blank_banner.clone(),
        anti_blank_label.clone(),
        status_message.clone(),
        mirror_status.clone(),
        mirror_commands_tx.clone(),
        scan_commands_tx.clone(),
        selected_udid.clone(),
        active_transport.clone(),
        mirror_active_flag.clone(),
        app_settings.clone(),
        persist_settings.clone(),
        lang_en_flag.clone(),
    );
    *rerender_scan_tabs.borrow_mut() = Some(tab_hook);

    let sync_tray_hook: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let preview_for_shortcuts = preview.clone();
    let frame_pool_for_shortcuts = frame_pool.clone();

    match thread::Builder::new()
        .name("iphone-mirror-controller".to_string())
        .spawn({
            let frame_slot = latest_frame.clone();
            let pool = frame_pool.clone();
            let ui_wake = mirror_ui_wake.clone();
            move || mirror_loop(mirror_commands_rx, mirror_updates_tx, frame_slot, pool, ui_wake)
        })
    {
        Ok(_) => {
            stop_mirror.connect_clicked({
                let tx = mirror_commands_tx.clone();
                let status = mirror_status.clone();
                let settings = app_settings.clone();
                let stop_btn = stop_mirror.clone();
                let restart_btn = restart_mirror_btn.clone();
                let hw_btns = hardware_buttons.clone();
                let wake_sw = wake_lock_switch.clone();
                let mute_sw = mute_switch.clone();
                let stealth_sw = stealth_quick_switch.clone();
                let suppress_stealth = suppress_stealth_signal.clone();
                let actions_tx = device_actions_tx.clone();
                move |_| {
                    if !stop_btn.is_sensitive() {
                        return;
                    }
                    stop_btn.set_sensitive(false);
                    restart_btn.set_sensitive(false);
                    for b in &hw_btns {
                        b.set_sensitive(false);
                    }
                    wake_sw.set_sensitive(false);
                    mute_sw.set_sensitive(false);
                    stealth_sw.set_sensitive(false);
                    suppress_stealth.set(true);
                    stealth_sw.set_active(false);
                    suppress_stealth.set(false);
                    let rs = settings.borrow().restore_steps;
                    let auto_lock = settings.borrow().auto_lock_on_disconnect;
                    status.set_label(if auto_lock {
                        "Locking iPhone and stopping mirroring..."
                    } else {
                        "Stopping mirroring..."
                    });
                    let tx_thread = tx.clone();
                    let actions_tx = actions_tx.clone();
                    if thread::Builder::new()
                        .name("iphone-disconnect-prepare".to_string())
                        .spawn(move || {
                            iphone_link_audio::stop_global_pc_audio_bridge();
                            if let Err(err) = run_disconnect_hid_prepare(rs, auto_lock) {
                                let _ = actions_tx.send(DeviceActionUpdate {
                                    action_id: usize::MAX,
                                    result: Err(err),
                                });
                                wake_bg_ui_pumps();
                            }
                            let _ = tx_thread.send(MirrorCommand::Stop);
                        })
                        .is_err()
                    {
                        iphone_link_audio::stop_global_pc_audio_bridge();
                        let _ = run_disconnect_hid_prepare(rs, auto_lock);
                        let _ = tx.send(MirrorCommand::Stop);
                    }
                }
            });
            restart_mirror_btn.connect_clicked({
                let tx = mirror_commands_tx.clone();
                let status = mirror_status.clone();
                let settings = app_settings.clone();
                let pop = unified_popover.clone();
                let stop_btn = stop_mirror.clone();
                let restart_btn = restart_mirror_btn.clone();
                let hw_btns = hardware_buttons.clone();
                let wake_sw = wake_lock_switch.clone();
                let mute_sw = mute_switch.clone();
                let stealth_sw = stealth_quick_switch.clone();
                move |_| {
                    pop.popdown();
                    if !restart_btn.is_sensitive() {
                        return;
                    }
                    restart_btn.set_sensitive(false);
                    stop_btn.set_sensitive(false);
                    for b in &hw_btns {
                        b.set_sensitive(false);
                    }
                    wake_sw.set_sensitive(false);
                    mute_sw.set_sensitive(false);
                    stealth_sw.set_sensitive(false);
                    let rs = settings.borrow().restore_steps;
                    status.set_label("Restarting mirroring session...");
                    let tx_thread = tx.clone();
                    if thread::Builder::new()
                        .name("iphone-restart-prepare".to_string())
                        .spawn(move || {
                            let _guard = HID_LIFECYCLE_LOCK
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            iphone_link_audio::stop_global_pc_audio_bridge();
                            let _ = restore_stealth_dim_before_hid_shutdown(rs);
                            let _ = tx_thread.send(MirrorCommand::Restart);
                        })
                        .is_err()
                    {
                        let _guard = HID_LIFECYCLE_LOCK
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        iphone_link_audio::stop_global_pc_audio_bridge();
                        let _ = restore_stealth_dim_before_hid_shutdown(rs);
                        let _ = tx.send(MirrorCommand::Restart);
                    }
                }
            });
            attach_mirror_updates(
                mirror_updates_rx,
                app.clone(),
                window.clone(),
                inhibit_cookie.clone(),
                latest_frame,
                frame_pool,
                mirror_ui_wake,
                preview,
                discovery_box,
                stage_aspect,
                connecting_card,
                conn_title,
                conn_detail,
                conn_progress,
                anti_blank_banner,
                anti_blank_label,
                quick_nav_box,
                hardware_buttons,
                wake_lock_switch.clone(),
                mute_switch.clone(),
                stealth_quick_switch.clone(),
                status_message.clone(),
                mirror_status.clone(),
                stop_mirror.clone(),
                more_controls_section.clone(),
                restart_mirror_btn.clone(),
                views.clone(),
                mirror_active_flag.clone(),
                mirror_active_shared.clone(),
                frame_geometry.clone(),
                app_settings.clone(),
                display_rotation_deg.clone(),
                airplay_native_landscape.clone(),
                suppress_wake_lock_signal.clone(),
                suppress_mute_signal.clone(),
                suppress_stealth_signal.clone(),
                pending_auto_stealth_sync.clone(),
                suppress_landscape_signal.clone(),
                landscape_btn.clone(),
                input_router.clone(),
                mirror_commands_tx.clone(),
                scan_commands_tx.clone(),
                wizard_hub.clone(),
                sync_tray_hook.clone(),
            );
        }
        Err(error) => {
            status_page.set_title("Mirroring unavailable");
            status_page.set_description(Some(&format!(
                "Could not start mirroring controller: {error}"
            )));
        }
    }

    // Handle Global UI Shortcuts (from InputRouter / Keyboard)
    let (ocr_res_tx, ocr_res_rx) = mpsc::channel::<Result<(bool, String), String>>();
    register_bg_ui_pump({
        let status = status_message.clone();
        let toast = show_toast.clone();
        move || {
            while let Ok(res) = ocr_res_rx.try_recv() {
                match res {
                    Ok((links_mode, copied)) => {
                        let ok_msg = if links_mode {
                            "Links copied from iPhone screen."
                        } else {
                            "Screen text copied via offline OCR."
                        };
                        set_clipboard_text(&copied, &status, ok_msg);
                        toast(ok_msg);
                    }
                    Err(err) => status.set_label(&err),
                }
            }
        }
    });
    register_bg_ui_pump({
        let fs_btn = fullscreen_btn.clone();
        let land_btn = landscape_btn.clone();
        let mute_btn = quick_mute_btn.clone();
        let router = input_router.clone();
        let paste = trigger_paste_pc.clone();
        let wake_btn = wake_unlock_btn.clone();
        let stealth_sw = stealth_quick_switch.clone();
        let wake_lock_sw = wake_lock_switch.clone();
        let status = status_message.clone();
        let toast = show_toast.clone();
        let dev_tx = device_actions_tx.clone();
        let clip_snap = iphone_clip_snapshot.clone();
        let pic = preview_for_shortcuts.clone();
        let ocr_tx = ocr_res_tx.clone();
        let mirror_active = mirror_active_flag.clone();
        let frame_pool = frame_pool_for_shortcuts.clone();
        move || {
            while let Ok(cmd) = ui_shortcut_rx.try_recv() {
                match cmd {
                    UiShortcutCommand::ToggleFullscreen => fs_btn.set_active(!fs_btn.is_active()),
                    UiShortcutCommand::ToggleLandscape => land_btn.set_active(!land_btn.is_active()),
                    UiShortcutCommand::ToggleMute => mute_btn.set_active(!mute_btn.is_active()),
                    UiShortcutCommand::LockScreen => {
                        if wake_lock_sw.is_sensitive() {
                            wake_lock_sw.set_active(true);
                        } else {
                            status.set_label("Start a paired mirroring session before locking iPhone.");
                        }
                    }
                    UiShortcutCommand::CopyOcr | UiShortcutCommand::GrabLink => {
                        let links_mode = matches!(cmd, UiShortcutCommand::GrabLink);
                        if !mirror_active.get() {
                            status.set_label("Start mirroring before capturing screen text or links.");
                            continue;
                        }
                        let Some(tex) = pic
                            .paintable()
                            .and_then(|p| p.downcast::<gtk::gdk::Texture>().ok())
                        else {
                            status.set_label("No rendered video frame available yet.");
                            continue;
                        };
                        let w = tex.width();
                        let h = tex.height();
                        if w <= 0 || h <= 0 {
                            status.set_label("Decoded frame dimensions are empty.");
                            continue;
                        }
                        let stride = (w as usize).saturating_mul(4);
                        let mut bgra = vec![0u8; stride.saturating_mul(h as usize)];
                        tex.download(&mut bgra, stride);
                        let frame = DecodedVideoFrame {
                            width: w as u32,
                            height: h as u32,
                            stride,
                            bgra,
                        };
                        status.set_label(if links_mode {
                            "Extracting URLs from screen..."
                        } else {
                            "Running offline OCR on frame..."
                        });
                        let tx = ocr_tx.clone();
                        let _ = thread::Builder::new()
                            .name("iphone-ocr-capture".to_string())
                            .spawn(move || {
                                let out = if links_mode {
                                    linux_ocr::extract_text_and_links_for_links(&frame).and_then(|o| {
                                        if o.links.is_empty() {
                                            Err("No URLs detected on screen.".to_string())
                                        } else {
                                            Ok((true, o.links.join("\n")))
                                        }
                                    })
                                } else {
                                    linux_ocr::extract_text_and_links(&frame).map(|o| (false, o.text))
                                };
                                let _ = tx.send(out);
                                wake_bg_ui_pumps();
                            });
                    }
                    UiShortcutCommand::ClearCache => {
                        iphone_link_apple::hid::clear_typed_lines_buffer();
                        IPHONE_CLIPBOARD_SOURCE_ACTIVE.store(false, Ordering::SeqCst);
                        clip_snap.borrow_mut().clear();
                        if let Ok(mut pool) = frame_pool.lock() {
                            pool.clear();
                        }
                        status.set_label("Cleared input, clipboard snapshot, and frame caches.");
                        toast("Caches cleared.");
                    }
                    UiShortcutCommand::ToggleKeyboard => {
                        let next = !router.config_snapshot().keyboard_enabled;
                        router.update_config(|c| c.keyboard_enabled = next);
                        status.set_label(if next {
                            "Direct PC keyboard typing enabled."
                        } else {
                            "Direct PC keyboard typing paused (Ctrl+K)."
                        });
                    }
                    UiShortcutCommand::IphoneCopied => {
                        IPHONE_CLIPBOARD_SOURCE_ACTIVE.store(true, Ordering::SeqCst);
                        if let Some(display) = gtk::gdk::Display::default() {
                            let snap = clip_snap.clone();
                            display.clipboard().read_text_async(
                                None::<&gtk::gio::Cancellable>,
                                move |res| {
                                    *snap.borrow_mut() = res
                                        .ok()
                                        .flatten()
                                        .map(|s| s.to_string())
                                        .unwrap_or_default();
                                },
                            );
                        }
                    }
                    UiShortcutCommand::SmartPaste => {
                        if let Some(display) = gtk::gdk::Display::default() {
                            let paste_fn = paste.clone();
                            let snap = clip_snap.clone();
                            let st = status.clone();
                            display.clipboard().read_text_async(
                                None::<&gtk::gio::Cancellable>,
                                move |res| {
                                    let current = res.ok().flatten().unwrap_or_default();
                                    let iphone_active = IPHONE_CLIPBOARD_SOURCE_ACTIVE
                                        .load(Ordering::SeqCst);
                                    let same_snap = current == *snap.borrow();
                                    if iphone_active && same_snap {
                                        if let Some(steps) =
                                            iphone_link_apple::hid::generate_ios_shortcut_steps(
                                                "paste",
                                            )
                                        {
                                            let _ = thread::Builder::new()
                                                .name("iphone-ios-paste".to_string())
                                                .spawn(move || {
                                                    let _ = iphone_link_apple::hid::dispatch_physical_key_steps_nonblocking(&steps);
                                                });
                                            st.set_label("Pasted on iPhone (iOS clipboard).");
                                        }
                                    } else {
                                        IPHONE_CLIPBOARD_SOURCE_ACTIVE
                                            .store(false, Ordering::SeqCst);
                                        paste_fn();
                                    }
                                },
                            );
                        } else {
                            paste();
                        }
                    }
                    UiShortcutCommand::PastePcText => {
                        IPHONE_CLIPBOARD_SOURCE_ACTIVE.store(false, Ordering::SeqCst);
                        paste();
                    }
                    UiShortcutCommand::WakeUnlock => wake_btn.emit_clicked(),
                    UiShortcutCommand::ToggleStealth => {
                        if stealth_sw.is_sensitive() {
                            stealth_sw.set_active(!stealth_sw.is_active());
                        }
                    }
                    UiShortcutCommand::SwipeBack => {
                        let tx = dev_tx.clone();
                        let _ = thread::Builder::new()
                            .name("iphone-shortcut-back".to_string())
                            .spawn(move || {
                                let result = match perform_device_action("back") {
                                    Ok(true) => Ok("Back swipe sent to iPhone.".into()),
                                    Ok(false) => {
                                        Err("HID control unavailable for swipe back.".into())
                                    }
                                    Err(err) => Err(err),
                                };
                                let _ = tx.send(DeviceActionUpdate {
                                    action_id: usize::MAX,
                                    result,
                                });
                                wake_bg_ui_pumps();
                            });
                    }
                }
            }
        }
    });

    // System Tray (StatusNotifierItem via D-Bus, event-driven without periodic polling)
    let (tray_tx, tray_rx) = mpsc::channel::<TrayEvent>();
    let tray_host = Rc::new(RefCell::new(Some(LinuxTrayHost::start(
        tray_tx,
        wake_bg_ui_pumps,
        TrayStateSnapshot {
            startup: launch_startup_switch.is_active(),
            landscape: landscape_btn.is_active(),
            stealth: stealth_quick_switch.is_active(),
            muted: quick_mute_btn.is_active(),
            mirror_active: mirror_active_flag.get(),
        },
    ))));
    let sync_tray_state: Rc<dyn Fn()> = {
        let tray_host = tray_host.clone();
        let startup_sw = launch_startup_switch.clone();
        let land_btn = landscape_btn.clone();
        let stealth_sw = stealth_quick_switch.clone();
        let mute_btn = quick_mute_btn.clone();
        let mirror_act = mirror_active_flag.clone();
        Rc::new(move || {
            if let Some(ref host) = *tray_host.borrow() {
                host.update_state(TrayStateSnapshot {
                    startup: startup_sw.is_active(),
                    landscape: land_btn.is_active(),
                    stealth: stealth_sw.is_active(),
                    muted: mute_btn.is_active(),
                    mirror_active: mirror_act.get(),
                });
            }
        })
    };
    *sync_tray_hook.borrow_mut() = Some(sync_tray_state.clone());
    {
        let sync = sync_tray_state.clone();
        launch_startup_switch.connect_active_notify(move |_| sync());
    }
    {
        let sync = sync_tray_state.clone();
        landscape_btn.connect_toggled(move |_| sync());
    }
    {
        let sync = sync_tray_state.clone();
        stealth_quick_switch.connect_active_notify(move |_| sync());
    }
    {
        let sync = sync_tray_state.clone();
        quick_mute_btn.connect_toggled(move |_| sync());
    }
    register_bg_ui_pump({
        let win = window.clone();
        let startup_sw = launch_startup_switch.clone();
        let land_btn = landscape_btn.clone();
        let stealth_sw = stealth_quick_switch.clone();
        let mute_btn = quick_mute_btn.clone();
        let check_upd = trigger_update_check.clone();
        let quitting = quitting_flag.clone();
        let sync = sync_tray_state.clone();
        move || {
            let mut handled_any = false;
            while let Ok(ev) = tray_rx.try_recv() {
                handled_any = true;
                match ev {
                    TrayEvent::ToggleWindow => {
                        if win.is_visible() {
                            win.set_visible(false);
                        } else {
                            win.present();
                        }
                    }
                    TrayEvent::ToggleStartup => startup_sw.set_active(!startup_sw.is_active()),
                    TrayEvent::ToggleLandscape => land_btn.set_active(!land_btn.is_active()),
                    TrayEvent::ToggleStealth => {
                        if stealth_sw.is_sensitive() {
                            stealth_sw.set_active(!stealth_sw.is_active());
                        }
                    }
                    TrayEvent::ToggleMute => mute_btn.set_active(!mute_btn.is_active()),
                    TrayEvent::CheckUpdates => {
                        win.present();
                        check_upd();
                    }
                    TrayEvent::Quit => {
                        quitting.set(true);
                        win.close();
                    }
                }
            }
            if handled_any {
                sync();
            }
        }
    });

    window.connect_close_request({
        let clipboard_server = clipboard_server.clone();
        let close_to_tray = close_to_tray_flag.clone();
        let quitting = quitting_flag.clone();
        let tray_host = tray_host.clone();
        let settings = app_settings.clone();
        let app = app.clone();
        let inhibit_cookie = inhibit_cookie.clone();
        let app_hold = app_hold_guard.clone();
        move |win| {
            if close_to_tray.get() && !quitting.get() {
                win.set_visible(false);
                return gtk::glib::Propagation::Stop;
            }
            if let Some(cookie) = inhibit_cookie.take() {
                app.uninhibit(cookie);
            }
            iphone_link_audio::stop_global_pc_audio_bridge();
            let (rs, auto_lock) = {
                let s = settings.borrow();
                (s.restore_steps, s.auto_lock_on_disconnect)
            };
            if let Err(error) = run_disconnect_hid_prepare(rs, auto_lock) {
                eprintln!("Could not prepare iPhone HID before closing: {error}");
            }
            let _ = close_scan_commands.send(ScanCommand::Stop);
            let _ = close_mirror_commands.send(MirrorCommand::Shutdown);
            if let Some(server) = clipboard_server.borrow_mut().as_mut() {
                server.stop();
            }
            *tray_host.borrow_mut() = None;
            *app_hold.borrow_mut() = None;
            gtk::glib::Propagation::Proceed
        }
    });

    if START_MINIMIZED.swap(false, Ordering::SeqCst) {
        window.set_visible(false);
    } else {
        window.present();
    }
}

fn set_clipboard_text(text: &str, status: &gtk::Label, success_message: &str) {
    let Some(display) = gtk::gdk::Display::default() else {
        status.set_label("Desktop clipboard unavailable.");
        return;
    };
    IPHONE_CLIPBOARD_SOURCE_ACTIVE.store(false, Ordering::SeqCst);
    display.clipboard().set_text(text);
    status.set_label(success_message);
}

struct DeviceActionUpdate {
    action_id: usize,
    result: Result<String, String>,
}

fn spawn_device_action(
    action_id: usize,
    button: gtk::Button,
    status: gtk::Label,
    updates: Sender<DeviceActionUpdate>,
    action: impl FnOnce() -> Result<String, String> + Send + 'static,
) {
    let spawn_result = thread::Builder::new()
        .name("iphone-device-action".to_string())
        .spawn(move || {
            let result = action();
            let _ = updates.send(DeviceActionUpdate { action_id, result });
            wake_bg_ui_pumps();
        });
    if let Err(error) = spawn_result {
        button.set_sensitive(true);
        status.set_label(&format!("Could not start device action: {error}"));
    } else {
        button.set_sensitive(false);
    }
}

fn attach_device_action_updates(
    updates: Receiver<DeviceActionUpdate>,
    status: gtk::Label,
    buttons: Vec<gtk::Button>,
) {
    register_bg_ui_pump(move || {
        while let Ok(update) = updates.try_recv() {
            if let Some(button) = buttons.get(update.action_id) {
                button.set_sensitive(true);
            }
            match update.result {
                Ok(message) => status.set_label(&message),
                Err(error) => status.set_label(&error),
            }
        }
    });
}

fn validate_passcode(passcode: &str) -> Result<String, String> {
    if !(4..=8).contains(&passcode.len()) || !passcode.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("iPhone passcode must contain 4–8 ASCII digits.".to_string());
    }
    Ok(passcode.to_string())
}

fn prevent_spin_scroll_when_unfocused(spin: &gtk::SpinButton) {
    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    scroll.set_propagation_phase(gtk::PropagationPhase::Capture);
    let spin_weak = spin.downgrade();
    scroll.connect_scroll(move |_, _, _| {
        if spin_weak.upgrade().is_some_and(|w| w.has_focus()) {
            gtk::glib::Propagation::Proceed
        } else {
            gtk::glib::Propagation::Stop
        }
    });
    spin.add_controller(scroll);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AutoConnectOutcome {
    unlocked: bool,
    stealthed: bool,
}

fn execute_auto_connect_plan<FUnlock, FStealth>(
    auto_unlock: bool,
    auto_stealth: bool,
    restore_steps: u32,
    cancel: &AtomicBool,
    load_pin: impl FnOnce() -> Option<String>,
    mut unlock_fn: FUnlock,
    mut stealth_fn: FStealth,
) -> Result<AutoConnectOutcome, String>
where
    FUnlock: FnMut(&str) -> Result<bool, String>,
    FStealth: FnMut(u32) -> Result<String, String>,
{
    if cancel.load(Ordering::SeqCst) {
        return Ok(AutoConnectOutcome {
            unlocked: false,
            stealthed: false,
        });
    }
    let mut unlocked = false;
    if auto_unlock {
        if let Some(pin) = load_pin() {
            if validate_passcode(&pin).is_ok() {
                unlocked = unlock_fn(&pin)?;
            }
            drop(pin);
        }
    }
    if cancel.load(Ordering::SeqCst) {
        return Ok(AutoConnectOutcome {
            unlocked,
            stealthed: false,
        });
    }
    if unlocked && auto_stealth {
        for _ in 0..9u8 {
            if cancel.load(Ordering::SeqCst) {
                return Ok(AutoConnectOutcome {
                    unlocked,
                    stealthed: false,
                });
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    let mut stealthed = false;
    if auto_stealth && !cancel.load(Ordering::SeqCst) {
        stealth_fn(restore_steps)?;
        stealthed = true;
    }
    Ok(AutoConnectOutcome { unlocked, stealthed })
}

static STEALTH_SERIAL_LOCK: Mutex<()> = Mutex::new(());
static STEALTH_OP_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static WAKE_LOCK_SERIAL_LOCK: Mutex<()> = Mutex::new(());
static WAKE_LOCK_OP_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static MUTE_SERIAL_LOCK: Mutex<()> = Mutex::new(());
static HID_LIFECYCLE_LOCK: Mutex<()> = Mutex::new(());

#[inline]
fn next_stealth_op_gen() -> u64 {
    STEALTH_OP_GEN.fetch_add(1, Ordering::SeqCst) + 1
}

#[inline]
fn next_wake_lock_op_gen() -> u64 {
    WAKE_LOCK_OP_GEN.fetch_add(1, Ordering::SeqCst) + 1
}

fn execute_lock_switch_wake_flow<FPin, FCurrent, FUnlock, FWake, FStealth>(
    restore_steps: u32,
    mut is_current: FCurrent,
    load_pin: FPin,
    mut unlock_fn: FUnlock,
    mut wake_fn: FWake,
    mut stealth_fn: FStealth,
) -> Result<(String, Option<bool>), String>
where
    FCurrent: FnMut() -> bool,
    FPin: FnOnce() -> Option<String>,
    FUnlock: FnMut(&str) -> Result<bool, String>,
    FWake: FnMut() -> Result<bool, String>,
    FStealth: FnMut(u32) -> Result<String, String>,
{
    let unlocked = match load_pin().filter(|pin| validate_passcode(pin).is_ok()) {
        Some(pin) => {
            let ok = unlock_fn(&pin)?;
            drop(pin);
            if !ok {
                return Err("The iPhone did not accept the wake and unlock HID sequence.".into());
            }
            true
        }
        None => {
            if !wake_fn()? {
                return Err("HID control unavailable for waking iPhone.".into());
            }
            false
        }
    };

    let wait_slices = if unlocked { 9u8 } else { 4u8 };
    for _ in 0..wait_slices {
        if !is_current() {
            return Ok(("Superseded by newer Lock toggle.".into(), None));
        }
        thread::sleep(Duration::from_millis(50));
    }
    if !is_current() {
        return Ok(("Superseded by newer Lock toggle.".into(), None));
    }

    stealth_fn(restore_steps)?;
    let msg = if unlocked {
        "iPhone woken, unlocked, and Stealth Dim enabled."
    } else {
        "iPhone woken and Stealth Dim enabled (save a PIN in Preferences for auto-unlock)."
    };
    Ok((msg.into(), Some(true)))
}

fn set_iphone_wake_or_lock_serialized(
    want_lock: bool,
    restore_steps: u32,
    op_gen: u64,
) -> Result<(String, Option<bool>), String> {
    let _guard = WAKE_LOCK_SERIAL_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if WAKE_LOCK_OP_GEN.load(Ordering::Acquire) != op_gen {
        return Ok(("Superseded by newer Lock toggle.".into(), None));
    }
    if !iphone_link_apple::physical_stream::is_physical_hid_active() {
        return Err("Start a paired mirroring session before using Lock.".into());
    }
    if want_lock {
        let res = iphone_link_apple::hid::lock_iphone_screen_with_hold(true);
        if !res.ok {
            Err("Could not lock iPhone through active HID session.".into())
        } else if res.dispatched {
            Ok((
                if res.stealth_restored {
                    "iPhone locked (stealth brightness restored).".into()
                } else {
                    "iPhone locked.".into()
                },
                res.stealth_restored.then_some(false),
            ))
        } else {
            Ok(("Lock request debounced cleanly.".into(), None))
        }
    } else {
        execute_lock_switch_wake_flow(
            restore_steps,
            || WAKE_LOCK_OP_GEN.load(Ordering::Acquire) == op_gen,
            || iphone_link_apple::hid::load_decrypted_pin().ok().flatten(),
            |pin| Ok(iphone_link_apple::hid::wake_and_unlock_iphone(pin).dispatched),
            iphone_link_apple::hid::wake_iphone_screen,
            |rs| set_iphone_stealth_dim_serialized(true, rs, next_stealth_op_gen()),
        )
    }
}

fn set_iphone_mute_serialized(want_mute: bool) -> Result<String, String> {
    let _guard = MUTE_SERIAL_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !iphone_link_apple::physical_stream::is_physical_hid_active() {
        return Err("Start a paired mirroring session before toggling iPhone Mute.".into());
    }
    match perform_device_action("mute") {
        Ok(true) => Ok(if want_mute {
            "iPhone mute toggled on.".into()
        } else {
            "iPhone mute toggled off.".into()
        }),
        Ok(false) => Err("HID control unavailable for Mute.".into()),
        Err(e) => Err(e),
    }
}

fn set_iphone_stealth_dim_serialized(
    enabled: bool,
    restore_steps: u32,
    op_gen: u64,
) -> Result<String, String> {
    let _guard = STEALTH_SERIAL_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if STEALTH_OP_GEN.load(Ordering::Acquire) != op_gen {
        return Ok("Superseded by newer Stealth Dim toggle.".into());
    }
    set_iphone_stealth_dim(enabled, restore_steps)
}

fn set_iphone_stealth_dim(enabled: bool, restore_steps: u32) -> Result<String, String> {
    if !iphone_link_apple::physical_stream::is_physical_hid_active() {
        return Err("Start a paired mirroring session before changing iPhone brightness.".into());
    }
    if iphone_link_apple::hid::is_stealth_dim_active() == enabled {
        return Ok(if enabled {
            "Stealth dim is already active.".into()
        } else {
            "iPhone brightness is already restored.".into()
        });
    }
    let clean_restore = restore_steps.clamp(1, 16) as usize;
    let result = iphone_link_apple::hid::set_iphone_physical_brightness(
        if enabled { "min" } else { "restore" },
        if enabled { 16 } else { clean_restore },
        false,
    );
    if !result.ok {
        return Err("iPhone brightness action failed.".into());
    }
    Ok(if result.skipped {
        if enabled {
            "Stealth dim is already active.".into()
        } else {
            "iPhone brightness is already restored.".into()
        }
    } else if enabled {
        "Stealth dim HID sequence queued.".into()
    } else {
        "Brightness restore HID sequence queued.".into()
    })
}

fn restore_stealth_dim_before_hid_shutdown(restore_steps: u32) -> Result<(), String> {
    if !iphone_link_apple::hid::is_stealth_dim_active() {
        return Ok(());
    }
    if !iphone_link_apple::physical_stream::is_physical_hid_active() {
        return Err(
            "Stealth dim active, but HID unavailable; brightness could not be restored.".into(),
        );
    }
    let clean_restore = restore_steps.clamp(1, 16) as usize;
    let restored =
        iphone_link_apple::hid::set_iphone_physical_brightness("restore", clean_restore, false);
    if !restored.ok {
        return Err("Could not queue iPhone brightness restore over HID.".into());
    }
    if !restored.skipped {
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DisconnectHidOutcome {
    restored_stealth: bool,
    locked_screen: bool,
}

fn prepare_hid_before_disconnect<FRestore, FLock>(
    hid_active: bool,
    stealth_active: bool,
    auto_lock: bool,
    restore_steps: u32,
    mut restore_fn: FRestore,
    mut lock_fn: FLock,
) -> Result<DisconnectHidOutcome, String>
where
    FRestore: FnMut(u32) -> Result<bool, String>,
    FLock: FnMut() -> Result<bool, String>,
{
    if !hid_active {
        return Ok(DisconnectHidOutcome {
            restored_stealth: false,
            locked_screen: false,
        });
    }
    let mut restored_stealth = false;
    let mut first_err: Option<String> = None;
    if stealth_active {
        match restore_fn(restore_steps) {
            Ok(did_restore) => restored_stealth = did_restore,
            Err(err) => first_err = Some(err),
        }
    }
    let mut locked_screen = false;
    if auto_lock {
        match lock_fn() {
            Ok(did_lock) => locked_screen = did_lock,
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }
    if let Some(err) = first_err {
        Err(err)
    } else {
        Ok(DisconnectHidOutcome {
            restored_stealth,
            locked_screen,
        })
    }
}

fn run_disconnect_hid_prepare(
    restore_steps: u32,
    auto_lock: bool,
) -> Result<DisconnectHidOutcome, String> {
    let _lifecycle_guard = HID_LIFECYCLE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let hid_active = iphone_link_apple::physical_stream::is_physical_hid_active();
    let stealth_active = iphone_link_apple::hid::is_stealth_dim_active();
    prepare_hid_before_disconnect(
        hid_active,
        stealth_active,
        auto_lock,
        restore_steps,
        |steps| {
            restore_stealth_dim_before_hid_shutdown(steps)?;
            Ok(true)
        },
        || {
            let result = iphone_link_apple::hid::lock_iphone_screen_with_hold(true);
            if !result.ok {
                return Err("Could not auto-lock iPhone over active HID session.".to_string());
            }
            if result.dispatched {
                thread::sleep(Duration::from_millis(80));
            }
            Ok(result.dispatched)
        },
    )
}

fn scan_loop(
    updates: Sender<Result<(Vec<DeviceSummary>, Option<String>), String>>,
    commands: Receiver<ScanCommand>,
    mirror_active: Arc<AtomicBool>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = updates.send(Err(format!(
                "Could not start async USB client: {error}"
            )));
            wake_bg_ui_pumps();
            return;
        }
    };

    let mut probe_wifi_next = false;
    let mut bypass_info_cache = true;
    let mut info_cache: std::collections::HashMap<String, (bool, iphone_link_apple::link::Info)> =
        std::collections::HashMap::new();
    loop {
        let probe_now = probe_wifi_next;
        let refresh_now = bypass_info_cache;
        probe_wifi_next = false;
        bypass_info_cache = false;
        let result = runtime.block_on(async {
            match tokio::time::timeout(
                Duration::from_secs(4),
                scan_devices_with_probe(probe_now, refresh_now, &mut info_cache),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err("Timed out querying devices".to_string()),
            }
        });
        if updates.send(result).is_err() {
            break;
        }
        wake_bg_ui_pumps();

        loop {
            match commands.recv_timeout(Duration::from_secs(6)) {
                Ok(ScanCommand::Refresh) => {
                    bypass_info_cache = true;
                    break;
                }
                Ok(ScanCommand::ScanWifi) => {
                    probe_wifi_next = true;
                    bypass_info_cache = true;
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {
                    // Suspend periodic usbmuxd + TLS Lockdown probing while mirroring is live
                    // to avoid waking iPhone lockdownd/Wi-Fi or burning host/device CPU.
                    if mirror_active.load(Ordering::Acquire) {
                        continue;
                    }
                    break;
                }
                Ok(ScanCommand::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

async fn scan_devices_with_probe(
    probe_wifi: bool,
    bypass_cache: bool,
    info_cache: &mut std::collections::HashMap<String, (bool, iphone_link_apple::link::Info)>,
) -> Result<(Vec<DeviceSummary>, Option<String>), String> {
    let mut summaries = Vec::new();
    let mut seen_usb_udids = std::collections::HashSet::new();
    let mut usbmux_error = None;
    let paired_wifi_set: std::collections::HashSet<String> =
        iphone_link_apple::wifi::wifi_paired_udids().into_iter().collect();

    match UsbmuxdAddr::default().connect(1).await {
        Ok(mut usbmuxd) => match usbmuxd.get_devices().await {
            Ok(devices) => {
                for device in devices {
                    let (connection, network_ip) = match &device.connection_type {
                        Connection::Usb => ("USB", None),
                        Connection::Network(address) => ("Wi-Fi", Some(address.to_string())),
                        Connection::Unknown(_) => ("Unknown", None),
                    };
                    let paired = usbmuxd.get_pair_record(&device.udid).await.is_ok();
                    let wifi_state = iphone_link_apple::wifi::get_device_wifi_state(&device.udid);
                    let wifi_paired = paired_wifi_set.contains(&device.udid);
                    if connection == "Wi-Fi"
                        && !wifi_paired
                        && iphone_link_apple::wifi::is_device_wifi_forgotten(&device.udid)
                    {
                        continue;
                    }
                    let wifi_ip = network_ip.or_else(|| {
                        wifi_state
                            .get("last_ip")
                            .and_then(|value| value.as_str())
                            .filter(|value| !value.is_empty())
                            .map(str::to_string)
                    });
                    let wifi_reachable = wifi_state
                        .get("reachable")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                        || connection == "Wi-Fi";
                    let info = if paired {
                        let cached = (!bypass_cache)
                            .then(|| info_cache.get(&device.udid))
                            .flatten()
                            .filter(|(cp, ci)| {
                                *cp == paired
                                    && (!ci.product_type.is_empty() || !ci.name.is_empty())
                            })
                            .map(|(_, ci)| ci.clone());
                        if let Some(ci) = cached {
                            ci
                        } else {
                            let fetched = tokio::time::timeout(
                                Duration::from_secs(2),
                                iphone_link_apple::link::info(&device.udid),
                            )
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .unwrap_or_default();
                            if !fetched.product_type.is_empty() || !fetched.name.is_empty() {
                                info_cache.insert(device.udid.clone(), (paired, fetched.clone()));
                            }
                            fetched
                        }
                    } else {
                        info_cache.remove(&device.udid);
                        iphone_link_apple::link::Info::default()
                    };
                    let model = if info.product_type.is_empty() {
                        "Apple device".to_string()
                    } else {
                        iphone_link_apple::models::resolve_apple_model(&info.product_type)
                            .unwrap_or(&info.product_type)
                            .to_string()
                    };
                    let name = if info.name.is_empty() {
                        model.clone()
                    } else {
                        info.name
                    };
                    let ios_version = if info.version.trim().is_empty() {
                        wifi_state
                            .get("iosVersion")
                            .or_else(|| wifi_state.get("product_version"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim()
                            .to_string()
                    } else {
                        info.version.trim().to_string()
                    };
                    seen_usb_udids.insert(device.udid.clone());
                    summaries.push(DeviceSummary {
                        udid: device.udid,
                        device_id: device.device_id,
                        name,
                        model,
                        ios_version,
                        connection,
                        paired,
                        wifi_ip,
                        wifi_paired,
                        wifi_reachable,
                    });
                }
            }
            Err(error) => {
                usbmux_error = Some(format!("Cannot list USB devices: {error}"));
            }
        },
        Err(error) => {
            usbmux_error = Some(format!("Cannot connect to usbmuxd: {error}"));
        }
    }
    info_cache.retain(|udid, _| seen_usb_udids.contains(udid));

    // Merge saved RemotePairing Wi-Fi devices so wireless iPhones remain visible without USB/usbmuxd.
    let wifi_records = iphone_link_apple::wifi::all_records();
    if !wifi_records.is_empty() {
        let probed_map: std::collections::HashMap<String, (Option<String>, bool)> = if probe_wifi {
            tokio::task::spawn_blocking(|| {
                iphone_link_apple::wifi::probe_all_paired_wifi_devices_parallel(450)
            })
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|p| (p.udid, (p.ip, p.reachable)))
            .collect()
        } else {
            std::collections::HashMap::new()
        };

        for rec in wifi_records {
            if let Some(existing) = summaries.iter_mut().find(|d| d.udid == rec.udid) {
                existing.wifi_paired = true;
                if let Some((ip, reach)) = probed_map.get(&rec.udid) {
                    if ip.is_some() {
                        existing.wifi_ip = ip.clone();
                    }
                    existing.wifi_reachable = *reach;
                }
                continue;
            }
            let st = iphone_link_apple::wifi::get_device_wifi_state(&rec.udid);
            let (probed_ip, probed_reach) = probed_map
                .get(&rec.udid)
                .cloned()
                .unwrap_or((None, false));
            let wifi_ip = probed_ip.or_else(|| {
                st.get("last_ip")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
            let wifi_reachable = probed_reach
                || st
                    .get("reachable")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            let name = st
                .get("device_name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Paired Wi-Fi iPhone")
                .to_string();
            let model = st
                .get("model_name")
                .or_else(|| st.get("product_type"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("iPhone (Wi-Fi)")
                .to_string();
            let ios_version = st
                .get("iosVersion")
                .or_else(|| st.get("product_version"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            summaries.push(DeviceSummary {
                udid: rec.udid,
                device_id: 0,
                name,
                model,
                ios_version,
                connection: "Wi-Fi",
                paired: true,
                wifi_ip,
                wifi_paired: true,
                wifi_reachable,
            });
        }
    }

    Ok((summaries, usbmux_error))
}

fn evaluate_auto_mirror_prereq(
    ios_version: &str,
    codec_support: &iphone_link_video::linux_decoder::LinuxCodecSupport,
    lang_en: bool,
) -> Option<String> {
    if iphone_link_apple::link::resolve_ios_mirror_route(ios_version)
        == iphone_link_apple::link::IosMirrorRoute::AirPlayStandalone
    {
        let ios_disp = ios_version.trim();
        let ver_label = if ios_disp.is_empty() { "< 27" } else { ios_disp };
        return Some(if lang_en {
            format!(
                "This iPhone runs iOS {ver_label}. CoreDevice USB/Wi-Fi mirroring & HID control require iOS 27+."
            )
        } else {
            format!(
                "iPhone Anda menjalankan iOS {ver_label}. Mirroring CoreDevice USB/Wi-Fi & kontrol HID membutuhkan iOS 27+."
            )
        });
    }
    if codec_support.gst_initialized && !codec_support.hevc_ready && codec_support.h264_ready {
        return Some(if lang_en {
            "GStreamer HEVC decoder (h265parse / avdec_h265 / vah265dec) is unavailable on this runtime."
                .to_string()
        } else {
            "Dekoder video HEVC GStreamer tidak tersedia di sistem ini."
                .to_string()
        });
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn dispatch_mirror_for_device(
    udid: &str,
    ios_version: &str,
    wifi_ip: Option<String>,
    use_usb: bool,
    mirror_active: bool,
    start_commands: &Sender<MirrorCommand>,
    start_status: &gtk::Label,
    banner: &gtk::Box,
    banner_label: &gtk::Label,
    selected_udid: &Rc<RefCell<String>>,
    app_settings: &Rc<RefCell<LinuxSettings>>,
    persist_settings: &Rc<dyn Fn()>,
    lang_en: bool,
) {
    if mirror_active {
        start_status.set_label(if lang_en {
            "Mirroring is already running."
        } else {
            "Mirroring sedang berjalan."
        });
        return;
    }
    *selected_udid.borrow_mut() = udid.to_string();
    app_settings.borrow_mut().last_selected_udid = udid.to_string();
    (persist_settings)();
    let codec_support = iphone_link_video::linux_decoder::probe_codec_support_cached();
    if let Some(decision_msg) = evaluate_auto_mirror_prereq(ios_version, codec_support, lang_en) {
        banner_label.set_label(&decision_msg);
        banner.set_visible(true);
        start_status.set_label(&decision_msg);
        return;
    }
    banner.set_visible(false);
    start_status.set_label(if use_usb {
        "Starting USB mirroring..."
    } else {
        "Connecting over Wi-Fi..."
    });
    let cmd = if use_usb {
        MirrorCommand::StartUsb(udid.to_string())
    } else {
        MirrorCommand::StartWifi(udid.to_string(), wifi_ip)
    };
    if start_commands.send(cmd).is_err() {
        start_status.set_label("Mirroring controller unavailable.");
    }
}

#[allow(clippy::too_many_arguments)]
fn attach_scan_updates(
    updates: Receiver<Result<(Vec<DeviceSummary>, Option<String>), String>>,
    window: adw::ApplicationWindow,
    wizard_hub: device_manager::DeviceWizardHub,
    stack: gtk::Stack,
    status_page: adw::StatusPage,
    list: gtk::ListBox,
    anti_blank_banner: gtk::Box,
    anti_blank_label: gtk::Label,
    message: gtk::Label,
    mirror_status: gtk::Label,
    mirror_commands: Sender<MirrorCommand>,
    scan_commands: Sender<ScanCommand>,
    selected_udid: Rc<RefCell<String>>,
    active_transport: Rc<RefCell<String>>,
    mirror_active: Rc<Cell<bool>>,
    app_settings: Rc<RefCell<LinuxSettings>>,
    persist_settings: Rc<dyn Fn()>,
    lang_en: Rc<Cell<bool>>,
) -> Rc<dyn Fn()> {
    let last_snapshot: Rc<RefCell<Option<Result<(Vec<DeviceSummary>, Option<String>), String>>>> =
        Rc::new(RefCell::new(None));

    let render_snapshot: Rc<dyn Fn()> = {
        let snap_slot = last_snapshot.clone();
        let window = window.clone();
        let wizard_hub = wizard_hub.clone();
        let stack = stack.clone();
        let status_page = status_page.clone();
        let list = list.clone();
        let anti_blank_banner = anti_blank_banner.clone();
        let anti_blank_label = anti_blank_label.clone();
        let message = message.clone();
        let mirror_status = mirror_status.clone();
        let mirror_commands = mirror_commands.clone();
        let scan_commands = scan_commands.clone();
        let selected_udid = selected_udid.clone();
        let active_transport = active_transport.clone();
        let mirror_active = mirror_active.clone();
        let app_settings = app_settings.clone();
        let persist_settings = persist_settings.clone();
        let lang_en = lang_en.clone();
        Rc::new(move || {
            let guard = snap_slot.borrow();
            let Some(ref update) = *guard else {
                return;
            };
            let en = lang_en.get();
            let wifi_tab = active_transport.borrow().as_str() == "wifi";
            status_page.set_icon_name(Some(if wifi_tab {
                "network-wireless-symbolic"
            } else {
                "phone-symbolic"
            }));
            match update {
                Ok((devices, Some(usbmux_err))) if devices.is_empty() => {
                    wizard_hub.update_devices(Vec::new());
                    status_page.set_title(if wifi_tab {
                        if en {
                            "No saved Wi-Fi devices"
                        } else {
                            "Belum ada perangkat Wi-Fi tersimpan"
                        }
                    } else if en {
                        "usbmuxd unreachable"
                    } else {
                        "usbmuxd tidak terjangkau"
                    });
                    status_page.set_description(Some(&format!(
                        "{usbmux_err}\n\n{}",
                        if en {
                            "Start the host usbmuxd service for USB mirroring or scan saved Wi-Fi devices below."
                        } else {
                            "Jalankan layanan usbmuxd di host untuk USB mirroring atau pindai Wi-Fi tersimpan di bawah."
                        }
                    )));
                    stack.set_visible_child_name("status");
                    message.set_label(if en {
                        "Check that system usbmuxd service is running or use Wi-Fi."
                    } else {
                        "Pastikan layanan sistem usbmuxd berjalan atau gunakan Wi-Fi."
                    });
                }
                Ok((devices, _)) if devices.is_empty() => {
                    wizard_hub.update_devices(Vec::new());
                    if wifi_tab {
                        status_page.set_title(if en {
                            "No paired Wi-Fi devices"
                        } else {
                            "Belum ada perangkat Wi-Fi terpasang"
                        });
                        status_page.set_description(Some(if en {
                            "Connect via USB first or click Add Device to enable wireless Wi-Fi mirroring."
                        } else {
                            "Sambungkan via USB terlebih dahulu atau klik Tambah untuk mengatur mirroring Wi-Fi."
                        }));
                    } else {
                        status_page.set_title(if en {
                            "Connect your iPhone"
                        } else {
                            "Hubungkan iPhone Anda"
                        });
                        status_page.set_description(Some(if en {
                            "Connect via USB, unlock it, and approve Trust This Computer — or switch to the Wi-Fi tab."
                        } else {
                            "Sambungkan via USB, buka kunci, dan ketuk Percayai Komputer Ini — atau pindah ke tab Wi-Fi."
                        }));
                    }
                    stack.set_visible_child_name("status");
                    message.set_label(if en {
                        "No iPhones found for this transport."
                    } else {
                        "Belum ada iPhone ditemukan pada tab ini."
                    });
                }
                Ok((devices, usbmux_err)) => {
                    let wizard_items: Vec<device_manager::WizardDeviceInfo> = devices
                        .iter()
                        .map(|d| device_manager::WizardDeviceInfo {
                            udid: d.udid.clone(),
                            name: d.name.clone(),
                            model: d.model.clone(),
                            ios_version: d.ios_version.clone(),
                            connection: d.connection,
                            paired: d.paired,
                            wifi_ip: d.wifi_ip.clone(),
                            wifi_paired: d.wifi_paired,
                            wifi_reachable: d.wifi_reachable,
                        })
                        .collect();
                    wizard_hub.update_devices(wizard_items);
                    while let Some(row) = list.first_child() {
                        list.remove(&row);
                    }
                    if selected_udid.borrow().is_empty() {
                        if let Some(first_paired) = devices.iter().find(|d| d.paired) {
                            *selected_udid.borrow_mut() = first_paired.udid.clone();
                        }
                    }

                    let filtered: Vec<&DeviceSummary> = devices
                        .iter()
                        .filter(|d| {
                            if wifi_tab {
                                d.wifi_paired || d.connection == "Wi-Fi" || d.wifi_ip.is_some()
                            } else {
                                d.connection == "USB"
                            }
                        })
                        .collect();

                    if filtered.is_empty() {
                        if wifi_tab {
                            status_page.set_title(if en {
                                "No paired Wi-Fi iPhone"
                            } else {
                                "Belum ada iPhone Wi-Fi terpasang"
                            });
                            status_page.set_description(Some(if en {
                                "Plug in via USB and click Pair USB or open Add Device to configure Wi-Fi."
                            } else {
                                "Colokkan USB lalu klik Atur USB atau buka Tambah untuk mengatur Wi-Fi."
                            }));
                        } else {
                            status_page.set_title(if en {
                                "No iPhone connected via USB"
                            } else {
                                "Tidak ada iPhone terhubung via USB"
                            });
                            status_page.set_description(Some(if en {
                                "Plug in your USB cable or switch to the Wi-Fi tab for paired wireless devices."
                            } else {
                                "Colokkan kabel USB atau pindah ke tab Wi-Fi untuk perangkat nirkabel tersimpan."
                            }));
                        }
                        stack.set_visible_child_name("status");
                        message.set_label(if wifi_tab {
                            if en {
                                "No Wi-Fi devices configured yet."
                            } else {
                                "Belum ada perangkat Wi-Fi terpasang."
                            }
                        } else if en {
                            "Waiting for USB iPhone."
                        } else {
                            "Menunggu iPhone USB."
                        });
                        return;
                    }

                    for &device in &filtered {
                        let short_id: String = device.udid.chars().take(8).collect();
                        let mode_badge = if wifi_tab { "Wi-Fi" } else { device.connection };
                        let subtitle = if !device.paired {
                            format!("{short_id} • Unlock iPhone and approve pairing")
                        } else if let Some(ref ip) = device.wifi_ip {
                            let reach = if device.wifi_reachable {
                                "Wi-Fi ready"
                            } else {
                                "Wi-Fi saved"
                            };
                            format!("{} • {} • {} ({})", device.model, short_id, reach, ip)
                        } else if device.wifi_paired {
                            format!("{} • {} • Wi-Fi paired", device.model, short_id)
                        } else {
                            format!("{} • {} • Paired", device.model, short_id)
                        };
                        let row = adw::ActionRow::builder()
                            .title(escape_adw(&format!("{} ({mode_badge})", device.name)))
                            .subtitle(escape_adw(&subtitle))
                            .build();
                        row.add_prefix(&gtk::Image::from_icon_name(if device.paired {
                            "emblem-ok-symbolic"
                        } else {
                            "dialog-warning-symbolic"
                        }));

                        let start = gtk::Button::with_label("Mirror");
                        start.add_css_class("suggested-action");
                        start.set_sensitive(device.paired);
                        start.set_valign(gtk::Align::Center);
                        start.connect_clicked({
                            let start_commands = mirror_commands.clone();
                            let start_status = mirror_status.clone();
                            let banner = anti_blank_banner.clone();
                            let banner_label = anti_blank_label.clone();
                            let udid = device.udid.clone();
                            let ios_version = device.ios_version.clone();
                            let wifi_ip = device.wifi_ip.clone();
                            let dev_conn = device.connection;
                            let active_tr = active_transport.clone();
                            let mirror_act = mirror_active.clone();
                            let sel_udid = selected_udid.clone();
                            let settings = app_settings.clone();
                            let persist = persist_settings.clone();
                            let lang = lang_en.clone();
                            move |_| {
                                let is_usb =
                                    dev_conn == "USB" && active_tr.borrow().as_str() != "wifi";
                                dispatch_mirror_for_device(
                                    &udid,
                                    &ios_version,
                                    wifi_ip.clone(),
                                    is_usb,
                                    mirror_act.get(),
                                    &start_commands,
                                    &start_status,
                                    &banner,
                                    &banner_label,
                                    &sel_udid,
                                    &settings,
                                    &persist,
                                    lang.get(),
                                );
                            }
                        });
                        row.add_suffix(&start);

                        let row_menu_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
                        row_menu_box.set_margin_top(6);
                        row_menu_box.set_margin_bottom(6);
                        row_menu_box.set_margin_start(6);
                        row_menu_box.set_margin_end(6);
                        row_menu_box.set_width_request(195);
                        let row_popover = gtk::Popover::new();
                        row_popover.set_child(Some(&row_menu_box));
                        let row_menu_btn = gtk::MenuButton::builder()
                            .icon_name("view-more-symbolic")
                            .css_classes(["flat"])
                            .popover(&row_popover)
                            .valign(gtk::Align::Center)
                            .tooltip_text(device_manager::tr(en, "Device actions", "Aksi perangkat"))
                            .build();

                        let make_menu_item = |label: &str, sensitive: bool, destructive: bool| {
                            let lbl = gtk::Label::new(Some(label));
                            lbl.set_halign(gtk::Align::Start);
                            lbl.set_xalign(0.0);
                            lbl.set_hexpand(true);
                            let b = gtk::Button::builder().child(&lbl).build();
                            b.add_css_class("flat");
                            b.add_css_class("gnome51-menu-btn");
                            b.set_halign(gtk::Align::Fill);
                            if destructive {
                                b.add_css_class("destructive-action");
                            }
                            b.set_sensitive(sensitive);
                            b
                        };

                        let usb_opt_btn = make_menu_item(
                            device_manager::tr(en, "Mirror via USB", "Mirror lewat USB"),
                            device.connection == "USB" && device.paired,
                            false,
                        );
                        usb_opt_btn.connect_clicked({
                            let pop = row_popover.clone();
                            let start_commands = mirror_commands.clone();
                            let start_status = mirror_status.clone();
                            let banner = anti_blank_banner.clone();
                            let banner_label = anti_blank_label.clone();
                            let udid = device.udid.clone();
                            let ios_version = device.ios_version.clone();
                            let mirror_act = mirror_active.clone();
                            let sel_udid = selected_udid.clone();
                            let settings = app_settings.clone();
                            let persist = persist_settings.clone();
                            let lang = lang_en.clone();
                            move |_| {
                                pop.popdown();
                                dispatch_mirror_for_device(
                                    &udid,
                                    &ios_version,
                                    None,
                                    true,
                                    mirror_act.get(),
                                    &start_commands,
                                    &start_status,
                                    &banner,
                                    &banner_label,
                                    &sel_udid,
                                    &settings,
                                    &persist,
                                    lang.get(),
                                );
                            }
                        });
                        row_menu_box.append(&usb_opt_btn);

                        let wifi_opt_btn = make_menu_item(
                            device_manager::tr(en, "Mirror via Wi-Fi", "Mirror lewat Wi-Fi"),
                            device.wifi_paired && device.paired,
                            false,
                        );
                        wifi_opt_btn.connect_clicked({
                            let pop = row_popover.clone();
                            let start_commands = mirror_commands.clone();
                            let start_status = mirror_status.clone();
                            let banner = anti_blank_banner.clone();
                            let banner_label = anti_blank_label.clone();
                            let udid = device.udid.clone();
                            let ios_version = device.ios_version.clone();
                            let wifi_ip = device.wifi_ip.clone();
                            let mirror_act = mirror_active.clone();
                            let sel_udid = selected_udid.clone();
                            let settings = app_settings.clone();
                            let persist = persist_settings.clone();
                            let lang = lang_en.clone();
                            move |_| {
                                pop.popdown();
                                dispatch_mirror_for_device(
                                    &udid,
                                    &ios_version,
                                    wifi_ip.clone(),
                                    false,
                                    mirror_act.get(),
                                    &start_commands,
                                    &start_status,
                                    &banner,
                                    &banner_label,
                                    &sel_udid,
                                    &settings,
                                    &persist,
                                    lang.get(),
                                );
                            }
                        });
                        row_menu_box.append(&wifi_opt_btn);

                        let setup_wifi_item = make_menu_item(
                            if device.wifi_paired {
                                device_manager::tr(en, "Refresh Wi-Fi (USB)", "Perbarui Wi-Fi (USB)")
                            } else {
                                device_manager::tr(en, "Set up Wi-Fi (USB)", "Atur Wi-Fi (USB)")
                            },
                            device.connection == "USB" && device.paired,
                            false,
                        );
                        setup_wifi_item.connect_clicked({
                            let pop = row_popover.clone();
                            let setup_commands = mirror_commands.clone();
                            let setup_status = mirror_status.clone();
                            let udid = device.udid.clone();
                            move |_| {
                                pop.popdown();
                                setup_status.set_label(
                                    "Configuring Wi-Fi pairing over USB. Keep iPhone unlocked.",
                                );
                                let _ = setup_commands.send(MirrorCommand::SetUpWifi(udid.clone()));
                            }
                        });
                        row_menu_box.append(&setup_wifi_item);

                        row_menu_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

                        let forget_item = make_menu_item(
                            device_manager::tr(en, "Forget Device...", "Hapus Perangkat..."),
                            device.wifi_paired
                                || device.wifi_ip.is_some()
                                || device.connection == "Wi-Fi",
                            true,
                        );
                        if !device.wifi_paired && device.wifi_ip.is_none() && device.connection != "Wi-Fi" {
                            forget_item.set_tooltip_text(Some(device_manager::tr(
                                en,
                                "Only saved Wi-Fi devices can be removed here; revoke USB Trust on iPhone Settings.",
                                "Hanya perangkat Wi-Fi tersimpan yang bisa dihapus di sini; cabut Trust USB dari Pengaturan iPhone.",
                            )));
                        }
                        let wizard_info = device_manager::WizardDeviceInfo {
                            udid: device.udid.clone(),
                            name: device.name.clone(),
                            model: device.model.clone(),
                            ios_version: device.ios_version.clone(),
                            connection: device.connection,
                            paired: device.paired,
                            wifi_ip: device.wifi_ip.clone(),
                            wifi_paired: device.wifi_paired,
                            wifi_reachable: device.wifi_reachable,
                        };
                        forget_item.connect_clicked({
                            let pop = row_popover.clone();
                            let parent = window.clone();
                            let status = mirror_status.clone();
                            let msg = message.clone();
                            let sel_udid = selected_udid.clone();
                            let settings = app_settings.clone();
                            let persist = persist_settings.clone();
                            let scan_tx = scan_commands.clone();
                            let lang = lang_en.clone();
                            move |_| {
                                pop.popdown();
                                let confirm_cb: Rc<dyn Fn(String)> = {
                                    let status = status.clone();
                                    let msg = msg.clone();
                                    let sel_udid = sel_udid.clone();
                                    let settings = settings.clone();
                                    let persist = persist.clone();
                                    let scan_tx = scan_tx.clone();
                                    let en_now = lang.get();
                                    Rc::new(move |udid_to_forget: String| {
                                        match iphone_link_apple::wifi::forget_device(&udid_to_forget) {
                                            Ok(_) => {
                                                if *sel_udid.borrow() == udid_to_forget {
                                                    sel_udid.borrow_mut().clear();
                                                }
                                                if settings.borrow().last_selected_udid
                                                    == udid_to_forget
                                                {
                                                    settings.borrow_mut().last_selected_udid.clear();
                                                    persist();
                                                }
                                                let ok_msg = device_manager::tr(
                                                    en_now,
                                                    "Saved device pairing removed.",
                                                    "Pairing perangkat tersimpan berhasil dihapus.",
                                                );
                                                status.set_label(ok_msg);
                                                msg.set_label(ok_msg);
                                                let _ = scan_tx.send(ScanCommand::Refresh);
                                            }
                                            Err(err) => {
                                                status.set_label(&err);
                                                msg.set_label(&err);
                                            }
                                        }
                                    })
                                };
                                device_manager::confirm_forget_device(
                                    &parent,
                                    &wizard_info,
                                    lang.get(),
                                    confirm_cb,
                                );
                            }
                        });
                        row_menu_box.append(&forget_item);
                        row.add_suffix(&row_menu_btn);
                        list.append(&row);
                    }
                    stack.set_visible_child_name("devices");
                    if usbmux_err.is_some() || wifi_tab {
                        message.set_label(&format!("{} Wi-Fi device(s) ready.", filtered.len()));
                    } else {
                        message.set_label(&format!("{} USB device(s) ready.", filtered.len()));
                    }
                }
                Err(error) => {
                    status_page.set_title("Device scan error");
                    status_page.set_description(Some(&error));
                    stack.set_visible_child_name("status");
                    message.set_label(&error);
                }
            }
        })
    };

    register_bg_ui_pump({
        let snap_slot = last_snapshot.clone();
        let render = render_snapshot.clone();
        move || {
            let mut latest = None;
            while let Ok(update) = updates.try_recv() {
                latest = Some(update);
            }
            if let Some(update) = latest {
                *snap_slot.borrow_mut() = Some(update);
                render();
            }
        }
    });

    render_snapshot
}

fn resolve_should_attempt_auto_bt(
    mirror_active: bool,
    session_ready: bool,
    airplay_active: bool,
    audio_muted: bool,
    audio_off: bool,
    bridge_busy: bool,
    attempts: u8,
    since_last_attempt: Option<Duration>,
) -> bool {
    mirror_active
        && session_ready
        && !airplay_active
        && !audio_muted
        && !audio_off
        && !bridge_busy
        && attempts < 3
        && since_last_attempt.is_none_or(|elapsed| elapsed >= Duration::from_secs(6))
}

#[allow(clippy::too_many_arguments)]
fn attach_mirror_updates(
    updates: Receiver<MirrorUpdate>,
    app: adw::Application,
    window: adw::ApplicationWindow,
    inhibit_cookie: Rc<Cell<Option<u32>>>,
    latest_frame: Arc<Mutex<Option<DecodedVideoFrame>>>,
    frame_pool: FrameBufferPool,
    mirror_ui_wake: Arc<AtomicBool>,
    picture: gtk::Picture,
    discovery_box: adw::Clamp,
    stage_aspect: gtk::AspectFrame,
    connecting_card: gtk::Box,
    conn_title: gtk::Label,
    conn_detail: gtk::Label,
    conn_progress: gtk::ProgressBar,
    anti_blank_banner: gtk::Box,
    anti_blank_label: gtk::Label,
    quick_nav_box: gtk::Box,
    hardware_buttons: Vec<gtk::Button>,
    wake_lock_switch: gtk::Switch,
    mute_switch: gtk::Switch,
    stealth_quick_switch: gtk::Switch,
    message: gtk::Label,
    mirror_status: gtk::Label,
    stop_button: gtk::Button,
    more_controls_section: gtk::Box,
    restart_button: gtk::Button,
    views: gtk::Stack,
    mirror_active_flag: Rc<Cell<bool>>,
    mirror_active_shared: Arc<AtomicBool>,
    frame_geometry: Arc<Mutex<FrameGeometry>>,
    app_settings: Rc<RefCell<LinuxSettings>>,
    display_rotation_deg: Rc<Cell<u16>>,
    airplay_native_landscape: Arc<AtomicBool>,
    suppress_wake_lock_signal: Rc<Cell<bool>>,
    suppress_mute_signal: Rc<Cell<bool>>,
    suppress_stealth_signal: Rc<Cell<bool>>,
    pending_auto_stealth_sync: Arc<AtomicI8>,
    suppress_landscape_signal: Rc<Cell<bool>>,
    landscape_btn: gtk::ToggleButton,
    input_router: Arc<native_input::NativeInputRouter>,
    mirror_commands: Sender<MirrorCommand>,
    scan_commands: Sender<ScanCommand>,
    wizard_hub: device_manager::DeviceWizardHub,
    sync_tray_hook: Rc<RefCell<Option<Rc<dyn Fn()>>>>,
) {
    let mut mirror_active = false;
    let mut first_frame_seen = false;
    let mut session_started_at: Option<Instant> = None;
    let mut running_since_without_frame: Option<Instant> = None;
    let mut preserve_error_message = false;
    let mut last_backend_status_refresh = Instant::now();
    let mut auto_bt_attempts: u8 = 0;
    let mut auto_bt_last_attempt: Option<Instant> = None;
    let mut was_pc_audio_muted = app_settings.borrow().audio_muted;
    let mut auto_connect_started = false;
    let mut auto_connect_cancel: Option<Arc<AtomicBool>> = None;
    let mut last_applied_win_size: Option<(i32, i32)> = None;
    let mut last_synced_stage_aspect: Option<f64> = None;
    let pending_auto_status: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let wake_for_pump = mirror_ui_wake.clone();
    let mirror_active_watch = mirror_active_flag.clone();
    let first_frame_shared = Rc::new(Cell::new(false));
    let first_frame_for_pump = first_frame_shared.clone();
    let first_frame_for_timer = first_frame_shared.clone();
    let watchdog_running = Rc::new(Cell::new(false));

    let ensure_watchdog_running = {
        let active_flag = mirror_active_watch.clone();
        let first_frame_ref = first_frame_for_timer.clone();
        let running = watchdog_running.clone();
        Rc::new(move || {
            if running.replace(true) {
                return;
            }
            let active = active_flag.clone();
            let first = first_frame_ref.clone();
            let running_flag = running.clone();
            let mut idle_ticks = 0u8;
            gtk::glib::timeout_add_local(Duration::from_millis(250), move || {
                if !active.get() {
                    running_flag.set(false);
                    return gtk::glib::ControlFlow::Break;
                }
                let should_pump = if first.get() {
                    idle_ticks = idle_ticks.wrapping_add(1) % 4;
                    idle_ticks == 0
                } else {
                    idle_ticks = 0;
                    true
                };
                if should_pump {
                    pump_mirror_ui_thread_local();
                }
                gtk::glib::ControlFlow::Continue
            });
        })
    };

    let sync_window_to_stage = |win: &adw::ApplicationWindow,
                                 aspect_box: &gtk::AspectFrame,
                                 aspect: f64,
                                 is_mirroring: bool,
                                 last_size: &mut Option<(i32, i32)>| {
        if win.is_fullscreen() {
            return;
        }
        let Some(area) = gnome51_ui::query_monitor_work_area(Some(win)) else {
            return;
        };
        let v_chrome = if is_mirroring
            && aspect_box.is_visible()
            && win.height() > 300
            && aspect_box.height() > 200
        {
            (win.height() - aspect_box.height()).clamp(110, 220)
        } else {
            gnome51_ui::DEFAULT_VERTICAL_CHROME
        };
        let (target_w, target_h) = gnome51_ui::compute_companion_window_size_for_stage(
            area,
            aspect,
            v_chrome,
            gnome51_ui::HORIZONTAL_STAGE_MARGINS,
            is_mirroring,
        );
        if *last_size != Some((target_w, target_h))
            || (win.width() - target_w).abs() >= 2
            || (win.height() - target_h).abs() >= 2
        {
            *last_size = Some((target_w, target_h));
            gnome51_ui::apply_locked_window_size(win, area, target_w, target_h);
        }
    };

    let pump_cb: Rc<RefCell<dyn FnMut()>> = Rc::new(RefCell::new(move || {
        wake_for_pump.store(false, Ordering::Release);
        while let Ok(update) = updates.try_recv() {
            match update {
                MirrorUpdate::Started(udid) => {
                    if let Some(prev) = auto_connect_cancel.take() {
                        prev.store(true, Ordering::SeqCst);
                    }
                    auto_connect_started = false;
                    pending_auto_stealth_sync.store(-1, Ordering::SeqCst);
                    mirror_active = true;
                    first_frame_seen = false;
                    auto_bt_attempts = 0;
                    auto_bt_last_attempt = None;
                    airplay_native_landscape.store(false, Ordering::SeqCst);
                    if inhibit_cookie.get().is_none() {
                        let cookie = app.inhibit(
                            Some(&window),
                            gtk::ApplicationInhibitFlags::IDLE,
                            Some("iPhone mirroring session active"),
                        );
                        if cookie != 0 {
                            inhibit_cookie.set(Some(cookie));
                        }
                    }
                    session_started_at = Some(Instant::now());
                    running_since_without_frame = None;
                    last_synced_stage_aspect = None;
                    display_rotation_deg.set(0);
                    if let Ok(mut g) = frame_geometry.lock() {
                        g.rotation_deg = 0;
                    }
                    input_router.update_config(|c| c.rotation_deg = 0);
                    iphone_link_apple::hid::set_active_rotation_deg(0);
                    suppress_landscape_signal.set(true);
                    landscape_btn.set_active(false);
                    suppress_landscape_signal.set(false);
                    mirror_active_flag.set(true);
                    mirror_active_shared.store(true, Ordering::Release);
                    first_frame_for_pump.set(false);
                    preserve_error_message = false;
                    let on_mirror = views.visible_child_name().as_deref() != Some("settings");
                    stop_button.set_sensitive(true);
                    stop_button.set_visible(on_mirror);
                    more_controls_section.set_visible(true);
                    restart_button.set_sensitive(true);
                    discovery_box.set_visible(false);
                    let startup_aspect = {
                        let (_, _, model, _) =
                            iphone_link_apple::physical_stream::active_session_device_identity();
                        let detected = iphone_link_apple::models::native_screen_aspect_for_model(&model)
                            .unwrap_or(gnome51_ui::DEFAULT_IPHONE_ASPECT_RATIO);
                        gnome51_ui::resolve_profile_aspect_ratio(
                            &app_settings.borrow().device_profile,
                            detected,
                        )
                    };
                    stage_aspect.set_ratio(startup_aspect as f32);
                    stage_aspect.set_visible(true);
                    last_synced_stage_aspect = Some(startup_aspect);
                    sync_window_to_stage(
                        &window,
                        &stage_aspect,
                        startup_aspect,
                        true,
                        &mut last_applied_win_size,
                    );
                    connecting_card.set_visible(true);
                    anti_blank_banner.set_visible(false);
                    quick_nav_box.set_visible(true);
                    for btn in &hardware_buttons {
                        btn.set_sensitive(true);
                    }
                    wake_lock_switch.set_sensitive(true);
                    mute_switch.set_sensitive(true);
                    stealth_quick_switch.set_sensitive(true);
                    if let Some(ref sync) = *sync_tray_hook.borrow() {
                        sync();
                    }
                    ensure_watchdog_running();
                    let short = udid.chars().take(8).collect::<String>();
                    conn_title.set_label(&format!("Connecting to {short}"));
                    conn_detail.set_label("Waiting for secure device handshake...");
                    conn_progress.set_fraction(0.15);
                    mirror_status.set_label("Starting mirror session...");
                }
                MirrorUpdate::Stopped => {
                    if let Some(prev) = auto_connect_cancel.take() {
                        prev.store(true, Ordering::SeqCst);
                    }
                    auto_connect_started = false;
                    auto_bt_attempts = 0;
                    auto_bt_last_attempt = None;
                    if iphone_link_audio::is_global_pc_audio_bridge_active()
                        || iphone_link_audio::is_global_pc_audio_bridge_connecting()
                    {
                        let _ = thread::Builder::new()
                            .name("iphone-bt-disconnect".to_string())
                            .spawn(|| iphone_link_audio::stop_global_pc_audio_bridge());
                    }
                    pending_auto_stealth_sync.store(-1, Ordering::SeqCst);
                    mirror_active = false;
                    first_frame_seen = false;
                    airplay_native_landscape.store(false, Ordering::SeqCst);
                    if let Some(cookie) = inhibit_cookie.take() {
                        app.uninhibit(cookie);
                    }
                    session_started_at = None;
                    running_since_without_frame = None;
                    last_synced_stage_aspect = None;
                    display_rotation_deg.set(0);
                    if let Ok(mut g) = frame_geometry.lock() {
                        g.rotation_deg = 0;
                    }
                    input_router.update_config(|c| c.rotation_deg = 0);
                    iphone_link_apple::hid::set_active_rotation_deg(0);
                    suppress_landscape_signal.set(true);
                    landscape_btn.set_active(false);
                    suppress_landscape_signal.set(false);
                    mirror_active_flag.set(false);
                    mirror_active_shared.store(false, Ordering::Release);
                    first_frame_for_pump.set(false);
                    let _ = scan_commands.send(ScanCommand::Refresh);
                    preserve_error_message = false;
                    stop_button.set_sensitive(false);
                    stop_button.set_visible(false);
                    more_controls_section.set_visible(false);
                    restart_button.set_sensitive(false);
                    let idle_aspect = gnome51_ui::resolve_profile_aspect_ratio(
                        &app_settings.borrow().device_profile,
                        gnome51_ui::DEFAULT_IPHONE_ASPECT_RATIO,
                    );
                    stage_aspect.set_visible(false);
                    stage_aspect.set_ratio(idle_aspect as f32);
                    sync_window_to_stage(
                        &window,
                        &stage_aspect,
                        idle_aspect,
                        false,
                        &mut last_applied_win_size,
                    );
                    connecting_card.set_visible(false);
                    anti_blank_banner.set_visible(false);
                    discovery_box.set_visible(true);
                    quick_nav_box.set_visible(false);
                    for btn in &hardware_buttons {
                        btn.set_sensitive(false);
                    }
                    wake_lock_switch.set_sensitive(false);
                    suppress_wake_lock_signal.set(true);
                    wake_lock_switch.set_active(false);
                    suppress_wake_lock_signal.set(false);
                    mute_switch.set_sensitive(false);
                    suppress_mute_signal.set(true);
                    mute_switch.set_active(false);
                    suppress_mute_signal.set(false);
                    stealth_quick_switch.set_sensitive(false);
                    suppress_stealth_signal.set(true);
                    stealth_quick_switch.set_active(false);
                    suppress_stealth_signal.set(false);
                    picture.set_paintable(gtk::gdk::Paintable::NONE);
                    if let Ok(mut f) = latest_frame.lock() {
                        *f = None;
                    }
                    if let Some(ref sync) = *sync_tray_hook.borrow() {
                        sync();
                    }
                    mirror_status.set_label("Mirroring stopped.");
                    message.set_label("Mirroring stopped.");
                }
                MirrorUpdate::Status(status) => {
                    preserve_error_message = false;
                    mirror_status.set_label(&status);
                    message.set_label(&status);
                }
                MirrorUpdate::WifiConfigured(status) => {
                    preserve_error_message = false;
                    mirror_status.set_label(&status);
                    message.set_label(&status);
                    wizard_hub.notify_wifi_setup_result(true, status);
                    let _ = scan_commands.send(ScanCommand::ScanWifi);
                }
                MirrorUpdate::Error(error) => {
                    preserve_error_message = true;
                    mirror_status.set_label(&error);
                    message.set_label(&error);
                    wizard_hub.notify_wifi_setup_result(false, error);
                }
                MirrorUpdate::Failed(error) => {
                    if let Some(prev) = auto_connect_cancel.take() {
                        prev.store(true, Ordering::SeqCst);
                    }
                    auto_connect_started = false;
                    auto_bt_attempts = 0;
                    auto_bt_last_attempt = None;
                    if iphone_link_audio::is_global_pc_audio_bridge_active()
                        || iphone_link_audio::is_global_pc_audio_bridge_connecting()
                    {
                        let _ = thread::Builder::new()
                            .name("iphone-bt-disconnect".to_string())
                            .spawn(|| iphone_link_audio::stop_global_pc_audio_bridge());
                    }
                    pending_auto_stealth_sync.store(-1, Ordering::SeqCst);
                    mirror_active = false;
                    first_frame_seen = false;
                    airplay_native_landscape.store(false, Ordering::SeqCst);
                    if let Some(cookie) = inhibit_cookie.take() {
                        app.uninhibit(cookie);
                    }
                    session_started_at = None;
                    running_since_without_frame = None;
                    last_synced_stage_aspect = None;
                    mirror_active_flag.set(false);
                    mirror_active_shared.store(false, Ordering::Release);
                    first_frame_for_pump.set(false);
                    preserve_error_message = false;
                    stop_button.set_sensitive(false);
                    stop_button.set_visible(false);
                    more_controls_section.set_visible(false);
                    let idle_aspect = gnome51_ui::resolve_profile_aspect_ratio(
                        &app_settings.borrow().device_profile,
                        gnome51_ui::DEFAULT_IPHONE_ASPECT_RATIO,
                    );
                    stage_aspect.set_visible(false);
                    stage_aspect.set_ratio(idle_aspect as f32);
                    sync_window_to_stage(
                        &window,
                        &stage_aspect,
                        idle_aspect,
                        false,
                        &mut last_applied_win_size,
                    );
                    connecting_card.set_visible(false);
                    discovery_box.set_visible(true);
                    quick_nav_box.set_visible(false);
                    for btn in &hardware_buttons {
                        btn.set_sensitive(false);
                    }
                    wake_lock_switch.set_sensitive(false);
                    suppress_wake_lock_signal.set(true);
                    wake_lock_switch.set_active(false);
                    suppress_wake_lock_signal.set(false);
                    mute_switch.set_sensitive(false);
                    suppress_mute_signal.set(true);
                    mute_switch.set_active(false);
                    suppress_mute_signal.set(false);
                    stealth_quick_switch.set_sensitive(false);
                    suppress_stealth_signal.set(true);
                    stealth_quick_switch.set_active(false);
                    suppress_stealth_signal.set(false);
                    picture.set_paintable(gtk::gdk::Paintable::NONE);
                    if let Ok(mut f) = latest_frame.lock() {
                        *f = None;
                    }
                    if let Some(ref sync) = *sync_tray_hook.borrow() {
                        sync();
                    }
                    mirror_status.set_label(&error);
                    message.set_label(&error);
                    wizard_hub.notify_wifi_setup_result(false, error);
                }
            }
        }

        if mirror_active
            && !preserve_error_message
            && last_backend_status_refresh.elapsed() >= Duration::from_millis(250)
        {
            last_backend_status_refresh = Instant::now();
            let raw_json = mirror::global_screen_status_json();
            if let Ok(sv) = serde_json::from_str::<serde_json::Value>(&raw_json) {
                let phase = sv.get("phase").and_then(|v| v.as_str()).unwrap_or("");
                let stage = sv.get("stage").and_then(|v| v.as_str()).unwrap_or("");
                let prog = sv.get("stageProgress").and_then(|v| v.as_u64()).unwrap_or(15);
                let title = sv.get("stage_title").and_then(|v| v.as_str()).unwrap_or("");
                let detail = sv.get("stage_detail").and_then(|v| v.as_str()).unwrap_or("");

                if !first_frame_seen {
                    if !title.is_empty() {
                        conn_title.set_label(title);
                    }
                    if !detail.is_empty() {
                        conn_detail.set_label(detail);
                    }
                    conn_progress.set_fraction((prog as f64 / 100.0).clamp(0.05, 0.98));
                }

                // Connecting watchdog (90s normal, 120s DDI download/mount)
                let max_wait = if matches!(stage, "downloading_ddi" | "mounting_ddi") {
                    Duration::from_secs(120)
                } else {
                    Duration::from_secs(90)
                };
                if !first_frame_seen
                    && phase == "starting"
                    && stage != "waiting_airplay"
                    && session_started_at.is_some_and(|t| t.elapsed() > max_wait)
                {
                    let _ = mirror_commands.send(MirrorCommand::Stop);
                    mirror_status.set_label(
                        "Connection timed out waiting for iPhone handshake. Check USB/Trust/Developer Mode and retry.",
                    );
                }

                // Zero-frame anti-blank check
                if phase == "running" && !first_frame_seen {
                    let started_wait = running_since_without_frame.get_or_insert_with(Instant::now);
                    if started_wait.elapsed() >= Duration::from_secs(8) {
                        anti_blank_label.set_label(
                            "Stream connected, but no video frames decoded yet. Check USB/Developer Mode or restart the session.",
                        );
                        anti_blank_banner.set_visible(true);
                    }
                }

                // Auto-connect Bluetooth A2DP audio forwarding during CoreDevice HEVC mirroring
                let (audio_muted, audio_off) = {
                    let s = app_settings.borrow();
                    (s.audio_muted, s.audio_routing == "off")
                };
                if was_pc_audio_muted && !audio_muted {
                    auto_bt_attempts = 0;
                    auto_bt_last_attempt = None;
                }
                was_pc_audio_muted = audio_muted;

                let bridge_busy = iphone_link_audio::is_global_pc_audio_bridge_active()
                    || iphone_link_audio::is_global_pc_audio_bridge_connecting();
                if resolve_should_attempt_auto_bt(
                    mirror_active,
                    phase == "running"
                        || iphone_link_apple::physical_stream::is_physical_hid_active(),
                    mirror::is_airplay_active(),
                    audio_muted,
                    audio_off,
                    bridge_busy,
                    auto_bt_attempts,
                    auto_bt_last_attempt.map(|t| t.elapsed()),
                ) {
                    let (udid, name, model, bt_mac) =
                        iphone_link_apple::physical_stream::active_session_device_identity();
                    if !udid.is_empty() && (!bt_mac.is_empty() || !name.is_empty()) {
                        auto_bt_attempts = auto_bt_attempts.saturating_add(1);
                        auto_bt_last_attempt = Some(Instant::now());
                        iphone_link_audio::start_global_pc_audio_bridge_nonblocking_for_device(
                            (!name.is_empty()).then_some(name.as_str()),
                            (!model.is_empty()).then_some(model.as_str()),
                            (!bt_mac.is_empty()).then_some(bt_mac.as_str()),
                        );
                    }
                }
            }
            if let Some(progress) = mirror_backend_progress_message(&raw_json) {
                mirror_status.set_label(&progress);
            }
        }

        let stealth_sync = pending_auto_stealth_sync.swap(-1, Ordering::SeqCst);
        if stealth_sync >= 0 {
            suppress_stealth_signal.set(true);
            stealth_quick_switch.set_active(stealth_sync == 1);
            suppress_stealth_signal.set(false);
        }
        if let Some(auto_msg) = pending_auto_status.lock().ok().and_then(|mut slot| slot.take()) {
            mirror_status.set_label(&auto_msg);
            message.set_label(&auto_msg);
        }

        if mirror_active
            && !auto_connect_started
            && (first_frame_seen || iphone_link_apple::physical_stream::is_physical_hid_active())
        {
            auto_connect_started = true;
            let (do_unlock, do_stealth, restore_steps) = {
                let s = app_settings.borrow();
                (
                    s.auto_unlock_on_connect,
                    s.auto_stealth_on_connect,
                    s.restore_steps,
                )
            };
            if do_unlock || do_stealth {
                let cancel = Arc::new(AtomicBool::new(false));
                auto_connect_cancel = Some(cancel.clone());
                let stealth_sync_slot = pending_auto_stealth_sync.clone();
                let status_slot = pending_auto_status.clone();
                let ui_wake_clone = wake_for_pump.clone();
                let _ = thread::Builder::new()
                    .name("iphone-auto-connect".to_string())
                    .spawn(move || {
                        for _ in 0..75u32 {
                            if cancel.load(Ordering::SeqCst)
                                || iphone_link_apple::physical_stream::is_physical_hid_active()
                            {
                                break;
                            }
                            thread::sleep(Duration::from_millis(200));
                        }
                        if cancel.load(Ordering::SeqCst)
                            || !iphone_link_apple::physical_stream::is_physical_hid_active()
                        {
                            return;
                        }
                        for _ in 0..6u8 {
                            if cancel.load(Ordering::SeqCst) {
                                return;
                            }
                            thread::sleep(Duration::from_millis(50));
                        }
                        let outcome = execute_auto_connect_plan(
                            do_unlock,
                            do_stealth,
                            restore_steps,
                            &cancel,
                            || iphone_link_apple::hid::load_decrypted_pin().ok().flatten(),
                            |pin| Ok(iphone_link_apple::hid::wake_and_unlock_iphone(pin).dispatched),
                            |rs| set_iphone_stealth_dim(true, rs),
                        );
                        if cancel.load(Ordering::SeqCst) {
                            return;
                        }
                        match outcome {
                            Ok(done) => {
                                if done.stealthed {
                                    stealth_sync_slot.store(1, Ordering::SeqCst);
                                }
                                let note = match (done.unlocked, done.stealthed) {
                                    (true, true) => {
                                        Some("Auto-unlocked iPhone and enabled Stealth Dim.".to_string())
                                    }
                                    (true, false) => {
                                        Some("Auto-unlocked iPhone using saved PIN.".to_string())
                                    }
                                    (false, true) => {
                                        Some("Auto Stealth Dim enabled on connect.".to_string())
                                    }
                                    (false, false) => None,
                                };
                                if let Some(text) = note {
                                    if let Ok(mut slot) = status_slot.lock() {
                                        *slot = Some(text);
                                    }
                                    request_mirror_ui_pump(&ui_wake_clone);
                                }
                            }
                            Err(err) => {
                                if let Ok(mut slot) = status_slot.lock() {
                                    *slot = Some(err);
                                }
                                request_mirror_ui_pump(&ui_wake_clone);
                            }
                        }
                    });
            }
        }

        let frame = latest_frame.lock().ok().and_then(|mut slot| slot.take());
        if let Some(frame) = frame {
            preserve_error_message = false;
            if !first_frame_seen {
                first_frame_seen = true;
                first_frame_for_pump.set(true);
                connecting_card.set_visible(false);
                anti_blank_banner.set_visible(false);
            }

            let native_land = mirror::is_airplay_active() && frame.width > frame.height;
            let prev_native_land = airplay_native_landscape.swap(native_land, Ordering::SeqCst);
            if prev_native_land != native_land {
                if native_land {
                    display_rotation_deg.set(0);
                    suppress_landscape_signal.set(true);
                    landscape_btn.set_active(true);
                    suppress_landscape_signal.set(false);
                } else {
                    suppress_landscape_signal.set(true);
                    let r = display_rotation_deg.get();
                    landscape_btn.set_active(r == 90 || r == 270);
                    suppress_landscape_signal.set(false);
                }
            }

            let rot_deg = display_rotation_deg.get();
            let hid_rot = resolve_airplay_hid_rotation_deg(native_land, rot_deg);
            if prev_native_land != native_land {
                input_router.update_config(|c| c.rotation_deg = hid_rot);
                iphone_link_apple::hid::set_active_rotation_deg(hid_rot);
            }
            let (ct, cb, cl, cr) = {
                let s = app_settings.borrow();
                (s.crop_top, s.crop_bottom, s.crop_left, s.crop_right)
            };
            let rendered =
                if let Some(transformed) = video_stage::transform_bgra_frame_with_pool(
                    &frame,
                    ct,
                    cb,
                    cl,
                    cr,
                    rot_deg,
                    Some(&frame_pool),
                ) {
                    recycle_pooled_buffer(&frame_pool, frame.bgra);
                    transformed
                } else {
                    frame
                };

            if let Ok(mut g) = frame_geometry.lock() {
                g.width = rendered.width;
                g.height = rendered.height;
                g.rotation_deg = hid_rot;
                g.crop_top = ct;
                g.crop_bottom = cb;
                g.crop_left = cl;
                g.crop_right = cr;
            }
            if rendered.width > 0 && rendered.height > 0 {
                let ratio_f64 = gnome51_ui::resolve_profile_aspect_ratio(
                    &app_settings.borrow().device_profile,
                    (f64::from(rendered.width) / f64::from(rendered.height)).clamp(0.35, 2.5),
                );
                if last_synced_stage_aspect.is_none_or(|prev| (prev - ratio_f64).abs() > 0.002) {
                    last_synced_stage_aspect = Some(ratio_f64);
                    stage_aspect.set_ratio(ratio_f64 as f32);
                    sync_window_to_stage(
                        &window,
                        &stage_aspect,
                        ratio_f64,
                        true,
                        &mut last_applied_win_size,
                    );
                }
            }
            if let (Ok(width), Ok(height)) =
                (i32::try_from(rendered.width), i32::try_from(rendered.height))
            {
                let bytes = gtk::glib::Bytes::from_owned(PooledFrameBytes {
                    buf: rendered.bgra,
                    pool: frame_pool.clone(),
                });
                let texture = gtk::gdk::MemoryTexture::new(
                    width,
                    height,
                    gtk::gdk::MemoryFormat::B8g8r8a8Premultiplied,
                    &bytes,
                    rendered.stride,
                );
                picture.set_paintable(Some(&texture));
            }
        }
    }));

    set_mirror_ui_pump(Some(pump_cb.clone()));
    if let Ok(mut pump) = pump_cb.try_borrow_mut() {
        (pump)();
    }
    let _ = first_frame_for_timer;
    let _ = mirror_active_watch;
}

struct MirrorSession {
    queue: Arc<BoundedNativeVideoQueue>,
    decoder_stop: Arc<AtomicBool>,
    decoder_thread: thread::JoinHandle<()>,
}

enum MirrorTransport {
    Usb,
    Wifi(String),
}

fn start_mirror_session(
    udid: &str,
    transport: MirrorTransport,
    updates: Sender<MirrorUpdate>,
    latest_frame: Arc<Mutex<Option<DecodedVideoFrame>>>,
    frame_pool: FrameBufferPool,
    ui_wake: Arc<AtomicBool>,
) -> Result<MirrorSession, String> {
    let queue = Arc::new(BoundedNativeVideoQueue::new_with_h264_capacity(6, 240));
    let sink: Arc<dyn NativeVideoSink> = queue.clone();
    mirror::register_native_video_sink(Some(sink));
    let decoder_stop = Arc::new(AtomicBool::new(false));
    let decoder_queue = queue.clone();
    let decoder_stop_flag = decoder_stop.clone();
    let decoder_thread = match thread::Builder::new()
        .name("iphone-gstreamer-video".to_string())
        .spawn(move || {
            decode_video_events(
                decoder_queue,
                latest_frame,
                frame_pool,
                updates,
                ui_wake,
                decoder_stop_flag,
            )
        })
    {
        Ok(thread) => thread,
        Err(error) => {
            mirror::register_native_video_sink(None);
            return Err(format!("Could not start Linux video decoder: {error}"));
        }
    };

    let start_status = match transport {
        MirrorTransport::Usb => mirror::start_real_physical_usb_screen(udid),
        MirrorTransport::Wifi(ip) => mirror::start_real_physical_wifi_lockdown_screen(udid, &ip),
    };
    if let Err(error) = validate_mirror_start_status(&start_status) {
        mirror::global_stop_screen();
        mirror::register_native_video_sink(None);
        decoder_stop.store(true, Ordering::SeqCst);
        queue.close();
        let _ = decoder_thread.join();
        return Err(error);
    }

    Ok(MirrorSession {
        queue,
        decoder_stop,
        decoder_thread,
    })
}

fn validate_mirror_start_status(status_json: &str) -> Result<(), String> {
    let status: serde_json::Value = serde_json::from_str(status_json)
        .map_err(|error| format!("Mirror backend returned invalid startup status: {error}"))?;
    let phase = status
        .get("phase")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if status.get("ok").and_then(serde_json::Value::as_bool) == Some(false) || phase == "error" {
        return Err(status
            .get("error")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("Mirror backend rejected the start request.")
            .to_string());
    }
    if !matches!(phase, "starting" | "waiting_airplay" | "running") {
        return Err(format!(
            "Mirror backend did not enter a startup phase (reported '{phase}')."
        ));
    }
    Ok(())
}

fn mirror_backend_progress_message(status_json: &str) -> Option<String> {
    let status: serde_json::Value = serde_json::from_str(status_json).ok()?;
    let phase = status.get("phase").and_then(serde_json::Value::as_str)?;
    match phase {
        "running" => Some("Mirroring connected.".to_string()),
        "starting" | "waiting_airplay" => {
            let title = status
                .get("stage_title")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.trim().is_empty());
            let detail = status
                .get("stage_detail")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.trim().is_empty());
            match (title, detail) {
                (Some(title), Some(detail)) => Some(format!("{title}: {detail}")),
                (Some(title), None) => Some(title.to_string()),
                (None, Some(detail)) => Some(detail.to_string()),
                (None, None) => {
                    Some("Connecting to iPhone services. Keep iPhone unlocked.".to_string())
                }
            }
        }
        _ => None,
    }
}

#[derive(Clone)]
enum LastMirrorTarget {
    Usb(String),
    Wifi(String, Option<String>),
}

fn mirror_loop(
    commands: Receiver<MirrorCommand>,
    updates: Sender<MirrorUpdate>,
    latest_frame: Arc<Mutex<Option<DecodedVideoFrame>>>,
    frame_pool: FrameBufferPool,
    ui_wake: Arc<AtomicBool>,
) {
    let mut session: Option<MirrorSession> = None;
    let mut last_target: Option<LastMirrorTarget> = None;
    loop {
        let command = if session.is_some() {
            match commands.recv_timeout(Duration::from_millis(250)) {
                Ok(command) => command,
                Err(RecvTimeoutError::Timeout) => {
                    if mirror::current_screen_phase() == "error" {
                        let status = mirror::global_screen_status_json();
                        let detail = serde_json::from_str::<serde_json::Value>(&status)
                            .ok()
                            .and_then(|value| {
                                value
                                    .get("error")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_string)
                            })
                            .filter(|value| !value.is_empty())
                            .unwrap_or_else(|| "The iPhone mirror session failed.".to_string());
                        if let Some(active) = session.take() {
                            stop_mirror_session(active);
                        }
                        send_mirror_update(
                            &updates,
                            &ui_wake,
                            MirrorUpdate::Failed(format!("Mirroring failed: {detail}")),
                        );
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match commands.recv() {
                Ok(command) => command,
                Err(_) => break,
            }
        };
        let mut pending = Some(command);
        while let Some(cmd) = pending.take() {
            match cmd {
                MirrorCommand::StartUsb(udid) => {
                    if session.is_some() {
                        send_mirror_update(
                            &updates,
                            &ui_wake,
                            MirrorUpdate::Error(
                                "Stop the current mirroring session before starting another."
                                    .to_string(),
                            ),
                        );
                        continue;
                    }
                    last_target = Some(LastMirrorTarget::Usb(udid.clone()));
                    send_mirror_update(
                        &updates,
                        &ui_wake,
                        MirrorUpdate::Status(
                            "Starting USB mirroring. Waiting for iPhone response...".to_string(),
                        ),
                    );
                    match start_mirror_session(
                        &udid,
                        MirrorTransport::Usb,
                        updates.clone(),
                        latest_frame.clone(),
                        frame_pool.clone(),
                        ui_wake.clone(),
                    ) {
                        Ok(active) => {
                            session = Some(active);
                            send_mirror_update(&updates, &ui_wake, MirrorUpdate::Started(udid));
                        }
                        Err(error) => {
                            send_mirror_update(&updates, &ui_wake, MirrorUpdate::Failed(error));
                        }
                    }
                }
                MirrorCommand::StartWifi(udid, ip_hint) => {
                    if session.is_some() {
                        send_mirror_update(
                            &updates,
                            &ui_wake,
                            MirrorUpdate::Error(
                                "Stop the current mirroring session before starting another."
                                    .to_string(),
                            ),
                        );
                        continue;
                    }
                    last_target = Some(LastMirrorTarget::Wifi(udid.clone(), ip_hint.clone()));
                    send_mirror_update(
                        &updates,
                        &ui_wake,
                        MirrorUpdate::Status(
                            "Connecting over Wi-Fi. Searching for iPhone...".to_string(),
                        ),
                    );
                    let ip = ip_hint.or_else(|| {
                        iphone_link_apple::wifi::discover_iphone_ip_on_lan(Some(&udid), 800)
                    });
                    let Some(ip) = ip else {
                        send_mirror_update(
                            &updates,
                            &ui_wake,
                            MirrorUpdate::Failed(
                                "Could not find iPhone on Wi-Fi. Connect by USB and set up Wi-Fi first."
                                    .to_string(),
                            ),
                        );
                        continue;
                    };
                    match start_mirror_session(
                        &udid,
                        MirrorTransport::Wifi(ip),
                        updates.clone(),
                        latest_frame.clone(),
                        frame_pool.clone(),
                        ui_wake.clone(),
                    ) {
                        Ok(active) => {
                            session = Some(active);
                            send_mirror_update(&updates, &ui_wake, MirrorUpdate::Started(udid));
                        }
                        Err(error) => {
                            send_mirror_update(&updates, &ui_wake, MirrorUpdate::Failed(error));
                        }
                    }
                }
                MirrorCommand::Restart => {
                    if let Some(active) = session.take() {
                        stop_mirror_session(active);
                    }
                    thread::sleep(Duration::from_millis(120));
                    match last_target.clone() {
                        Some(LastMirrorTarget::Usb(u)) => pending = Some(MirrorCommand::StartUsb(u)),
                        Some(LastMirrorTarget::Wifi(u, ip)) => {
                            pending = Some(MirrorCommand::StartWifi(u, ip))
                        }
                        None => {
                            send_mirror_update(
                                &updates,
                                &ui_wake,
                                MirrorUpdate::Error(
                                    "Start a mirroring session before restarting.".to_string(),
                                ),
                            );
                        }
                    }
                }
                MirrorCommand::SetUpWifi(udid) => {
                    if session.is_some() {
                        send_mirror_update(
                            &updates,
                            &ui_wake,
                            MirrorUpdate::Error(
                                "Stop mirroring before setting up Wi-Fi.".to_string(),
                            ),
                        );
                        continue;
                    }
                    send_mirror_update(
                        &updates,
                        &ui_wake,
                        MirrorUpdate::Status(
                            "Configuring Wi-Fi pairing over USB...".to_string(),
                        ),
                    );
                    let udid_opt = (!udid.trim().is_empty()).then_some(udid.as_str());
                    match iphone_link_apple::wifi::prepare_wifi_over_usb(udid_opt) {
                        Ok(res) => {
                            send_mirror_update(
                                &updates,
                                &ui_wake,
                                MirrorUpdate::WifiConfigured(res.message),
                            );
                        }
                        Err(error) => {
                            send_mirror_update(&updates, &ui_wake, MirrorUpdate::Failed(error));
                        }
                    }
                }
                MirrorCommand::Stop => {
                    if let Some(active) = session.take() {
                        stop_mirror_session(active);
                    }
                    send_mirror_update(&updates, &ui_wake, MirrorUpdate::Stopped);
                }
                MirrorCommand::Shutdown => {
                    if let Some(active) = session.take() {
                        stop_mirror_session(active);
                    }
                    return;
                }
            }
        }
    }
}

fn stop_mirror_session(session: MirrorSession) {
    mirror::global_stop_screen();
    mirror::register_native_video_sink(None);
    session.decoder_stop.store(true, Ordering::SeqCst);
    session.queue.close();
    let _ = session.decoder_thread.join();
}

fn decode_video_events(
    queue: Arc<BoundedNativeVideoQueue>,
    latest_frame: Arc<Mutex<Option<DecodedVideoFrame>>>,
    frame_pool: FrameBufferPool,
    updates: Sender<MirrorUpdate>,
    ui_wake: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    let mut decoder: Option<GStreamerVideoDecoder> = None;
    let mut decoder_codec = None;
    let mut hevc_coded_dims: Option<(u32, u32)> = None;
    let mut hevc_sps_trim: [u32; 4] = [0; 4];
    let mut model_native_dims: Option<(u32, u32)> = None;

    while !stop.load(Ordering::SeqCst) {
        let Some(event) = queue.recv_timeout(Duration::from_millis(250)) else {
            continue;
        };
        match event {
            NativeVideoEvent::HevcConfig {
                width,
                height,
                trim,
                ..
            } => {
                hevc_coded_dims = (width > 0 && height > 0).then_some((width, height));
                hevc_sps_trim = trim;
                model_native_dims = None;
                reset_video_decoder(
                    VideoCodec::Hevc,
                    &mut decoder,
                    &mut decoder_codec,
                    &updates,
                    &ui_wake,
                );
            }
            NativeVideoEvent::H264Avcc {
                avcc,
                width,
                height,
            } => {
                hevc_coded_dims = None;
                hevc_sps_trim = [0; 4];
                model_native_dims = None;
                if reset_video_decoder(
                    VideoCodec::H264,
                    &mut decoder,
                    &mut decoder_codec,
                    &updates,
                    &ui_wake,
                ) {
                    if let Some(decoder) = decoder.as_ref() {
                        if let Err(error) =
                            decoder.set_h264_decoder_configuration(&avcc, width, height)
                        {
                            send_mirror_update(&updates, &ui_wake, MirrorUpdate::Error(error));
                        }
                    }
                }
            }
            NativeVideoEvent::HevcFrame {
                annex_b,
                is_keyframe,
                pts_us,
                trim,
            } => {
                if trim != [0; 4] {
                    hevc_sps_trim = trim;
                }
                if decoder_codec != Some(VideoCodec::Hevc) {
                    reset_video_decoder(
                        VideoCodec::Hevc,
                        &mut decoder,
                        &mut decoder_codec,
                        &updates,
                        &ui_wake,
                    );
                }
                if model_native_dims.is_none() {
                    let (_, _, model, _) =
                        iphone_link_apple::physical_stream::active_session_device_identity();
                    model_native_dims =
                        iphone_link_apple::models::native_screen_dimensions_for_model(&model);
                }
                push_and_drain_frames(
                    decoder.as_mut(),
                    &annex_b,
                    pts_us,
                    is_keyframe,
                    &latest_frame,
                    &frame_pool,
                    model_native_dims,
                    hevc_coded_dims,
                    hevc_sps_trim,
                    &updates,
                    &ui_wake,
                );
            }
            NativeVideoEvent::H264Frame {
                avcc_payload,
                is_keyframe,
                pts_us,
            } => {
                if decoder_codec != Some(VideoCodec::H264) {
                    reset_video_decoder(
                        VideoCodec::H264,
                        &mut decoder,
                        &mut decoder_codec,
                        &updates,
                        &ui_wake,
                    );
                }
                push_and_drain_frames(
                    decoder.as_mut(),
                    &avcc_payload,
                    pts_us,
                    is_keyframe,
                    &latest_frame,
                    &frame_pool,
                    None,
                    None,
                    [0; 4],
                    &updates,
                    &ui_wake,
                );
            }
            NativeVideoEvent::Stopped => {
                decoder = None;
                decoder_codec = None;
                hevc_coded_dims = None;
                hevc_sps_trim = [0; 4];
                model_native_dims = None;
                if let Ok(mut slot) = latest_frame.lock() {
                    if let Some(old) = slot.take() {
                        recycle_pooled_buffer(&frame_pool, old.bgra);
                    }
                }
                send_mirror_update(
                    &updates,
                    &ui_wake,
                    MirrorUpdate::Status(
                        "Stream paused; waiting for iPhone to resume...".to_string(),
                    ),
                );
            }
        }
    }
}

fn reset_video_decoder(
    codec: VideoCodec,
    decoder: &mut Option<GStreamerVideoDecoder>,
    current_codec: &mut Option<VideoCodec>,
    updates: &Sender<MirrorUpdate>,
    ui_wake: &AtomicBool,
) -> bool {
    if *current_codec == Some(codec) {
        return decoder.is_some();
    }
    *current_codec = Some(codec);
    match GStreamerVideoDecoder::new(codec) {
        Ok(instance) => {
            *decoder = Some(instance);
            send_mirror_update(
                updates,
                ui_wake,
                MirrorUpdate::Status(match codec {
                    VideoCodec::H264 => "AirPlay H.264 decoder ready.".to_string(),
                    VideoCodec::Hevc => "CoreDevice HEVC decoder ready.".to_string(),
                }),
            );
            true
        }
        Err(error) => {
            *decoder = None;
            send_mirror_update(updates, ui_wake, MirrorUpdate::Error(error));
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_and_drain_frames(
    decoder: Option<&mut GStreamerVideoDecoder>,
    access_unit: &[u8],
    pts_us: u64,
    is_keyframe: bool,
    latest_frame: &Arc<Mutex<Option<DecodedVideoFrame>>>,
    frame_pool: &FrameBufferPool,
    model_native_dims: Option<(u32, u32)>,
    coded_dims: Option<(u32, u32)>,
    sps_trim: [u32; 4],
    updates: &Sender<MirrorUpdate>,
    ui_wake: &AtomicBool,
) {
    let Some(decoder) = decoder else {
        return;
    };
    if let Err(error) = decoder.push_access_unit(access_unit, pts_us, is_keyframe) {
        send_mirror_update(updates, ui_wake, MirrorUpdate::Error(error));
        return;
    }
    let mut pushed_any = false;
    loop {
        match decoder.pull_frame_with_pool_resolved(Duration::ZERO, Some(frame_pool), |fw, fh| {
            video_stage::resolve_hevc_trim_from_metadata(
                fw,
                fh,
                coded_dims,
                sps_trim,
                model_native_dims,
            )
        }) {
            Ok(Some(frame)) => {
                if let Ok(mut slot) = latest_frame.lock() {
                    if let Some(prev) = slot.replace(frame) {
                        recycle_pooled_buffer(frame_pool, prev.bgra);
                    }
                    pushed_any = true;
                }
            }
            Ok(None) => break,
            Err(error) => {
                send_mirror_update(updates, ui_wake, MirrorUpdate::Error(error));
                break;
            }
        }
    }
    if pushed_any {
        request_mirror_ui_pump(ui_wake);
    }
}

fn perform_device_action(action: &str) -> Result<bool, String> {
    match action {
        "back" | "recent" | "notifications" => {
            iphone_link_apple::hid::dispatch_physical_swipe_direction(action)
        }
        "control-center" => {
            let rot = iphone_link_apple::hid::get_active_rotation_deg();
            if let Some(steps) =
                iphone_link_apple::hid::build_system_top_edge_swipe_steps("control_center", rot)
            {
                Ok(iphone_link_apple::hid::dispatch_physical_touch_steps(&steps))
            } else {
                Ok(false)
            }
        }
        "lock" => {
            let result = iphone_link_apple::hid::lock_iphone_screen_with_hold(true);
            if result.ok {
                Ok(result.dispatched)
            } else {
                Err("Could not lock iPhone through active HID session.".to_string())
            }
        }
        "wake" => iphone_link_apple::hid::wake_iphone_screen(),
        "home" | "volume-down" | "volume-up" | "mute" | "brightness-down"
        | "brightness-up" | "keyboard-toggle" => {
            iphone_link_apple::hid::dispatch_physical_button_name(action, "press")
        }
        _ => Err(format!("Unsupported iPhone action: {action}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_starting_mirror_status() {
        assert!(validate_mirror_start_status(r#"{"ok":true,"phase":"starting"}"#).is_ok());
    }

    #[test]
    fn reports_backend_mirror_stage_instead_of_generic_connecting() {
        let progress = mirror_backend_progress_message(
            r#"{"phase":"starting","stage_title":"Secure connection","stage_detail":"Opening CoreDeviceProxy"}"#,
        );
        assert_eq!(
            progress.as_deref(),
            Some("Secure connection: Opening CoreDeviceProxy")
        );
    }

    #[test]
    fn does_not_report_progress_for_idle_or_error_mirror_sessions() {
        assert_eq!(mirror_backend_progress_message(r#"{"phase":"idle"}"#), None);
        assert_eq!(
            mirror_backend_progress_message(r#"{"phase":"error"}"#),
            None
        );
    }

    #[test]
    fn surfaces_backend_startup_error() {
        let error =
            validate_mirror_start_status(r#"{"ok":false,"phase":"error","error":"device busy"}"#)
                .unwrap_err();
        assert_eq!(error, "device busy");
    }

    #[test]
    fn rejects_status_without_a_mirror_phase() {
        assert!(
            validate_mirror_start_status(r#"{"ok":true}"#)
                .unwrap_err()
                .contains("did not enter a startup phase")
        );
    }

    #[test]
    fn validates_ascii_passcodes_with_supported_length() {
        assert_eq!(validate_passcode("1234").unwrap(), "1234");
        assert_eq!(validate_passcode("12345678").unwrap(), "12345678");
        assert!(validate_passcode("123").is_err());
        assert!(validate_passcode("123456789").is_err());
        assert!(validate_passcode("12a4").is_err());
        assert!(validate_passcode("１２３４").is_err());
    }

    #[test]
    fn linux_fairplay_decrypts_deterministic_vector_matching_windows_dll() {
        let mut fp = iphone_link_apple::airplay::fairplay::FairPlay::default();
        let stage1_req = [
            0x46, 0x50, 0x4C, 0x59, 0x03, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x04, 0x02, 0x00,
            0x02, 0xBB,
        ];
        let stage1_resp = fp.handle(&stage1_req).expect("stage 1 response");
        assert_eq!(stage1_resp.len(), 142);

        let mut stage2_req = vec![0x46, 0x50, 0x4C, 0x59, 0x03];
        stage2_req.resize(164, 0);
        let stage2_resp = fp.handle(&stage2_req).expect("stage 2 response");
        assert_eq!(stage2_resp.len(), 32);

        let ekey: Vec<u8> = (0u8..72u8).collect();
        let decrypted = fp.decrypt(&ekey).expect("static libplayfair decrypt");
        let hex: String = decrypted.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "299464065e68f7ed2125fcdd9a06f983");
    }

    #[test]
    fn linux_diagnostics_never_leaks_pii() {
        let snap = diagnostics::collect_diagnostics(true, Some("00008130-SECRETUDID"), Some("http://192.168.1.42:8765/c?u="));
        assert_eq!(snap.rows.len(), 5);
        assert!(!snap.zero_pii_log.contains("SECRETUDID"));
        assert!(!snap.zero_pii_log.contains("192.168.1.42"));
    }

    #[test]
    fn linux_updater_prefers_appimage_asset_from_loopback_github_json() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = format!(
            r#"[{{"tag_name":"v5.9.0","draft":false,"prerelease":false,"html_url":"{repo}/releases/tag/v5.9.0","body":"Linux release","assets":[{{"name":"iPhone-Link-Setup.exe","browser_download_url":"{repo}/releases/download/v5.9.0/iPhone-Link-Setup.exe"}},{{"name":"iPhone_Link-x86_64.AppImage","browser_download_url":"{repo}/releases/download/v5.9.0/iPhone_Link-x86_64.AppImage"}}]}}]"#,
            repo = updater::PUBLIC_GITHUB_REPO_URL
        );
        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes());
        });

        let url = format!("http://127.0.0.1:{port}/repos/releases");
        let res = updater::check_github_updates_native("stable", Some(&url));
        let _ = srv.join();
        assert!(res.update_available);
        assert_eq!(res.latest_version, "5.9.0");
        assert!(res.download_url.ends_with(".AppImage"));
    }

    #[test]
    fn auto_mirror_prereq_flags_ios_below_27_and_missing_hevc() {
        let ready = iphone_link_video::linux_decoder::LinuxCodecSupport {
            gst_initialized: true,
            h264_ready: true,
            hevc_ready: true,
            h264_decoder: Some("avdec_h264".to_string()),
            hevc_decoder: Some("avdec_h265".to_string()),
        };
        assert!(evaluate_auto_mirror_prereq("18.3.1", &ready, true)
            .unwrap()
            .contains("iOS 18.3.1"));
        assert!(evaluate_auto_mirror_prereq("27.0", &ready, true).is_none());

        let no_hevc = iphone_link_video::linux_decoder::LinuxCodecSupport {
            gst_initialized: true,
            h264_ready: true,
            hevc_ready: false,
            h264_decoder: Some("avdec_h264".to_string()),
            hevc_decoder: None,
        };
        assert!(evaluate_auto_mirror_prereq("27.0", &no_hevc, true)
            .unwrap()
            .contains("HEVC"));
    }

    #[test]
    fn linux_hostname_is_non_empty() {
        let host = iphone_link_apple::wifi::hostname();
        assert!(!host.trim().is_empty());
    }

    #[test]
    fn diagnostics_troubleshoot_advice_contains_actionable_steps() {
        let en = diagnostics::troubleshoot_advice(true);
        let id = diagnostics::troubleshoot_advice(false);
        assert!(en.contains("5353") && en.contains("7000:7150"));
        assert!(id.contains("5353") && id.contains("7000:7150"));
    }

    #[test]
    fn resolves_airplay_native_landscape_hid_rotation() {
        assert_eq!(resolve_airplay_hid_rotation_deg(true, 90), 0);
        assert_eq!(resolve_airplay_hid_rotation_deg(true, 0), 270);
        assert_eq!(resolve_airplay_hid_rotation_deg(true, 180), 90);
        assert_eq!(resolve_airplay_hid_rotation_deg(true, 270), 180);
        assert_eq!(resolve_airplay_hid_rotation_deg(false, 270), 270);
    }

    #[test]
    fn auto_connect_plan_runs_unlock_before_stealth_and_honors_cancel() {
        let cancel = AtomicBool::new(false);
        let trace = RefCell::new(Vec::new());
        let outcome = execute_auto_connect_plan(
            true,
            true,
            4,
            &cancel,
            || Some("123456".to_string()),
            |pin| {
                trace.borrow_mut().push(format!("unlock:{pin}"));
                Ok(true)
            },
            |steps| {
                trace.borrow_mut().push(format!("stealth:{steps}"));
                Ok("dimmed".to_string())
            },
        )
        .unwrap();
        assert_eq!(
            outcome,
            AutoConnectOutcome {
                unlocked: true,
                stealthed: true,
            }
        );
        assert_eq!(*trace.borrow(), vec!["unlock:123456", "stealth:4"]);

        let cancelled = AtomicBool::new(true);
        let called = AtomicBool::new(false);
        let skip = execute_auto_connect_plan(
            true,
            true,
            4,
            &cancelled,
            || {
                called.store(true, Ordering::SeqCst);
                Some("123456".to_string())
            },
            |_| {
                called.store(true, Ordering::SeqCst);
                Ok(true)
            },
            |_| {
                called.store(true, Ordering::SeqCst);
                Ok("dimmed".to_string())
            },
        )
        .unwrap();
        assert_eq!(
            skip,
            AutoConnectOutcome {
                unlocked: false,
                stealthed: false,
            }
        );
        assert!(!called.load(Ordering::SeqCst));
    }

    #[test]
    fn recent_action_records_consumer_pair_and_rotates_cleanly() {
        iphone_link_apple::hid::reset_hid_runtime_state();
        assert_eq!(perform_device_action("recent"), Ok(false));
        let events = iphone_link_apple::hid::recent_button_events_snapshot();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].usage, iphone_link_apple::hid::HID_USAGE_WAKE_BUTTON);
        assert!(events[0].is_down && !events[1].is_down);
        assert_eq!(
            iphone_link_apple::hid::inverse_touch_coords(32768, 65535, 90),
            (65535, 32767)
        );
        iphone_link_apple::hid::reset_hid_runtime_state();
    }

    #[test]
    fn zero_crop_preserves_left_edge_while_crop_left_trims_left_margin() {
        let mut frame = DecodedVideoFrame {
            width: 100,
            height: 2,
            stride: 400,
            bgra: vec![0u8; 800],
        };
        // Mark leftmost column red (B=0,G=0,R=255,A=255).
        frame.bgra[0..4].copy_from_slice(&[0, 0, 255, 255]);
        assert!(video_stage::transform_bgra_frame(&frame, 0, 0, 0, 0, 0).is_none());
        let cropped = video_stage::transform_bgra_frame(&frame, 0, 0, 8, 0, 0).unwrap();
        assert_eq!(cropped.width, 96);
        assert_eq!(&cropped.bgra[0..4], &[0, 0, 0, 0]);
        let dec = GStreamerVideoDecoder::new(VideoCodec::H264);
        assert!(dec.is_ok());
    }

    #[test]
    fn pooled_frame_bytes_recycles_capacity_to_pool() {
        let pool = new_frame_buffer_pool();
        let bytes = gtk::glib::Bytes::from_owned(PooledFrameBytes {
            buf: vec![0xAA; 4096],
            pool: pool.clone(),
        });
        assert_eq!(bytes.len(), 4096);
        drop(bytes);
        let guard = pool.lock().unwrap();
        assert_eq!(guard.len(), 1);
        assert!(guard[0].capacity() >= 4096);
        assert!(guard[0].is_empty());
    }

    #[test]
    fn disconnect_prepare_restores_stealth_before_locking_and_honors_toggle() {
        let trace = RefCell::new(Vec::new());
        let outcome = prepare_hid_before_disconnect(
            true,
            true,
            true,
            6,
            |steps| {
                trace.borrow_mut().push(format!("restore:{steps}"));
                Ok(true)
            },
            || {
                trace.borrow_mut().push("lock".to_string());
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(
            outcome,
            DisconnectHidOutcome {
                restored_stealth: true,
                locked_screen: true,
            }
        );
        assert_eq!(*trace.borrow(), vec!["restore:6", "lock"]);

        // Disabled auto_lock skips lock but still restores stealth.
        let no_lock_trace = RefCell::new(Vec::new());
        let outcome_no_lock = prepare_hid_before_disconnect(
            true,
            true,
            false,
            4,
            |steps| {
                no_lock_trace.borrow_mut().push(format!("restore:{steps}"));
                Ok(true)
            },
            || {
                no_lock_trace.borrow_mut().push("lock".to_string());
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(
            outcome_no_lock,
            DisconnectHidOutcome {
                restored_stealth: true,
                locked_screen: false,
            }
        );
        assert_eq!(*no_lock_trace.borrow(), vec!["restore:4"]);

        // Inactive HID skips both restore and lock cleanly.
        let inactive = prepare_hid_before_disconnect(
            false,
            true,
            true,
            4,
            |_| unreachable!("restore should not run without HID"),
            || unreachable!("lock should not run without HID"),
        )
        .unwrap();
        assert_eq!(
            inactive,
            DisconnectHidOutcome {
                restored_stealth: false,
                locked_screen: false,
            }
        );

        // Even if stealth restore errors, auto-lock still runs.
        let lock_after_err = RefCell::new(false);
        let err = prepare_hid_before_disconnect(
            true,
            true,
            true,
            4,
            |_| Err("restore err".to_string()),
            || {
                *lock_after_err.borrow_mut() = true;
                Ok(true)
            },
        )
        .unwrap_err();
        assert_eq!(err, "restore err");
        assert!(*lock_after_err.borrow());
    }

    static WIFI_TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn forget_device_removes_pairing_record_and_wifi_state() {
        let _env_guard = WIFI_TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "iphone_link_forget_test_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let pairing_dir = dir.join("pairing");
        let state_path = dir.join("wifi_state.json");
        std::fs::create_dir_all(&pairing_dir).unwrap();

        let prev_p = std::env::var_os("IPHONE_LINK_PAIRING_DIR");
        let prev_s = std::env::var_os("IPHONE_LINK_WIFI_STATE_PATH");
        unsafe {
            std::env::set_var("IPHONE_LINK_PAIRING_DIR", &pairing_dir);
            std::env::set_var("IPHONE_LINK_WIFI_STATE_PATH", &state_path);
        }

        let target_udid = "00008140-TESTDEVICE01";
        let other_udid = "00008140-TESTDEVICE02";
        iphone_link_apple::wifi::save_remote_record(
            target_udid,
            &[1u8; 16],
            &[2u8; 32],
            &[3u8; 32],
        )
        .unwrap();
        iphone_link_apple::wifi::save_remote_record(
            other_udid,
            &[4u8; 16],
            &[5u8; 32],
            &[6u8; 32],
        )
        .unwrap();
        iphone_link_apple::wifi::update_device_wifi_state(
            target_udid,
            Some(true),
            Some("192.168.1.50"),
            false,
            None,
            Some("Old iPhone"),
            true,
            true,
            None,
        );
        iphone_link_apple::wifi::update_device_wifi_state(
            other_udid,
            Some(true),
            Some("192.168.1.51"),
            false,
            None,
            Some("Active iPhone"),
            true,
            true,
            None,
        );

        let removed = iphone_link_apple::wifi::forget_device(target_udid).unwrap();
        assert!(removed);
        assert!(!iphone_link_apple::wifi::has_remote_record(target_udid));
        assert!(iphone_link_apple::wifi::is_device_wifi_forgotten(target_udid));
        assert!(iphone_link_apple::wifi::has_remote_record(other_udid));
        assert!(!iphone_link_apple::wifi::is_device_wifi_forgotten(other_udid));
        let state = iphone_link_apple::wifi::load_wifi_state_value();
        let devs = state.get("devices").and_then(|v| v.as_object()).unwrap();
        assert!(!devs.contains_key(target_udid));
        assert!(devs.contains_key(other_udid));

        unsafe {
            match prev_p {
                Some(v) => std::env::set_var("IPHONE_LINK_PAIRING_DIR", v),
                None => std::env::remove_var("IPHONE_LINK_PAIRING_DIR"),
            }
            match prev_s {
                Some(v) => std::env::set_var("IPHONE_LINK_WIFI_STATE_PATH", v),
                None => std::env::remove_var("IPHONE_LINK_WIFI_STATE_PATH"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forget_device_rejects_invalid_and_traversal_udids() {
        for bad in ["", "   ", "../etc", "foo/bar", "foo\\bar", "abc..def"] {
            assert!(
                iphone_link_apple::wifi::forget_device(bad).is_err(),
                "expected invalid UDID '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn concurrent_forget_device_and_wifi_state_updates_preserve_consistency() {
        let _env_guard = WIFI_TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "iphone_link_race_wifi_test_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let pairing_dir = dir.join("pairing");
        let state_path = dir.join("wifi_state.json");
        std::fs::create_dir_all(&pairing_dir).unwrap();

        let prev_p = std::env::var_os("IPHONE_LINK_PAIRING_DIR");
        let prev_s = std::env::var_os("IPHONE_LINK_WIFI_STATE_PATH");
        unsafe {
            std::env::set_var("IPHONE_LINK_PAIRING_DIR", &pairing_dir);
            std::env::set_var("IPHONE_LINK_WIFI_STATE_PATH", &state_path);
        }

        let anchor_udid = "00008140-ANCHOR000";
        let churn_udids = [
            "00008140-CHURN001",
            "00008140-CHURN002",
            "00008140-CHURN003",
        ];
        iphone_link_apple::wifi::save_remote_record(
            anchor_udid,
            &[9u8; 16],
            &[8u8; 32],
            &[7u8; 32],
        )
        .unwrap();
        iphone_link_apple::wifi::update_device_wifi_state(
            anchor_udid,
            Some(true),
            Some("192.168.10.20"),
            false,
            None,
            Some("Anchor iPhone"),
            true,
            true,
            None,
        );

        let barrier = Arc::new(std::sync::Barrier::new(6));
        let mut handles = Vec::new();
        for tid in 0..6usize {
            let b = barrier.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                for iter in 0..40usize {
                    let target = churn_udids[(tid + iter) % churn_udids.len()];
                    match tid % 3 {
                        0 => {
                            let _ = iphone_link_apple::wifi::save_remote_record(
                                target,
                                &[1u8; 16],
                                &[2u8; 32],
                                &[3u8; 32],
                            );
                            let _ = iphone_link_apple::wifi::forget_device(target);
                        }
                        1 => {
                            iphone_link_apple::wifi::update_device_wifi_state(
                                target,
                                Some(true),
                                Some("192.168.10.99"),
                                false,
                                None,
                                Some("Churn"),
                                true,
                                false,
                                None,
                            );
                            iphone_link_apple::wifi::update_device_full_metadata(
                                anchor_udid,
                                Some("Anchor iPhone"),
                                Some("iPhone17,1"),
                                None,
                                Some("27.0"),
                                None,
                                Some("192.168.10.20"),
                                Some(iter as u64 + 1),
                                Some(true),
                            );
                        }
                        _ => {
                            let st = iphone_link_apple::wifi::load_wifi_state_value();
                            assert!(
                                st.get("devices")
                                    .and_then(|v| v.as_object())
                                    .is_some_and(|m| m.contains_key(anchor_udid)),
                                "anchor device missing during concurrent state churn (iter={iter})"
                            );
                            let _ = iphone_link_apple::wifi::all_records();
                        }
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        for u in churn_udids {
            iphone_link_apple::wifi::forget_device(u).unwrap();
            assert!(!iphone_link_apple::wifi::has_remote_record(u));
        }
        assert!(iphone_link_apple::wifi::has_remote_record(anchor_udid));
        let final_state = iphone_link_apple::wifi::load_wifi_state_value();
        let devs = final_state
            .get("devices")
            .and_then(|v| v.as_object())
            .unwrap();
        assert!(devs.contains_key(anchor_udid));
        for u in churn_udids {
            assert!(!devs.contains_key(u));
        }

        unsafe {
            match prev_p {
                Some(v) => std::env::set_var("IPHONE_LINK_PAIRING_DIR", v),
                None => std::env::remove_var("IPHONE_LINK_PAIRING_DIR"),
            }
            match prev_s {
                Some(v) => std::env::set_var("IPHONE_LINK_WIFI_STATE_PATH", v),
                None => std::env::remove_var("IPHONE_LINK_WIFI_STATE_PATH"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_frame_pool_and_tiled_rotation_stress() {
        let pool = new_frame_buffer_pool();
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for tid in 0..4usize {
            let pool = pool.clone();
            let b = barrier.clone();
            handles.push(thread::spawn(move || {
                let src = DecodedVideoFrame {
                    width: 120,
                    height: 80,
                    stride: 120 * 4,
                    bgra: vec![(tid as u8).wrapping_add(17); 120 * 80 * 4],
                };
                b.wait();
                for iter in 0..40usize {
                    let rot = match (tid + iter) % 4 {
                        0 => 0,
                        1 => 90,
                        2 => 180,
                        _ => 270,
                    };
                    if let Some(out) = video_stage::transform_bgra_frame_with_pool(
                        &src,
                        2,
                        2,
                        2,
                        2,
                        rot,
                        Some(&pool),
                    ) {
                        assert!(out.width > 0 && out.height > 0);
                        assert_eq!(out.stride, (out.width as usize) * 4);
                        assert_eq!(out.bgra.len(), out.stride * (out.height as usize));
                        assert_eq!(out.bgra[0], (tid as u8).wrapping_add(17));
                        recycle_pooled_buffer(&pool, out.bgra);
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let cached = pool.lock().unwrap().len();
        assert!(cached <= 4, "frame pool exceeded bounded capacity: {cached}");
    }

    #[test]
    fn concurrent_tokio_notify_flush_barrier_never_misses_wakeups() {
        use std::sync::atomic::AtomicU64;

        let req = Arc::new(AtomicU64::new(0));
        let ack = Arc::new(AtomicU64::new(0));
        let notify = Arc::new(tokio::sync::Notify::new());
        let stop = Arc::new(AtomicBool::new(false));

        let pump_req = req.clone();
        let pump_ack = ack.clone();
        let pump_notify = notify.clone();
        let pump_stop = stop.clone();

        let pump = thread::spawn(move || {
            while !pump_stop.load(Ordering::Relaxed) {
                let snap = pump_req.load(Ordering::Acquire);
                let prev = pump_ack.fetch_max(snap, Ordering::Release);
                if snap > prev {
                    pump_notify.notify_waiters();
                } else {
                    thread::yield_now();
                }
            }
            pump_notify.notify_waiters();
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = Instant::now();
        rt.block_on(async {
            for _ in 0..400u32 {
                let ticket = req.fetch_add(1, Ordering::SeqCst) + 1;
                let deadline = tokio::time::Instant::now() + Duration::from_millis(80);
                while ack.load(Ordering::Acquire) < ticket {
                    let notified = notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if ack.load(Ordering::Acquire) >= ticket {
                        break;
                    }
                    assert!(
                        tokio::time::timeout_at(deadline, notified).await.is_ok(),
                        "flush barrier missed wakeup at ticket={ticket}"
                    );
                }
            }
        });
        stop.store(true, Ordering::Release);
        pump.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "unexpected delay across 400 barriers: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn wizard_hub_handles_reentrant_unsubscribe_and_wifi_error_reset() {
        let hub = device_manager::DeviceWizardHub::new();
        let seen = Rc::new(RefCell::new(Vec::<(usize, bool)>::new()));
        let unsub_slot: Rc<Cell<Option<u64>>> = Rc::new(Cell::new(None));

        let id1 = hub.subscribe({
            let hub_ref = hub.clone();
            let slot = unsub_slot.clone();
            let seen = seen.clone();
            Rc::new(move |devs, outcome| {
                seen.borrow_mut()
                    .push((devs.len(), outcome.map(|(ok, _)| *ok).unwrap_or(false)));
                if let Some(id) = slot.take() {
                    hub_ref.unsubscribe(id);
                }
            })
        });
        unsub_slot.set(Some(id1));

        let _id2 = hub.subscribe({
            let seen = seen.clone();
            Rc::new(move |devs, outcome| {
                seen.borrow_mut()
                    .push((devs.len() + 100, outcome.map(|(ok, _)| *ok).unwrap_or(false)));
            })
        });

        hub.notify_wifi_setup_result(false, "iPhone locked".to_string());
        assert_eq!(*seen.borrow(), vec![(0, false), (100, false)]);

        seen.borrow_mut().clear();
        hub.notify_wifi_setup_result(true, "Paired".to_string());
        // Listener 1 unsubscribed itself re-entrantly; only listener 2 must fire now.
        assert_eq!(*seen.borrow(), vec![(100, true)]);
    }

    #[test]
    fn build_dependency_install_script_covers_apt_dnf_and_service_only() {
        assert_eq!(
            diagnostics::build_dependency_install_script(
                Some(diagnostics::LinuxPkgManager::Apt),
                false,
                false,
                false,
                false,
                false,
                false,
            ),
            None
        );
        let apt_script = diagnostics::build_dependency_install_script(
            Some(diagnostics::LinuxPkgManager::Apt),
            true,
            true,
            true,
            true,
            false,
            false,
        )
        .unwrap();
        assert!(apt_script.contains("apt-get install -y usbmuxd"));
        assert!(apt_script.contains("gstreamer1.0-libav"));
        assert!(apt_script.contains("bluez"));
        assert!(apt_script.contains("systemctl enable --now usbmuxd"));

        let svc_only = diagnostics::build_dependency_install_script(
            Some(diagnostics::LinuxPkgManager::Pacman),
            false,
            true,
            false,
            false,
            false,
            true,
        )
        .unwrap();
        assert_eq!(svc_only, "systemctl enable --now usbmuxd avahi-daemon");
    }

    #[test]
    fn wizard_hub_notifies_deps_install_outcome_and_unsubscribes() {
        let hub = device_manager::DeviceWizardHub::new();
        let seen = Rc::new(RefCell::new(Vec::<(bool, String)>::new()));
        let sub_id = hub.subscribe_deps({
            let seen = seen.clone();
            Rc::new(move |outcome| {
                if let Some((ok, msg)) = outcome {
                    seen.borrow_mut().push((*ok, msg.clone()));
                }
            })
        });
        hub.notify_deps_install_result(false, "Cancelled".to_string());
        assert_eq!(*seen.borrow(), vec![(false, "Cancelled".to_string())]);
        hub.unsubscribe(sub_id);
        hub.notify_deps_install_result(true, "Done".to_string());
        assert_eq!(seen.borrow().len(), 1);
    }

    #[test]
    fn stealth_op_gen_supersedes_stale_concurrent_toggles() {
        let g1 = next_stealth_op_gen();
        let g2 = next_stealth_op_gen();
        let g3 = next_stealth_op_gen();
        assert!(g1 < g2 && g2 < g3);
        let msg = set_iphone_stealth_dim_serialized(false, 4, g1).unwrap();
        assert_eq!(msg, "Superseded by newer Stealth Dim toggle.");
    }

    #[test]
    fn wake_lock_op_gen_supersedes_stale_toggles_and_checks_hid() {
        let g1 = next_wake_lock_op_gen();
        let g2 = next_wake_lock_op_gen();
        assert!(g1 < g2);
        let (msg, stealth_state) = set_iphone_wake_or_lock_serialized(true, 4, g1).unwrap();
        assert_eq!(msg, "Superseded by newer Lock toggle.");
        assert_eq!(stealth_state, None);
        assert!(set_iphone_wake_or_lock_serialized(true, 4, g2).is_err());
        assert!(set_iphone_mute_serialized(true).is_err());
    }

    #[test]
    fn lock_switch_wakeup_runs_auto_unlock_then_stealth_in_order() {
        let order = RefCell::new(Vec::new());
        let (msg, stealth_state) = execute_lock_switch_wake_flow(
            4,
            || true,
            || Some("123456".to_string()),
            |pin| {
                assert_eq!(pin, "123456");
                order.borrow_mut().push("unlock");
                Ok(true)
            },
            || {
                order.borrow_mut().push("wake_only");
                Ok(true)
            },
            |rs| {
                assert_eq!(rs, 4);
                order.borrow_mut().push("stealth");
                Ok("ok".into())
            },
        )
        .unwrap();
        assert_eq!(*order.borrow(), vec!["unlock", "stealth"]);
        assert_eq!(stealth_state, Some(true));
        assert!(msg.contains("unlocked") && msg.contains("Stealth Dim"));

        // When no PIN is saved, falls back to wake then stealth without error
        let order2 = RefCell::new(Vec::new());
        let (msg2, stealth2) = execute_lock_switch_wake_flow(
            4,
            || true,
            || None,
            |_| {
                order2.borrow_mut().push("unlock");
                Ok(true)
            },
            || {
                order2.borrow_mut().push("wake_only");
                Ok(true)
            },
            |_| {
                order2.borrow_mut().push("stealth");
                Ok("ok".into())
            },
        )
        .unwrap();
        assert_eq!(*order2.borrow(), vec!["wake_only", "stealth"]);
        assert_eq!(stealth2, Some(true));
        assert!(msg2.contains("Stealth Dim"));

        // When superseded by a newer Lock toggle mid-wait, skips stealth cleanly
        let order3 = RefCell::new(Vec::new());
        let still_active = Cell::new(true);
        let (msg3, stealth3) = execute_lock_switch_wake_flow(
            4,
            || {
                let cur = still_active.get();
                still_active.set(false);
                cur
            },
            || Some("123456".to_string()),
            |_| {
                order3.borrow_mut().push("unlock");
                Ok(true)
            },
            || Ok(true),
            |_| {
                order3.borrow_mut().push("stealth");
                Ok("ok".into())
            },
        )
        .unwrap();
        assert_eq!(*order3.borrow(), vec!["unlock"]);
        assert_eq!(stealth3, None);
        assert!(msg3.contains("Superseded"));
    }

    #[test]
    fn hid_lock_tap_duration_and_home_combo_bezel_coordinates() {
        use iphone_link_apple::hid::{IndigoButton, LOCK_HOLD_DURATION_MS, resolve_named_button};
        use iphone_link_apple::physical_stream::{
            build_home_combo_swipe_steps, clamp_power_lock_hold_ms,
        };

        assert_eq!(LOCK_HOLD_DURATION_MS, 90);
        assert_eq!(clamp_power_lock_hold_ms(10), 60);
        assert_eq!(clamp_power_lock_hold_ms(90), 90);
        assert_eq!(clamp_power_lock_hold_ms(500), 140);

        let (_, _, lock_hold) = resolve_named_button("lock").unwrap();
        assert_eq!(lock_hold, 90);
        assert_eq!(IndigoButton::from_name("lock").unwrap().1, 90);
        assert_eq!(resolve_named_button("wake").unwrap().2, 50);
        assert_eq!(resolve_named_button("mute").unwrap().2, 50);

        let portrait = build_home_combo_swipe_steps(0);
        assert_eq!(portrait[0], (false, 32768, 65535, 4));
        assert_eq!(portrait[1], (true, 32768, 65535, 8));
        assert_eq!(portrait[5], (true, 32768, 63000, 8));
        assert_eq!(portrait[9], (true, 32768, 20000, 8));
        assert_eq!(portrait[10], (false, 32768, 20000, 0));

        let landscape = build_home_combo_swipe_steps(90);
        assert_ne!(landscape[1], portrait[1]);
        assert_eq!(landscape[1].3, 8);
    }

    #[test]
    fn auto_bt_forward_respects_mute_off_backoff_and_airplay() {
        assert!(resolve_should_attempt_auto_bt(
            true,
            true,
            false,
            false,
            false,
            false,
            0,
            None,
        ));
        assert!(!resolve_should_attempt_auto_bt(
            true,
            true,
            true,
            false,
            false,
            false,
            0,
            None,
        ));
        assert!(!resolve_should_attempt_auto_bt(
            true,
            true,
            false,
            true,
            false,
            false,
            0,
            None,
        ));
        assert!(!resolve_should_attempt_auto_bt(
            true,
            true,
            false,
            false,
            true,
            false,
            0,
            None,
        ));
        assert!(!resolve_should_attempt_auto_bt(
            true,
            true,
            false,
            false,
            false,
            false,
            1,
            Some(Duration::from_secs(2)),
        ));
        assert!(resolve_should_attempt_auto_bt(
            true,
            true,
            false,
            false,
            false,
            false,
            1,
            Some(Duration::from_secs(6)),
        ));
        assert!(!resolve_should_attempt_auto_bt(
            true,
            true,
            false,
            false,
            false,
            false,
            3,
            Some(Duration::from_secs(30)),
        ));
    }
}
