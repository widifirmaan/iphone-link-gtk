use std::cell::Cell;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use gtk::gdk;
use gtk::prelude::*;
use iphone_link_apple::hid;
use iphone_link_video::video_hwnd::{StageKeyEvent, StagePointerEvent};

use crate::native_input::{
    GlobalShortcutAction, NativeInputConfig, NativeInputRouter, resolve_global_shortcut,
};

#[derive(Clone, Copy, Debug, Default)]
pub struct FrameGeometry {
    pub width: u32,
    pub height: u32,
    pub rotation_deg: u32,
    pub crop_top: u32,
    pub crop_bottom: u32,
    pub crop_left: u32,
    pub crop_right: u32,
    pub fit_mode_fill: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiShortcutCommand {
    ToggleFullscreen,
    ToggleKeyboard,
    PastePcText,
    SmartPaste,
    IphoneCopied,
    CopyOcr,
    GrabLink,
    ClearCache,
    LockScreen,
    ToggleLandscape,
    ToggleStealth,
    WakeUnlock,
    ToggleMute,
    SwipeBack,
}

/// Maps widget pointer `(x, y)` inside `gtk::Picture` to iOS HID portrait coordinates `(0..=65535, 0..=65535)`,
/// accounting for `ContentFit::Contain` / `Cover` letterboxing, decoded frame aspect, rotation, and 4-edge crop.
pub fn map_widget_point_to_ios_hid(
    x: f64,
    y: f64,
    widget_w: i32,
    widget_h: i32,
    geom: FrameGeometry,
) -> Option<(u16, u16)> {
    if widget_w <= 0 || widget_h <= 0 || x < 0.0 || y < 0.0 {
        return None;
    }
    let ww = f64::from(widget_w);
    let wh = f64::from(widget_h);
    if x >= ww || y >= wh {
        return None;
    }
    map_widget_point_to_ios_hid_clamped(x, y, widget_w, widget_h, geom)
}

/// Same mapping as `map_widget_point_to_ios_hid`, but clamps out-of-bounds pointer coordinates
/// to the widget edges so drags/releases near a border never snap back to center `(32768, 32768)`.
pub fn map_widget_point_to_ios_hid_clamped(
    x: f64,
    y: f64,
    widget_w: i32,
    widget_h: i32,
    geom: FrameGeometry,
) -> Option<(u16, u16)> {
    if widget_w <= 0 || widget_h <= 0 {
        return None;
    }
    let ww = f64::from(widget_w);
    let wh = f64::from(widget_h);
    let x = x.clamp(0.0, (ww - 1e-6).max(0.0));
    let y = y.clamp(0.0, (wh - 1e-6).max(0.0));

    let (raw_w, raw_h) = if geom.width > 0 && geom.height > 0 {
        (f64::from(geom.width), f64::from(geom.height))
    } else {
        (1170.0, 2532.0)
    };
    let eff_w = raw_w;
    let eff_h = raw_h;

    let (render_x, render_y, render_w, render_h) = if geom.fit_mode_fill {
        let scale = (ww / eff_w).max(wh / eff_h);
        let rw = eff_w * scale;
        let rh = eff_h * scale;
        ((ww - rw) * 0.5, (wh - rh) * 0.5, rw, rh)
    } else {
        let scale = (ww / eff_w).min(wh / eff_h);
        let rw = eff_w * scale;
        let rh = eff_h * scale;
        ((ww - rw) * 0.5, (wh - rh) * 0.5, rw, rh)
    };

    if render_w <= 1.0 || render_h <= 1.0 {
        return None;
    }
    let nx = ((x - render_x) / render_w).clamp(0.0, 1.0);
    let ny = ((y - render_y) / render_h).clamp(0.0, 1.0);

    // Account for 4-edge crop (each crop unit corresponds to 0.5% margin, matching D3D11 presenter crop).
    let left_frac = (f64::from(geom.crop_left.min(24)) * 0.005).clamp(0.0, 0.24);
    let right_frac = (f64::from(geom.crop_right.min(24)) * 0.005).clamp(0.0, 0.24);
    let top_frac = (f64::from(geom.crop_top.min(24)) * 0.005).clamp(0.0, 0.24);
    let bottom_frac = (f64::from(geom.crop_bottom.min(24)) * 0.005).clamp(0.0, 0.24);

    let span_x = (1.0 - left_frac - right_frac).max(0.1);
    let span_y = (1.0 - top_frac - bottom_frac).max(0.1);
    let uncropped_x = (left_frac + nx * span_x).clamp(0.0, 1.0);
    let uncropped_y = (top_frac + ny * span_y).clamp(0.0, 1.0);

    Some(crate::native_input::stage_norm_to_ios_hid(
        uncropped_x,
        uncropped_y,
        geom.rotation_deg,
    ))
}

pub fn scale_scroll_delta(v: f64, is_smooth: bool, accum: &mut f64) -> i32 {
    if !v.is_finite() || v == 0.0 {
        return 0;
    }
    if !is_smooth {
        *accum = 0.0;
        return (v * 120.0).clamp(-480.0, 480.0).round() as i32;
    }
    // Precision touchpad / surface pixel deltas on Wayland/X11: linear sub-detent scaling without discontinuities.
    if *accum != 0.0 && v.signum() != accum.signum() {
        *accum = 0.0;
    }
    *accum += v * 4.5;
    let clamped = accum.clamp(-360.0, 360.0);
    let out = clamped.trunc() as i32;
    *accum = clamped - f64::from(out);
    out
}

pub fn gdk_key_to_vk(key: gdk::Key) -> Option<u16> {
    // Only return non-printable control/navigation VKs here (space ' ' goes via StageKeyEvent::Char).
    match key {
        gdk::Key::Return | gdk::Key::KP_Enter => Some(0x0D),
        gdk::Key::Escape => Some(0x1B),
        gdk::Key::BackSpace => Some(0x08),
        gdk::Key::Tab => Some(0x09),
        gdk::Key::Left | gdk::Key::KP_Left => Some(0x25),
        gdk::Key::Up | gdk::Key::KP_Up => Some(0x26),
        gdk::Key::Right | gdk::Key::KP_Right => Some(0x27),
        gdk::Key::Down | gdk::Key::KP_Down => Some(0x28),
        gdk::Key::Home | gdk::Key::KP_Home => Some(0x24),
        gdk::Key::Page_Up | gdk::Key::KP_Page_Up => Some(0x21),
        gdk::Key::Delete | gdk::Key::KP_Delete => Some(0x2E),
        gdk::Key::End | gdk::Key::KP_End => Some(0x23),
        gdk::Key::Page_Down | gdk::Key::KP_Page_Down => Some(0x22),
        _ => None,
    }
}

pub fn gdk_shortcut_vk(key: gdk::Key) -> Option<u16> {
    if let Some(vk) = gdk_key_to_vk(key) {
        return Some(vk);
    }
    let ch = key.to_unicode()?;
    let upper = ch.to_ascii_uppercase();
    if upper.is_ascii_alphanumeric() {
        Some(u16::from(upper as u8))
    } else {
        None
    }
}

pub fn resolve_gtk_shortcut(key: gdk::Key, state: gdk::ModifierType) -> Option<GlobalShortcutAction> {
    let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
    let alt = state.contains(gdk::ModifierType::ALT_MASK);
    let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
    if !ctrl && !alt {
        return None;
    }
    let vk = gdk_shortcut_vk(key)?;
    if ctrl && !alt && shift && vk == 0x56 {
        return Some(GlobalShortcutAction::PastePcText);
    }
    resolve_global_shortcut(vk, ctrl, alt, shift)
}

pub fn create_input_router(
    ui_shortcut_tx: Sender<UiShortcutCommand>,
    initial_cfg: NativeInputConfig,
) -> Arc<NativeInputRouter> {
    let (shortcut_tx, shortcut_rx) = std::sync::mpsc::channel::<GlobalShortcutAction>();
    std::thread::Builder::new()
        .name("iphone-gnome-shortcut-router".to_string())
        .spawn(move || {
            while let Ok(action) = shortcut_rx.recv() {
                match action {
                    GlobalShortcutAction::IosCmd(cmd) => {
                        if let Some(steps) = hid::generate_ios_shortcut_steps(cmd) {
                            let _ = hid::dispatch_physical_key_steps_nonblocking(&steps);
                        }
                    }
                    GlobalShortcutAction::ToggleKeyboard => {
                        let _ = ui_shortcut_tx.send(UiShortcutCommand::ToggleKeyboard);
                        crate::wake_bg_ui_pumps();
                    }
                    GlobalShortcutAction::PastePcText => {
                        let _ = ui_shortcut_tx.send(UiShortcutCommand::PastePcText);
                        crate::wake_bg_ui_pumps();
                    }
                    GlobalShortcutAction::CopyOcr => {
                        let _ = ui_shortcut_tx.send(UiShortcutCommand::CopyOcr);
                        crate::wake_bg_ui_pumps();
                    }
                    GlobalShortcutAction::GrabLink => {
                        let _ = ui_shortcut_tx.send(UiShortcutCommand::GrabLink);
                        crate::wake_bg_ui_pumps();
                    }
                    GlobalShortcutAction::ClearCache => {
                        let _ = ui_shortcut_tx.send(UiShortcutCommand::ClearCache);
                        crate::wake_bg_ui_pumps();
                    }
                    GlobalShortcutAction::LockScreen => {
                        let _ = ui_shortcut_tx.send(UiShortcutCommand::LockScreen);
                        crate::wake_bg_ui_pumps();
                    }
                    GlobalShortcutAction::ToggleLandscape => {
                        let _ = ui_shortcut_tx.send(UiShortcutCommand::ToggleLandscape);
                        crate::wake_bg_ui_pumps();
                    }
                    GlobalShortcutAction::ToggleStealth => {
                        let _ = ui_shortcut_tx.send(UiShortcutCommand::ToggleStealth);
                        crate::wake_bg_ui_pumps();
                    }
                    GlobalShortcutAction::WakeUnlock => {
                        let _ = ui_shortcut_tx.send(UiShortcutCommand::WakeUnlock);
                        crate::wake_bg_ui_pumps();
                    }
                    GlobalShortcutAction::ToggleMute => {
                        let _ = ui_shortcut_tx.send(UiShortcutCommand::ToggleMute);
                        crate::wake_bg_ui_pumps();
                    }
                    GlobalShortcutAction::SwipeBack => {
                        let _ = ui_shortcut_tx.send(UiShortcutCommand::SwipeBack);
                        crate::wake_bg_ui_pumps();
                    }
                }
            }
        })
        .ok();
    let router = Arc::new(NativeInputRouter::new(shortcut_tx));
    router.update_config(|cfg| *cfg = initial_cfg);
    router
}

pub fn attach_preview_input(
    picture: &gtk::Picture,
    geometry: Arc<Mutex<FrameGeometry>>,
    router: Arc<NativeInputRouter>,
    mirror_active: Rc<Cell<bool>>,
    status_label: gtk::Label,
) {
    picture.set_focusable(true);

    // 1. Touch / Drag gesture
    let drag = gtk::GestureDrag::new();
    let drag_start = Rc::new(Cell::new((0.0_f64, 0.0_f64)));
    let drag_last_hid = Rc::new(Cell::new((32768u16, 32768u16)));
    drag.connect_drag_begin({
        let pic = picture.clone();
        let start = drag_start.clone();
        let last_hid = drag_last_hid.clone();
        let geom = geometry.clone();
        let router = router.clone();
        let status = status_label.clone();
        move |_, x, y| {
            pic.grab_focus();
            start.set((x, y));
            let g = geom.lock().map(|v| *v).unwrap_or_default();
            if let Some((hx, hy)) = map_widget_point_to_ios_hid(x, y, pic.width(), pic.height(), g) {
                last_hid.set((hx, hy));
                router.handle_pointer_event(StagePointerEvent::Down { hid_x: hx, hid_y: hy });
                if !iphone_link_apple::physical_stream::is_physical_hid_active() {
                    status.set_label("HID touch unavailable for this session.");
                }
            }
        }
    });
    drag.connect_drag_update({
        let pic = picture.clone();
        let start = drag_start.clone();
        let last_hid = drag_last_hid.clone();
        let geom = geometry.clone();
        let router = router.clone();
        move |_, dx, dy| {
            let (sx, sy) = start.get();
            let g = geom.lock().map(|v| *v).unwrap_or_default();
            if let Some((hx, hy)) =
                map_widget_point_to_ios_hid_clamped(sx + dx, sy + dy, pic.width(), pic.height(), g)
            {
                last_hid.set((hx, hy));
                router.handle_pointer_event(StagePointerEvent::Move { hid_x: hx, hid_y: hy });
            }
        }
    });
    drag.connect_drag_end({
        let pic = picture.clone();
        let start = drag_start.clone();
        let last_hid = drag_last_hid.clone();
        let geom = geometry.clone();
        let router = router.clone();
        move |_, dx, dy| {
            let (sx, sy) = start.get();
            let g = geom.lock().map(|v| *v).unwrap_or_default();
            let (hx, hy) =
                map_widget_point_to_ios_hid_clamped(sx + dx, sy + dy, pic.width(), pic.height(), g)
                    .unwrap_or_else(|| last_hid.get());
            last_hid.set((hx, hy));
            router.handle_pointer_event(StagePointerEvent::Up { hid_x: hx, hid_y: hy });
        }
    });
    picture.add_controller(drag);

    // 2. Pointer hover tracking + 120 Hz Scroll & Ctrl+Wheel Pinch Zoom
    let last_hover = Rc::new(Cell::new((0.0_f64, 0.0_f64)));
    let motion = gtk::EventControllerMotion::new();
    motion.connect_motion({
        let hover = last_hover.clone();
        move |_, x, y| {
            hover.set((x, y));
        }
    });
    picture.add_controller(motion);

    let scroll_accum_x = Rc::new(Cell::new(0.0_f64));
    let scroll_accum_y = Rc::new(Cell::new(0.0_f64));
    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
    scroll.connect_scroll({
        let pic = picture.clone();
        let hover = last_hover.clone();
        let geom = geometry.clone();
        let router = router.clone();
        let active = mirror_active.clone();
        let acc_x = scroll_accum_x.clone();
        let acc_y = scroll_accum_y.clone();
        move |ctrl, dx, dy| {
            if !active.get() {
                return gtk::glib::Propagation::Proceed;
            }
            let (px, py) = hover.get();
            let (px, py) = if px <= 0.0 && py <= 0.0 {
                (f64::from(pic.width()) * 0.5, f64::from(pic.height()) * 0.5)
            } else {
                (px, py)
            };
            let g = geom.lock().map(|v| *v).unwrap_or_default();
            let Some((hx, hy)) =
                map_widget_point_to_ios_hid_clamped(px, py, pic.width(), pic.height(), g)
            else {
                return gtk::glib::Propagation::Proceed;
            };
            let mods = ctrl.current_event_state();
            let ctrl_down = mods.contains(gdk::ModifierType::CONTROL_MASK);
            let is_smooth = ctrl
                .current_event()
                .and_then(|ev| ev.downcast::<gdk::ScrollEvent>().ok())
                .is_none_or(|se| se.direction() == gdk::ScrollDirection::Smooth);
            let mut ax = acc_x.get();
            let mut ay = acc_y.get();
            let delta_y = scale_scroll_delta(-dy, is_smooth, &mut ay);
            let delta_x = scale_scroll_delta(dx, is_smooth, &mut ax);
            acc_x.set(ax);
            acc_y.set(ay);
            if delta_y != 0 || delta_x != 0 {
                router.handle_pointer_event(StagePointerEvent::Wheel {
                    hid_x: hx,
                    hid_y: hy,
                    delta_y,
                    delta_x,
                    ctrl: ctrl_down,
                });
            }
            gtk::glib::Propagation::Stop
        }
    });
    scroll.connect_scroll_end({
        let acc_x = scroll_accum_x.clone();
        let acc_y = scroll_accum_y.clone();
        move |_| {
            acc_x.set(0.0);
            acc_y.set(0.0);
        }
    });
    picture.add_controller(scroll);

    // 3. Two-finger touchpad / touchscreen pinch-to-zoom
    let zoom = gtk::GestureZoom::new();
    let zoom_last_scale = Rc::new(Cell::new(1.0_f64));
    zoom.connect_begin({
        let last = zoom_last_scale.clone();
        move |_, _| last.set(1.0)
    });
    zoom.connect_scale_changed({
        let pic = picture.clone();
        let hover = last_hover.clone();
        let geom = geometry.clone();
        let router = router.clone();
        let active = mirror_active.clone();
        let last = zoom_last_scale.clone();
        move |_, scale| {
            if !active.get() {
                return;
            }
            let prev = last.get().max(0.1);
            let ratio = scale / prev;
            if (0.88..=1.14).contains(&ratio) {
                return;
            }
            last.set(scale);
            let (px, py) = hover.get();
            let (px, py) = if px <= 0.0 && py <= 0.0 {
                (f64::from(pic.width()) * 0.5, f64::from(pic.height()) * 0.5)
            } else {
                (px, py)
            };
            let g = geom.lock().map(|v| *v).unwrap_or_default();
            if let Some((hx, hy)) =
                map_widget_point_to_ios_hid_clamped(px, py, pic.width(), pic.height(), g)
            {
                router.handle_pointer_event(StagePointerEvent::Wheel {
                    hid_x: hx,
                    hid_y: hy,
                    delta_y: if ratio > 1.0 { 120 } else { -120 },
                    delta_x: 0,
                    ctrl: true,
                });
            }
        }
    });
    picture.add_controller(zoom);
}

pub fn attach_window_keyboard(
    window: &adw::ApplicationWindow,
    router: Arc<NativeInputRouter>,
    ui_shortcut_tx: Sender<UiShortcutCommand>,
    mirror_active: Rc<Cell<bool>>,
    is_text_input_focused: Rc<dyn Fn() -> bool>,
    cross_platform_shortcuts: Rc<Cell<bool>>,
    paste_pc_clipboard: Rc<Cell<bool>>,
) {
    let key_ctrl = gtk::EventControllerKey::new();
    key_ctrl.set_propagation_phase(gtk::PropagationPhase::Capture);
    let tx_press = ui_shortcut_tx.clone();
    let router_press = router.clone();
    let suppressed_shortcut_vk = Rc::new(Cell::new(None::<u16>));
    let sup_press = suppressed_shortcut_vk.clone();
    key_ctrl.connect_key_pressed(move |_, key, _keycode, state| {
        if key == gdk::Key::F11 {
            if sup_press.get() == Some(0x7A) {
                return gtk::glib::Propagation::Stop;
            }
            sup_press.set(Some(0x7A));
            let _ = tx_press.send(UiShortcutCommand::ToggleFullscreen);
            return gtk::glib::Propagation::Stop;
        }
        if is_text_input_focused() {
            return gtk::glib::Propagation::Proceed;
        }
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let alt = state.contains(gdk::ModifierType::ALT_MASK);
        if ctrl || alt {
            if let Some(action) = resolve_gtk_shortcut(key, state) {
                let is_ios_cmd = matches!(action, GlobalShortcutAction::IosCmd(_));
                if is_ios_cmd && !cross_platform_shortcuts.get() {
                    return gtk::glib::Propagation::Proceed;
                }
                if let Some(vk) = gdk_shortcut_vk(key) {
                    if sup_press.get() == Some(vk) {
                        return gtk::glib::Propagation::Stop;
                    }
                    sup_press.set(Some(vk));
                }
                if matches!(action, GlobalShortcutAction::IosCmd("copy")) && mirror_active.get() {
                    let _ = tx_press.send(UiShortcutCommand::IphoneCopied);
                }
                if matches!(action, GlobalShortcutAction::IosCmd("paste"))
                    && paste_pc_clipboard.get()
                    && mirror_active.get()
                {
                    let _ = tx_press.send(UiShortcutCommand::SmartPaste);
                    return gtk::glib::Propagation::Stop;
                }
                router_press.emit_shortcut(action);
                return gtk::glib::Propagation::Stop;
            }
        }
        if !mirror_active.get() || ctrl || alt {
            return gtk::glib::Propagation::Proceed;
        }
        if let Some(vk) = gdk_key_to_vk(key) {
            router_press.handle_key_event(StageKeyEvent::KeyDown {
                vk,
                ctrl: false,
                alt: false,
                shift: state.contains(gdk::ModifierType::SHIFT_MASK),
                repeat: false,
            });
            return gtk::glib::Propagation::Stop;
        }
        if let Some(ch) = key.to_unicode() {
            if !ch.is_control() {
                router_press.handle_key_event(StageKeyEvent::Char {
                    ch,
                    ctrl: false,
                    alt: false,
                });
                return gtk::glib::Propagation::Stop;
            }
        }
        gtk::glib::Propagation::Proceed
    });
    key_ctrl.connect_key_released(move |_, key, _keycode, state| {
        if key == gdk::Key::F11 && suppressed_shortcut_vk.get() == Some(0x7A) {
            suppressed_shortcut_vk.set(None);
        }
        if let Some(vk) = gdk_shortcut_vk(key) {
            if suppressed_shortcut_vk.get() == Some(vk) {
                suppressed_shortcut_vk.set(None);
            }
            router.handle_key_event(StageKeyEvent::KeyUp {
                vk,
                ctrl: state.contains(gdk::ModifierType::CONTROL_MASK),
                alt: state.contains(gdk::ModifierType::ALT_MASK),
                shift: state.contains(gdk::ModifierType::SHIFT_MASK),
            });
        }
    });
    window.add_controller(key_ctrl);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_letterboxed_preview_center_to_ios_center() {
        let geom = FrameGeometry {
            width: 1000,
            height: 2000,
            rotation_deg: 0,
            ..Default::default()
        };
        let (hx, hy) = map_widget_point_to_ios_hid(400.0, 200.0, 800, 400, geom).unwrap();
        assert!((i32::from(hx) - 32768).abs() <= 2);
        assert!((i32::from(hy) - 32768).abs() <= 2);
    }

    #[test]
    fn resolves_cross_platform_and_alt_shortcuts() {
        assert_eq!(
            resolve_gtk_shortcut(gdk::Key::c, gdk::ModifierType::CONTROL_MASK),
            Some(GlobalShortcutAction::IosCmd("copy"))
        );
        assert_eq!(
            resolve_gtk_shortcut(gdk::Key::h, gdk::ModifierType::ALT_MASK),
            Some(GlobalShortcutAction::ToggleLandscape)
        );
        assert_eq!(
            resolve_gtk_shortcut(gdk::Key::Left, gdk::ModifierType::ALT_MASK),
            Some(GlobalShortcutAction::SwipeBack)
        );
        assert_eq!(
            resolve_gtk_shortcut(
                gdk::Key::V,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            ),
            Some(GlobalShortcutAction::PastePcText)
        );
        assert_eq!(gdk_key_to_vk(gdk::Key::space), None);
        assert_eq!(gdk_shortcut_vk(gdk::Key::a), Some(0x41));
    }

    #[test]
    fn clamps_edge_drags_and_scales_surface_scroll_without_cliffs() {
        let geom = FrameGeometry {
            width: 1000,
            height: 2000,
            rotation_deg: 0,
            ..Default::default()
        };
        assert!(map_widget_point_to_ios_hid(-10.0, 500.0, 800, 400, geom).is_none());
        let (hx, _) = map_widget_point_to_ios_hid_clamped(-10.0, 200.0, 800, 400, geom).unwrap();
        assert_eq!(hx, 0);

        let mut acc = 0.0;
        let wheel = scale_scroll_delta(-1.0, false, &mut acc);
        assert_eq!(wheel, -120);

        let mut s_acc = 0.0;
        let d1 = scale_scroll_delta(2.0, true, &mut s_acc);
        let d2 = scale_scroll_delta(2.6, true, &mut s_acc);
        assert!(d1 > 0 && d1 < 20, "smooth touchpad 2.0px delta was {d1}");
        assert!(d2 >= d1, "2.6px delta {d2} should remain proportional above 2.0px delta {d1}");
    }
}
