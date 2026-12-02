use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uchar, c_ulong, c_void};
use std::ptr;

use adw::prelude::*;

/// Ideal minimum companion window bounds (clamped dynamically to active monitor work area).
pub const IDEAL_MIN_WINDOW_WIDTH: i32 = 400;
pub const IDEAL_MIN_WINDOW_HEIGHT: i32 = 520;

/// Mirror page horizontal & initial vertical chrome overhead in logical pixels.
pub const HORIZONTAL_STAGE_MARGINS: i32 = 28;
pub const DEFAULT_VERTICAL_CHROME: i32 = 154;

/// Default modern iPhone portrait aspect ratio (9 : 19.5) before first video frame.
pub const DEFAULT_IPHONE_ASPECT_RATIO: f64 = 9.0 / 19.5;
/// Default iPad portrait aspect ratio (3 : 4) when iPad profile is selected.
pub const DEFAULT_IPAD_ASPECT_RATIO: f64 = 3.0 / 4.0;

/// Resolves stage aspect ratio honoring user `device_profile` preference (`"auto"`, `"iphone"`, `"ipad"`).
pub fn resolve_profile_aspect_ratio(profile: &str, detected_aspect: f64) -> f64 {
    let fallback = detected_aspect.clamp(0.35, 2.50);
    match profile.trim().to_ascii_lowercase().as_str() {
        "iphone" => {
            if fallback > 1.0 {
                (19.5_f64 / 9.0_f64).clamp(0.35, 2.50)
            } else {
                DEFAULT_IPHONE_ASPECT_RATIO
            }
        }
        "ipad" => {
            if fallback > 1.0 {
                (4.0_f64 / 3.0_f64).clamp(0.35, 2.50)
            } else {
                DEFAULT_IPAD_ASPECT_RATIO
            }
        }
        _ => fallback,
    }
}

/// GDK rectangle FFI layout matching `GdkRectangle` for X11 workarea queries.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct GdkRectFfi {
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
}

/// Remaining usable screen rectangle after preserving GNOME Top Bar and Dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorWorkArea {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// GNOME 51 / Libadwaita 1.8+ HIG styling tokens matched cleanly to Nautilus 51.
/// Keeps surfaces 100% opaque under translucent GTK user themes (e.g. MacTahoe)
/// and enforces uniform 4px/8px/12px GNOME spacing and headerbar alignment.
pub const GNOME51_CSS: &str = r#"
window.gnome51-window {
    background-color: var(--view-bg-color, @view_bg_color);
}

window.gnome51-window .gnome51-sidebar-pane {
    background-color: color-mix(in srgb, var(--window-fg-color, @window_fg_color) 5%, var(--view-bg-color, @view_bg_color));
    border-right: 1px solid color-mix(in srgb, var(--window-fg-color, @window_fg_color) 9%, transparent);
}

window.gnome51-window .gnome51-content-pane {
    background-color: var(--view-bg-color, @view_bg_color);
}

window.gnome51-window headerbar {
    min-height: 46px;
    background: transparent;
    box-shadow: none;
}

.gnome51-window .gnome51-sidebar-scroll {
    background: transparent;
}

.gnome51-sidebar-scroll list.navigation-sidebar {
    background: transparent;
    padding: 4px 8px;
}

.gnome51-sidebar-scroll list.navigation-sidebar > row {
    min-height: 36px;
    padding: 0 10px;
    margin: 1px 0;
    border-radius: 8px;
}

.gnome51-sidebar-status {
    margin: 4px 10px 10px 10px;
    padding: 6px 12px;
    border-radius: 9px;
    background-color: color-mix(in srgb, var(--window-fg-color, @window_fg_color) 6%, transparent);
}

.gnome51-status-dot {
    min-width: 8px;
    min-height: 8px;
    border-radius: 99px;
    background-color: color-mix(in srgb, var(--window-fg-color, @window_fg_color) 35%, transparent);
}

.gnome51-status-dot.online {
    background-color: #2ec27e;
}

.gnome51-status-dot.streaming {
    background-color: #3584e4;
}

.gnome51-status-dot.error {
    background-color: #e01b24;
}

window.gnome51-window .gnome51-pathbar {
    background-color: color-mix(in srgb, var(--window-fg-color, @window_fg_color) 7%, transparent);
    border-radius: 9px;
    padding: 3px;
}

window.gnome51-window .gnome51-pathbar button.toggle {
    min-height: 28px;
    min-width: 56px;
    padding: 0 14px;
    margin: 0;
    border-radius: 7px;
    font-size: 13px;
    font-weight: 600;
    border: none;
    outline: none;
    box-shadow: none;
    background-image: none;
    background-color: transparent;
    color: color-mix(in srgb, var(--window-fg-color, @window_fg_color) 62%, transparent);
    transition: background-color 140ms ease, color 140ms ease, box-shadow 140ms ease;
}

window.gnome51-window .gnome51-pathbar button.toggle:hover:not(:checked) {
    background-color: color-mix(in srgb, var(--window-fg-color, @window_fg_color) 5%, transparent);
    color: var(--window-fg-color, @window_fg_color);
}

window.gnome51-window .gnome51-pathbar button.toggle:checked {
    background-color: var(--view-bg-color, @view_bg_color);
    color: var(--window-fg-color, @window_fg_color);
    box-shadow: 0 1px 3px rgba(0, 0, 0, 0.14);
}

window.gnome51-window .gnome51-transport-tabs {
    background-color: color-mix(in srgb, var(--window-fg-color, @window_fg_color) 8%, transparent);
    border-radius: 12px;
    padding: 4px;
}

window.gnome51-window .gnome51-transport-tabs .gnome51-pathbar {
    background-color: transparent;
    padding: 0;
    border-radius: 9px;
}

window.gnome51-window .gnome51-transport-tabs .gnome51-pathbar button.toggle {
    min-height: 32px;
    border-radius: 9px;
    font-size: 13px;
}

window.gnome51-window .gnome51-tab-refresh {
    min-width: 32px;
    min-height: 32px;
    padding: 0;
    border-radius: 9px;
}

.gnome51-stage {
    background-color: transparent;
    border-radius: 28px;
    border: none;
}

.gnome51-connecting-card {
    padding: 20px 24px;
    border-radius: 14px;
}

.gnome51-hw-pill {
    min-width: 0;
    min-height: 30px;
    padding: 4px 8px;
    font-size: 12px;
    font-weight: 600;
    border-radius: 99px;
}

.gnome51-stage-icon {
    min-width: 30px;
    min-height: 30px;
    padding: 0;
    border-radius: 99px;
}

.gnome51-bottom-bar {
    min-height: 28px;
    padding: 4px 16px 8px 16px;
    background: transparent;
}

.gnome51-pill-chip {
    font-size: 12px;
    font-weight: 600;
}

popover button.gnome51-menu-btn {
    padding: 6px 12px;
    min-height: 30px;
    margin: 0;
    border-radius: 7px;
    font-weight: 400;
}

popover .gnome51-menu-toggle {
    padding: 4px 10px 4px 12px;
    min-height: 30px;
    margin: 0;
}
"#;

/// Minimalist headerbar page titles.
pub fn page_title(page_id: &str, lang_en: bool) -> &'static str {
    match (page_id, lang_en) {
        ("settings", true) => "Preferences",
        ("settings", false) => "Pengaturan",
        (_, true) => "Mirror",
        (_, false) => "Layar",
    }
}

/// Registers application-level GNOME 51 CSS once a default GDK display is present.
pub fn install_gnome51_css() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_string(GNOME51_CSS);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_USER,
    );
}

/// Configures modern GTK 4.8+ `ContentFit` without deprecated `set_keep_aspect_ratio`.
pub fn apply_picture_fit_mode(preview: &gtk::Picture, fit: &str) {
    preview.set_can_shrink(fit != "original_ratio");
    let content_fit = match fit {
        "edge_to_edge" => gtk::ContentFit::Fill,
        "original_ratio" => gtk::ContentFit::ScaleDown,
        _ => gtk::ContentFit::Contain,
    };
    preview.set_content_fit(content_fit);
    if fit == "original_ratio" {
        preview.set_halign(gtk::Align::Center);
        preview.set_valign(gtk::Align::Center);
    } else {
        preview.set_halign(gtk::Align::Fill);
        preview.set_valign(gtk::Align::Fill);
    }
}

/// Computes dynamic minimum `(width, height)` safe for both the UI layout and current monitor.
pub fn compute_dynamic_min_size(work: Option<MonitorWorkArea>) -> (i32, i32) {
    match work {
        Some(area) => (
            IDEAL_MIN_WINDOW_WIDTH.min(area.width.max(360)),
            IDEAL_MIN_WINDOW_HEIGHT.min(area.height.max(360)),
        ),
        None => (IDEAL_MIN_WINDOW_WIDTH, IDEAL_MIN_WINDOW_HEIGHT),
    }
}

/// Computes `(width, height)` matching the active iPhone aspect ratio within `work`,
/// fitting cleanly inside remaining screen space without leaving wide side/bottom margins.
pub fn compute_companion_window_size_for_stage(
    work: MonitorWorkArea,
    aspect_ratio: f64,
    vertical_chrome: i32,
    horizontal_chrome: i32,
    is_mirroring: bool,
) -> (i32, i32) {
    let aspect = aspect_ratio.clamp(0.35, 2.50);
    let v_chrome = vertical_chrome.clamp(96, 260).min(work.height.saturating_sub(200).max(96));
    let h_chrome = horizontal_chrome.clamp(0, 80);
    let max_stage_w = (work.width - h_chrome).max(200);
    let max_stage_h = (work.height - v_chrome).max(200);

    let stage_h = max_stage_h
        .min(((max_stage_w as f64) / aspect).round() as i32)
        .max(200);
    let stage_w = ((stage_h as f64) * aspect).round().max(200.0) as i32;

    let min_content_w = if is_mirroring { 384 } else { 420 };
    let win_w = (stage_w + h_chrome).max(min_content_w).min(work.width.max(384));
    let win_h = (stage_h + v_chrome).min(work.height.max(360));
    (win_w, win_h)
}

/// Computes startup `(width, height)` matching the iPhone aspect width at full usable screen height.
pub fn compute_companion_window_size(
    work: MonitorWorkArea,
    aspect_ratio: f64,
) -> (i32, i32) {
    compute_companion_window_size_for_stage(
        work,
        aspect_ratio,
        DEFAULT_VERTICAL_CHROME,
        HORIZONTAL_STAGE_MARGINS,
        false,
    )
}

/// Applies non-resizable exact `(target_w, target_h)` bounds to `window` and docks it flush right.
pub fn apply_locked_window_size(
    window: &adw::ApplicationWindow,
    work: MonitorWorkArea,
    target_w: i32,
    target_h: i32,
) {
    if window.is_fullscreen() {
        return;
    }
    window.set_resizable(false);
    window.set_size_request(target_w, target_h);
    window.set_default_size(target_w, target_h);
    let win_ref = window.clone();
    gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(40), move || {
        if !win_ref.is_fullscreen() {
            snap_window_to_right_edge(&win_ref, work, Some(target_w));
        }
    });
}

const RTLD_LAZY: c_int = 1;

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
}

unsafe fn load_symbol<T: Copy>(lib_names: &[&CStr], sym_name: &CStr) -> Option<(T, *mut c_void)> {
    for lib in lib_names {
        let handle = unsafe { dlopen(lib.as_ptr(), RTLD_LAZY) };
        if handle.is_null() {
            continue;
        }
        let ptr_sym = unsafe { dlsym(handle, sym_name.as_ptr()) };
        if !ptr_sym.is_null() && std::mem::size_of::<T>() == std::mem::size_of::<*mut c_void>() {
            let func = unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr_sym) };
            return Some((func, handle));
        }
        unsafe { dlclose(handle) };
    }
    None
}

fn query_x11_work_area() -> Option<MonitorWorkArea> {
    type FnOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type FnCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnDefaultRoot = unsafe extern "C" fn(*mut c_void) -> c_ulong;
    type FnInternAtom = unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong;
    type FnGetProp = unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        c_ulong,
        c_long,
        c_long,
        c_int,
        c_ulong,
        *mut c_ulong,
        *mut c_int,
        *mut c_ulong,
        *mut c_ulong,
        *mut *mut c_uchar,
    ) -> c_int;
    type FnXFree = unsafe extern "C" fn(*mut c_void) -> c_int;

    unsafe {
        let libs = [c"libX11.so.6", c"libX11.so"];
        let (x_open, h1) = load_symbol::<FnOpenDisplay>(&libs, c"XOpenDisplay")?;
        let Some((x_close, h2)) = load_symbol::<FnCloseDisplay>(&libs, c"XCloseDisplay") else {
            dlclose(h1);
            return None;
        };
        let Some((x_root, h3)) = load_symbol::<FnDefaultRoot>(&libs, c"XDefaultRootWindow") else {
            dlclose(h1);
            dlclose(h2);
            return None;
        };
        let Some((x_atom, h4)) = load_symbol::<FnInternAtom>(&libs, c"XInternAtom") else {
            dlclose(h1);
            dlclose(h2);
            dlclose(h3);
            return None;
        };
        let Some((x_prop, h5)) = load_symbol::<FnGetProp>(&libs, c"XGetWindowProperty") else {
            dlclose(h1);
            dlclose(h2);
            dlclose(h3);
            dlclose(h4);
            return None;
        };
        let Some((x_free, h6)) = load_symbol::<FnXFree>(&libs, c"XFree") else {
            dlclose(h1);
            dlclose(h2);
            dlclose(h3);
            dlclose(h4);
            dlclose(h5);
            return None;
        };

        let dpy = x_open(ptr::null());
        if dpy.is_null() {
            for h in [h1, h2, h3, h4, h5, h6] {
                dlclose(h);
            }
            return None;
        }
        let root = x_root(dpy);
        let atom = x_atom(dpy, c"_NET_WORKAREA".as_ptr(), 1);
        let mut actual_type: c_ulong = 0;
        let mut actual_format: c_int = 0;
        let mut nitems: c_ulong = 0;
        let mut bytes_after: c_ulong = 0;
        let mut prop: *mut c_uchar = ptr::null_mut();

        let result = if atom != 0
            && x_prop(
                dpy,
                root,
                atom,
                0,
                4,
                0,
                0, // AnyPropertyType
                &mut actual_type,
                &mut actual_format,
                &mut nitems,
                &mut bytes_after,
                &mut prop,
            ) == 0
            && !prop.is_null()
            && actual_format == 32
            && nitems >= 4
        {
            let vals = std::slice::from_raw_parts(prop as *const c_long, nitems as usize);
            let area = MonitorWorkArea {
                x: vals[0] as i32,
                y: vals[1] as i32,
                width: vals[2] as i32,
                height: vals[3] as i32,
            };
            x_free(prop as *mut c_void);
            (area.width >= 400 && area.height >= 400).then_some(area)
        } else {
            if !prop.is_null() {
                x_free(prop as *mut c_void);
            }
            None
        };

        x_close(dpy);
        for h in [h1, h2, h3, h4, h5, h6] {
            dlclose(h);
        }
        result
    }
}

fn query_gtk_x11_monitor_workarea(monitor: &gtk::gdk::Monitor) -> Option<MonitorWorkArea> {
    type FnGetWorkarea = unsafe extern "C" fn(*mut c_void, *mut GdkRectFfi);
    unsafe {
        let gtk_libs = [c"libgtk-4.so.1", c"libgtk-4.so"];
        let (get_wa, h_gtk) =
            load_symbol::<FnGetWorkarea>(&gtk_libs, c"gdk_x11_monitor_get_workarea")?;
        let mut rect = GdkRectFfi::default();
        get_wa(monitor.as_ptr() as *mut c_void, &mut rect);
        dlclose(h_gtk);
        (rect.width >= 360 && rect.height >= 360).then_some(MonitorWorkArea {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        })
    }
}

fn query_gtk_x11_primary_monitor(display: &gtk::gdk::Display) -> Option<gtk::gdk::Monitor> {
    type FnGetPrimary = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    unsafe {
        let gtk_libs = [c"libgtk-4.so.1", c"libgtk-4.so"];
        let (get_primary, h_gtk) =
            load_symbol::<FnGetPrimary>(&gtk_libs, c"gdk_x11_display_get_primary_monitor")?;
        let mon_ptr = get_primary(display.as_ptr() as *mut c_void);
        dlclose(h_gtk);
        if mon_ptr.is_null() {
            return None;
        }
        Some(gtk::glib::translate::from_glib_none(
            mon_ptr as *mut gtk::gdk::ffi::GdkMonitor,
        ))
    }
}

/// Dynamically reads the usable work area of the active (or primary) monitor,
/// preserving whatever GNOME top bar, dock, or panel exists on the running laptop.
pub fn query_monitor_work_area(window: Option<&adw::ApplicationWindow>) -> Option<MonitorWorkArea> {
    if let Some(display) = gtk::gdk::Display::default() {
        let monitor = window
            .and_then(|w| w.surface())
            .and_then(|s| display.monitor_at_surface(&s))
            .or_else(|| query_gtk_x11_primary_monitor(&display))
            .or_else(|| {
                display
                    .monitors()
                    .item(0)
                    .and_then(|obj| obj.downcast::<gtk::gdk::Monitor>().ok())
            });

        if let Some(ref mon) = monitor {
            if let Some(area) = query_gtk_x11_monitor_workarea(mon) {
                return Some(area);
            }
            if let Some(area) = query_x11_work_area() {
                let scale = mon.scale_factor().max(1);
                return Some(MonitorWorkArea {
                    x: area.x / scale,
                    y: area.y / scale,
                    width: (area.width / scale).max(360),
                    height: (area.height / scale).max(360),
                });
            }
            let geom = mon.geometry();
            if geom.width() >= 360 && geom.height() >= 360 {
                return Some(MonitorWorkArea {
                    x: geom.x(),
                    y: geom.y(),
                    width: geom.width(),
                    height: geom.height(),
                });
            }
        }
    }
    query_x11_work_area()
}

/// Positions a mapped X11/XWayland window flush against the right edge inside `work`.
pub fn snap_window_to_right_edge(
    window: &adw::ApplicationWindow,
    work: MonitorWorkArea,
    target_logical_width: Option<i32>,
) {
    let Some(surface) = window.surface() else {
        return;
    };
    type FnGetXid = unsafe extern "C" fn(*mut c_void) -> c_ulong;
    type FnOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type FnMoveWindow = unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int) -> c_int;
    type FnFlush = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;

    unsafe {
        let gtk_libs = [c"libgtk-4.so.1", c"libgtk-4.so"];
        let Some((get_xid, h_gtk)) =
            load_symbol::<FnGetXid>(&gtk_libs, c"gdk_x11_surface_get_xid")
        else {
            return;
        };
        let xid = get_xid(surface.as_ptr() as *mut c_void);
        dlclose(h_gtk);
        if xid == 0 {
            return;
        }

        let x11_libs = [c"libX11.so.6", c"libX11.so"];
        let Some((x_open, h1)) = load_symbol::<FnOpenDisplay>(&x11_libs, c"XOpenDisplay") else {
            return;
        };
        let Some((x_move, h2)) = load_symbol::<FnMoveWindow>(&x11_libs, c"XMoveWindow") else {
            dlclose(h1);
            return;
        };
        let Some((x_flush, h3)) = load_symbol::<FnFlush>(&x11_libs, c"XFlush") else {
            dlclose(h1);
            dlclose(h2);
            return;
        };
        let Some((x_close, h4)) = load_symbol::<FnCloseDisplay>(&x11_libs, c"XCloseDisplay") else {
            dlclose(h1);
            dlclose(h2);
            dlclose(h3);
            return;
        };

        let dpy = x_open(ptr::null());
        if !dpy.is_null() {
            let scale = surface.scale_factor().max(1);
            let win_w = target_logical_width
                .unwrap_or_else(|| {
                    if window.width() > 0 {
                        window.width()
                    } else {
                        window.default_width()
                    }
                })
                .max(1);
            let target_x = (work.x + work.width - win_w).max(work.x) * scale;
            let target_y = work.y * scale;
            x_move(dpy, xid, target_x, target_y);
            x_flush(dpy);
            x_close(dpy);
        }
        for h in [h1, h2, h3, h4] {
            dlclose(h);
        }
    }
}

/// Ensures `GDK_BACKEND=x11` is selected when running on Linux desktop with XWayland/X11
/// unless the user explicitly requested pure Wayland (`GDK_BACKEND=wayland`), enabling exact
/// right-edge window docking while preserving GNOME top bar and dock height.
pub fn configure_desktop_backend_for_docking() {
    if std::env::var_os("DISPLAY").is_none() {
        return;
    }
    let current = std::env::var("GDK_BACKEND").ok();
    let use_x11 = match current.as_deref() {
        None | Some("") => true,
        Some(v) if v.contains(',') && v.contains("x11") => true,
        _ => false,
    };
    if use_x11 {
        let _ = CString::new("x11");
        // Safety: invoked on the single main thread at process startup before spawning threads.
        unsafe {
            std::env::set_var("GDK_BACKEND", "x11");
        }
    }
}

/// Wraps multiple action controls cleanly inside a Libadwaita `PreferencesRow` so
/// secondary tabs fit narrow companion window widths without forcing horizontal overflow.
pub fn build_action_strip_row(widgets: &[&gtk::Widget], max_per_line: u32) -> adw::PreferencesRow {
    let flow = gtk::FlowBox::new();
    flow.set_selection_mode(gtk::SelectionMode::None);
    flow.set_min_children_per_line(1);
    flow.set_max_children_per_line(max_per_line.max(1));
    flow.set_row_spacing(6);
    flow.set_column_spacing(6);
    flow.set_margin_start(12);
    flow.set_margin_end(12);
    flow.set_margin_top(8);
    flow.set_margin_bottom(8);
    for w in widgets {
        flow.insert(*w, -1);
    }
    adw::PreferencesRow::builder()
        .activatable(false)
        .selectable(false)
        .child(&flow)
        .build()
}

/// Presents native Libadwaita 1.5+ `adw::AboutDialog`.
pub fn present_about_dialog(parent: &adw::ApplicationWindow, version: &str, website: &str) {
    let clean_repo = website.trim_end_matches('/');
    let dialog = adw::AboutDialog::builder()
        .application_name("iPhone Link GTK")
        .application_icon("io.github.kelvindaniyar.iphone-link")
        .developer_name("kelvindaniyar and widifirmaan")
        .version(version)
        .website(clean_repo)
        .issue_url(&format!("{clean_repo}/issues"))
        .license_type(gtk::License::Gpl30)
        .developers([
            "kelvindaniyar https://github.com/kelvindaniyar/iphone-link",
            "widifirmaan https://widifirmaan.web.id",
        ])
        .build();
    dialog.present(Some(parent));
}

/// Presents native Libadwaita 1.8+ `adw::ShortcutsDialog` (GNOME 51 keycap layout).
pub fn present_shortcuts_dialog(parent: &adw::ApplicationWindow, lang_en: bool) {
    let dialog = adw::ShortcutsDialog::new();

    let nav = adw::ShortcutsSection::new(Some(if lang_en {
        "Mirroring Stage & Navigation"
    } else {
        "Layar Mirror & Navigasi"
    }));
    for (title, accel) in [
        (
            if lang_en {
                "Toggle fullscreen"
            } else {
                "Layar penuh"
            },
            "F11",
        ),
        (
            if lang_en {
                "Toggle landscape (270°)"
            } else {
                "Mode lanskap (270°)"
            },
            "<Alt>h",
        ),
        (
            if lang_en {
                "Swipe back on iPhone"
            } else {
                "Geser kembali di iPhone"
            },
            "<Alt>Left",
        ),
        (
            if lang_en {
                "Pause / resume direct PC keyboard"
            } else {
                "Jeda / aktifkan keyboard PC langsung"
            },
            "<Ctrl>k",
        ),
        (
            if lang_en {
                "Mute / unmute PC audio"
            } else {
                "Bisukan / aktifkan audio PC"
            },
            "<Alt>m",
        ),
    ] {
        nav.add(adw::ShortcutsItem::new(title, accel));
    }
    dialog.add(nav);

    let clipboard_sec = adw::ShortcutsSection::new(Some(if lang_en {
        "Clipboard & iOS Shortcuts"
    } else {
        "Clipboard & Pintasan iOS"
    }));
    for (title, accel) in [
        (
            if lang_en {
                "Type PC clipboard on iPhone"
            } else {
                "Ketik clipboard PC ke iPhone"
            },
            "<Ctrl><Shift>v <Alt>v",
        ),
        (
            if lang_en {
                "Smart paste (iPhone clipboard or PC paste)"
            } else {
                "Tempel pintar (clipboard iPhone atau PC)"
            },
            "<Ctrl>v",
        ),
        (
            if lang_en {
                "iOS Select All / Copy / Cut / Undo"
            } else {
                "iOS Pilih Semua / Salin / Potong / Urungkan"
            },
            "<Ctrl>a <Ctrl>c <Ctrl>x <Ctrl>z",
        ),
        (
            if lang_en {
                "Copy text from iPhone screen (OCR)"
            } else {
                "Salin teks dari layar iPhone (OCR)"
            },
            "<Alt>c",
        ),
        (
            if lang_en {
                "Copy links/URLs from screen (OCR)"
            } else {
                "Salin tautan/URL dari layar (OCR)"
            },
            "<Alt>b",
        ),
    ] {
        clipboard_sec.add(adw::ShortcutsItem::new(title, accel));
    }
    dialog.add(clipboard_sec);

    let stealth = adw::ShortcutsSection::new(Some(if lang_en {
        "Stealth Dim & Power"
    } else {
        "Layar Redup & Daya"
    }));
    for (title, accel) in [
        (
            if lang_en {
                "Toggle Stealth Dim brightness"
            } else {
                "Aktifkan / matikan Stealth Dim"
            },
            "<Alt>d",
        ),
        (
            if lang_en {
                "Lock iPhone screen"
            } else {
                "Kunci layar iPhone"
            },
            "<Alt>l",
        ),
        (
            if lang_en {
                "Wake & unlock iPhone with saved PIN"
            } else {
                "Bangunkan & buka kunci iPhone"
            },
            "<Alt>u",
        ),
        (
            if lang_en {
                "Clear input & frame buffers"
            } else {
                "Bersihkan cache input & frame"
            },
            "<Alt>r",
        ),
    ] {
        stealth.add(adw::ShortcutsItem::new(title, accel));
    }
    dialog.add(stealth);

    dialog.present(Some(parent));
}

/// Launches an external HTTPS URI using modern GTK 4.10+ `gtk::UriLauncher`.
pub fn launch_external_uri(parent: &adw::ApplicationWindow, url: &str) {
    let launcher = gtk::UriLauncher::new(url);
    launcher.launch(Some(parent), None::<&gtk::gio::Cancellable>, |_| {});
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_titles_cover_mirror_and_settings_in_both_languages() {
        assert_eq!(page_title("mirror", true), "Mirror");
        assert_eq!(page_title("mirror", false), "Layar");
        assert_eq!(page_title("settings", true), "Preferences");
        assert_eq!(page_title("settings", false), "Pengaturan");
    }

    #[test]
    fn profile_aspect_ratio_honors_iphone_ipad_and_auto() {
        let ipad_portrait = resolve_profile_aspect_ratio("ipad", DEFAULT_IPHONE_ASPECT_RATIO);
        assert!((ipad_portrait - 0.75).abs() < 1e-6);
        let ipad_landscape = resolve_profile_aspect_ratio("ipad", 16.0 / 9.0);
        assert!((ipad_landscape - (4.0 / 3.0)).abs() < 1e-6);
        let iphone_portrait = resolve_profile_aspect_ratio("iphone", DEFAULT_IPAD_ASPECT_RATIO);
        assert!((iphone_portrait - DEFAULT_IPHONE_ASPECT_RATIO).abs() < 1e-6);
        let auto_custom = resolve_profile_aspect_ratio("auto", 0.62);
        assert!((auto_custom - 0.62).abs() < 1e-6);
    }

    #[test]
    fn css_defines_core_gnome51_classes() {
        for class in [
            ".gnome51-window",
            ".gnome51-sidebar-pane",
            ".gnome51-content-pane",
            ".gnome51-sidebar-scroll",
            ".gnome51-pathbar",
            ".gnome51-transport-tabs",
            ".gnome51-tab-refresh",
            ".gnome51-menu-btn",
            ".gnome51-menu-toggle",
            ".gnome51-stage",
            ".gnome51-hw-pill",
            ".gnome51-stage-icon",
            ".gnome51-status-dot",
            ".gnome51-bottom-bar",
            ".gnome51-pill-chip",
        ] {
            assert!(
                GNOME51_CSS.contains(class),
                "missing expected GNOME 51 CSS class {class}"
            );
        }
    }

    #[test]
    fn companion_window_size_preserves_workarea_height_and_minimum_bounds() {
        let laptop_work = MonitorWorkArea {
            x: 0,
            y: 40,
            width: 1920,
            height: 1078,
        };
        let (w, h) = compute_companion_window_size(laptop_work, DEFAULT_IPHONE_ASPECT_RATIO);
        assert_eq!(h, 1078);
        assert!(w >= IDEAL_MIN_WINDOW_WIDTH);
        assert!(w <= 480);

        let (land_w, land_h) = compute_companion_window_size_for_stage(
            laptop_work,
            19.5 / 9.0,
            DEFAULT_VERTICAL_CHROME,
            HORIZONTAL_STAGE_MARGINS,
            true,
        );
        assert!(land_w <= laptop_work.width);
        assert!(land_h <= laptop_work.height);
        assert!(land_w > land_h);

        let tiny = MonitorWorkArea {
            x: 0,
            y: 32,
            width: 800,
            height: 500,
        };
        let (tw, th) = compute_companion_window_size(tiny, DEFAULT_IPHONE_ASPECT_RATIO);
        let (min_w, min_h) = compute_dynamic_min_size(Some(tiny));
        assert!(tw >= min_w);
        assert_eq!(th, 500);
        assert!(min_h <= 500);

        let hd = MonitorWorkArea {
            x: 0,
            y: 36,
            width: 1366,
            height: 684,
        };
        let (hw, hh) = compute_companion_window_size(hd, DEFAULT_IPHONE_ASPECT_RATIO);
        assert_eq!(hh, 684);
        assert!(hw >= 400 && hw <= 440);
    }
}
