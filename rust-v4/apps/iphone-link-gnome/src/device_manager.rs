use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;

use crate::diagnostics::{self, HostDependencyReport};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WizardDeviceInfo {
    pub udid: String,
    pub name: String,
    pub model: String,
    pub ios_version: String,
    pub connection: &'static str,
    pub paired: bool,
    pub wifi_ip: Option<String>,
    pub wifi_paired: bool,
    pub wifi_reachable: bool,
}

#[derive(Clone, Default)]
pub struct DeviceWizardHub {
    devices: Rc<RefCell<Vec<WizardDeviceInfo>>>,
    wifi_outcome: Rc<RefCell<Option<(bool, String)>>>,
    deps_outcome: Rc<RefCell<Option<(bool, String)>>>,
    listeners: Rc<RefCell<Vec<(u64, Rc<dyn Fn(&[WizardDeviceInfo], Option<&(bool, String)>)>)>>>,
    deps_listeners: Rc<RefCell<Vec<(u64, Rc<dyn Fn(Option<&(bool, String)>)>)>>>,
    next_id: Rc<Cell<u64>>,
}

impl DeviceWizardHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update_devices(&self, next: Vec<WizardDeviceInfo>) {
        *self.devices.borrow_mut() = next;
        self.notify_all();
    }

    pub fn clear_wifi_setup_result(&self) {
        *self.wifi_outcome.borrow_mut() = None;
    }

    pub fn notify_wifi_setup_result(&self, ok: bool, msg: String) {
        *self.wifi_outcome.borrow_mut() = Some((ok, msg));
        self.notify_all();
    }

    pub fn clear_deps_install_result(&self) {
        *self.deps_outcome.borrow_mut() = None;
    }

    pub fn notify_deps_install_result(&self, ok: bool, msg: String) {
        *self.deps_outcome.borrow_mut() = Some((ok, msg));
        let outcome = self.deps_outcome.borrow().clone();
        let active: Vec<_> = self
            .deps_listeners
            .borrow()
            .iter()
            .map(|(_, cb)| cb.clone())
            .collect();
        for cb in active {
            cb(outcome.as_ref());
        }
    }

    fn notify_all(&self) {
        let current = self.devices.borrow().clone();
        let outcome = self.wifi_outcome.borrow().clone();
        let active_listeners: Vec<_> = self
            .listeners
            .borrow()
            .iter()
            .map(|(_, cb)| cb.clone())
            .collect();
        for cb in active_listeners {
            cb(&current, outcome.as_ref());
        }
    }

    pub fn snapshot(&self) -> (Vec<WizardDeviceInfo>, Option<(bool, String)>) {
        (self.devices.borrow().clone(), self.wifi_outcome.borrow().clone())
    }

    pub fn subscribe(
        &self,
        cb: Rc<dyn Fn(&[WizardDeviceInfo], Option<&(bool, String)>)>,
    ) -> u64 {
        let id = self.next_id.get().wrapping_add(1);
        self.next_id.set(id);
        self.listeners.borrow_mut().push((id, cb));
        id
    }

    pub fn subscribe_deps(
        &self,
        cb: Rc<dyn Fn(Option<&(bool, String)>)>,
    ) -> u64 {
        let id = self.next_id.get().wrapping_add(1);
        self.next_id.set(id);
        self.deps_listeners.borrow_mut().push((id, cb));
        id
    }

    pub fn unsubscribe(&self, id: u64) {
        self.listeners.borrow_mut().retain(|(entry_id, _)| *entry_id != id);
        self.deps_listeners.borrow_mut().retain(|(entry_id, _)| *entry_id != id);
    }
}

#[inline]
pub fn tr<'a>(en: bool, en_text: &'a str, id_text: &'a str) -> &'a str {
    if en {
        en_text
    } else {
        id_text
    }
}

pub fn confirm_forget_device(
    parent: &adw::ApplicationWindow,
    device: &WizardDeviceInfo,
    en: bool,
    on_confirm: Rc<dyn Fn(String)>,
) {
    let label = if device.name.trim().is_empty() {
        device.udid.chars().take(8).collect::<String>()
    } else {
        device.name.clone()
    };
    let short_udid: String = device.udid.chars().take(8).collect();
    let heading = if en {
        format!("Forget \"{label}\"?")
    } else {
        format!("Hapus \"{label}\"?")
    };
    let body = if en {
        format!(
            "Removes saved Wi-Fi RemotePairing credentials and cached state for {label} ({short_udid}). It will be hidden from wireless discovery until paired again via USB.\n\nIf this iPhone is currently plugged in over USB, iOS Trust remains managed directly on the iPhone."
        )
    } else {
        format!(
            "Menghapus kredensial Wi-Fi RemotePairing dan cache tersimpan untuk {label} ({short_udid}). Perangkat ini akan disembunyikan dari daftar nirkabel hingga dipasangkan lagi via USB.\n\nJika iPhone masih tercolok lewat USB, status Trust tetap diatur langsung di iPhone."
        )
    };

    let dialog = adw::Window::builder()
        .transient_for(parent)
        .modal(true)
        .default_width(400)
        .resizable(false)
        .title(&heading)
        .build();

    let card = gtk::Box::new(gtk::Orientation::Vertical, 14);
    card.set_margin_top(22);
    card.set_margin_bottom(20);
    card.set_margin_start(24);
    card.set_margin_end(24);

    let icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
    icon.set_pixel_size(34);
    icon.add_css_class("warning");
    icon.set_halign(gtk::Align::Center);

    let title_lbl = gtk::Label::new(Some(&heading));
    title_lbl.add_css_class("title-3");
    title_lbl.set_wrap(true);
    title_lbl.set_justify(gtk::Justification::Center);
    title_lbl.set_halign(gtk::Align::Center);

    let body_lbl = gtk::Label::new(Some(&body));
    body_lbl.add_css_class("dim-label");
    body_lbl.set_wrap(true);
    body_lbl.set_max_width_chars(42);
    body_lbl.set_justify(gtk::Justification::Center);
    body_lbl.set_halign(gtk::Align::Center);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    actions.set_homogeneous(true);
    actions.set_margin_top(6);

    let cancel_btn = gtk::Button::with_label(tr(en, "Cancel", "Batal"));
    cancel_btn.set_height_request(36);
    let forget_btn = gtk::Button::with_label(tr(en, "Forget Device", "Hapus Perangkat"));
    forget_btn.add_css_class("destructive-action");
    forget_btn.set_height_request(36);

    actions.append(&cancel_btn);
    actions.append(&forget_btn);

    card.append(&icon);
    card.append(&title_lbl);
    card.append(&body_lbl);
    card.append(&actions);
    dialog.set_content(Some(&card));

    cancel_btn.connect_clicked({
        let d = dialog.clone();
        move |_| d.close()
    });
    let udid = device.udid.clone();
    forget_btn.connect_clicked({
        let d = dialog.clone();
        move |_| {
            d.close();
            on_confirm(udid.clone());
        }
    });
    let esc = gtk::EventControllerKey::new();
    esc.connect_key_pressed({
        let d = dialog.clone();
        move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                d.close();
                return gtk::glib::Propagation::Stop;
            }
            gtk::glib::Propagation::Proceed
        }
    });
    dialog.add_controller(esc);
    dialog.present();
}

#[derive(Clone)]
pub struct WizardActions {
    pub on_install_deps: Rc<dyn Fn(String)>,
    pub on_refresh: Rc<dyn Fn()>,
    pub on_setup_wifi: Rc<dyn Fn(String)>,
    pub on_start_mirror: Rc<dyn Fn(String, bool, Option<String>)>,
}

pub fn open_add_device_wizard(
    parent: &adw::ApplicationWindow,
    hub: &DeviceWizardHub,
    en: bool,
    actions: WizardActions,
) {
    let win = adw::Window::builder()
        .transient_for(parent)
        .modal(true)
        .default_width(470)
        .default_height(530)
        .resizable(false)
        .title(tr(en, "Add iPhone", "Tambah iPhone"))
        .build();

    let header_title = adw::WindowTitle::new(
        tr(en, "Add iPhone", "Tambah iPhone"),
        tr(
            en,
            "Step 1 of 4 · System Dependencies",
            "Langkah 1 dari 4 · Dependensi Sistem",
        ),
    );
    let back_btn = gtk::Button::from_icon_name("go-previous-symbolic");
    back_btn.set_tooltip_text(Some(tr(en, "Previous step", "Langkah sebelumnya")));
    back_btn.set_visible(false);

    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&header_title));
    header.pack_start(&back_btn);

    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::SlideLeftRight);
    stack.set_transition_duration(180);
    stack.set_vexpand(true);

    // Step 1: Host System Dependencies
    let deps_page = gtk::Box::new(gtk::Orientation::Vertical, 12);
    deps_page.set_margin_top(14);
    deps_page.set_margin_bottom(16);
    deps_page.set_margin_start(18);
    deps_page.set_margin_end(18);

    let deps_group = adw::PreferencesGroup::builder()
        .title(gtk::glib::markup_escape_text(tr(
            en,
            "1. Check Required System Dependencies",
            "1. Periksa Dependensi Sistem",
        )))
        .description(gtk::glib::markup_escape_text(tr(
            en,
            "Required items must be ready before connecting your iPhone.",
            "Komponen wajib harus siap terlebih dahulu sebelum mencolokkan iPhone.",
        )))
        .build();

    let mut dep_row_widgets: Vec<(adw::ActionRow, gtk::Image)> = Vec::new();
    for _ in 0..4 {
        let row = adw::ActionRow::builder().title("Checking...").build();
        let icon = gtk::Image::from_icon_name("content-loading-symbolic");
        row.add_prefix(&icon);
        deps_group.add(&row);
        dep_row_widgets.push((row, icon));
    }

    let deps_feedback_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let deps_spinner = adw::Spinner::new();
    deps_spinner.set_visible(false);
    let deps_status_lbl = gtk::Label::new(None);
    deps_status_lbl.add_css_class("caption");
    deps_status_lbl.add_css_class("dim-label");
    deps_status_lbl.set_wrap(true);
    deps_status_lbl.set_xalign(0.0);
    deps_status_lbl.set_hexpand(true);
    deps_feedback_row.append(&deps_spinner);
    deps_feedback_row.append(&deps_status_lbl);

    let deps_spacer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    deps_spacer.set_vexpand(true);

    let deps_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    deps_actions.set_hexpand(true);
    let deps_install_btn =
        gtk::Button::with_label(tr(en, "Install All", "Pasang Semua"));
    deps_install_btn.set_tooltip_text(Some(tr(
        en,
        "Install all missing required and recommended system dependencies",
        "Pasang semua dependensi wajib dan disarankan yang belum terpasang",
    )));
    deps_install_btn.set_visible(false);
    let deps_actions_spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    deps_actions_spacer.set_hexpand(true);
    let deps_check_btn = gtk::Button::with_label(tr(en, "Check Again", "Periksa Ulang"));
    let deps_next_btn = gtk::Button::with_label(tr(en, "Continue", "Lanjutkan"));
    deps_next_btn.add_css_class("suggested-action");
    deps_next_btn.set_sensitive(false);
    deps_actions.append(&deps_install_btn);
    deps_actions.append(&deps_actions_spacer);
    deps_actions.append(&deps_check_btn);
    deps_actions.append(&deps_next_btn);

    deps_page.append(&deps_group);
    deps_page.append(&deps_feedback_row);
    deps_page.append(&deps_spacer);
    deps_page.append(&deps_actions);

    // Step 2: Connect USB & Trust
    let usb_page = gtk::Box::new(gtk::Orientation::Vertical, 14);
    usb_page.set_margin_top(16);
    usb_page.set_margin_bottom(16);
    usb_page.set_margin_start(18);
    usb_page.set_margin_end(18);

    let usb_guide = adw::PreferencesGroup::builder()
        .title(gtk::glib::markup_escape_text(tr(
            en,
            "2. Connect & Trust via USB",
            "2. Hubungkan & Trust via USB",
        )))
        .description(gtk::glib::markup_escape_text(tr(
            en,
            "First-time pairing requires a USB cable so iOS can exchange cryptographic keys safely.",
            "Pemasangan awal memerlukan kabel USB agar iOS dapat bertukar kunci secara aman.",
        )))
        .build();
    let step_a = adw::ActionRow::builder()
        .title(gtk::glib::markup_escape_text(tr(
            en,
            "Plug in USB cable",
            "Colokkan kabel USB",
        )))
        .subtitle(gtk::glib::markup_escape_text(tr(
            en,
            "Connect your iPhone directly to this PC and unlock its screen",
            "Sambungkan iPhone langsung ke PC dan buka kunci layarnya",
        )))
        .build();
    step_a.add_prefix(&gtk::Image::from_icon_name("drive-removable-media-symbolic"));
    let step_b = adw::ActionRow::builder()
        .title(gtk::glib::markup_escape_text(tr(
            en,
            "Approve Trust prompt",
            "Setujui dialog Trust",
        )))
        .subtitle(gtk::glib::markup_escape_text(tr(
            en,
            "Tap \"Trust This Computer\" on the iPhone and enter your passcode",
            "Ketuk \"Percayai Komputer Ini\" di iPhone lalu masukkan kode sandi",
        )))
        .build();
    step_b.add_prefix(&gtk::Image::from_icon_name("dialog-password-symbolic"));
    usb_guide.add(&step_a);
    usb_guide.add(&step_b);

    let usb_status_group = adw::PreferencesGroup::builder()
        .title(gtk::glib::markup_escape_text(tr(
            en,
            "Detection Status",
            "Status Deteksi",
        )))
        .build();
    let usb_status_row = adw::ActionRow::builder()
        .title(gtk::glib::markup_escape_text(tr(
            en,
            "Waiting for USB iPhone...",
            "Menunggu iPhone USB...",
        )))
        .subtitle(gtk::glib::markup_escape_text(tr(
            en,
            "Plug in your device and unlock it",
            "Sambungkan perangkat dan buka kuncinya",
        )))
        .build();
    let usb_status_icon = gtk::Image::from_icon_name("network-offline-symbolic");
    usb_status_row.add_prefix(&usb_status_icon);
    usb_status_group.add(&usb_status_row);

    let usb_spacer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    usb_spacer.set_vexpand(true);

    let usb_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    usb_actions.set_halign(gtk::Align::End);
    let usb_refresh_btn = gtk::Button::with_label(tr(en, "Check USB", "Periksa USB"));
    let usb_next_btn = gtk::Button::with_label(tr(en, "Continue", "Lanjutkan"));
    usb_next_btn.add_css_class("suggested-action");
    usb_next_btn.set_sensitive(false);
    usb_actions.append(&usb_refresh_btn);
    usb_actions.append(&usb_next_btn);

    usb_page.append(&usb_guide);
    usb_page.append(&usb_status_group);
    usb_page.append(&usb_spacer);
    usb_page.append(&usb_actions);

    // Step 3: Optional Wi-Fi RemotePairing
    let wifi_page = gtk::Box::new(gtk::Orientation::Vertical, 14);
    wifi_page.set_margin_top(16);
    wifi_page.set_margin_bottom(16);
    wifi_page.set_margin_start(18);
    wifi_page.set_margin_end(18);

    let wifi_group = adw::PreferencesGroup::builder()
        .title(gtk::glib::markup_escape_text(tr(
            en,
            "3. Enable Wireless Wi-Fi Mirroring",
            "3. Aktifkan Mirroring Wi-Fi Nirkabel",
        )))
        .description(gtk::glib::markup_escape_text(tr(
            en,
            "Save RemotePairing keys over USB so you can mirror wirelessly later on the same Wi-Fi network.",
            "Simpan kunci RemotePairing lewat USB agar nanti bisa mirror tanpa kabel di jaringan Wi-Fi yang sama.",
        )))
        .build();
    let wifi_status_row = adw::ActionRow::builder()
        .title(gtk::glib::markup_escape_text(tr(
            en,
            "Wi-Fi Pairing",
            "Pairing Wi-Fi",
        )))
        .subtitle(gtk::glib::markup_escape_text(tr(
            en,
            "Not configured yet",
            "Belum dikonfigurasi",
        )))
        .build();
    let wifi_status_icon = gtk::Image::from_icon_name("network-wireless-symbolic");
    wifi_status_row.add_prefix(&wifi_status_icon);
    let wifi_spinner = adw::Spinner::new();
    wifi_spinner.set_visible(false);
    wifi_status_row.add_suffix(&wifi_spinner);
    wifi_group.add(&wifi_status_row);

    let wifi_spacer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    wifi_spacer.set_vexpand(true);

    let wifi_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    wifi_actions.set_halign(gtk::Align::End);
    let wifi_pair_btn = gtk::Button::with_label(tr(en, "Pair Wi-Fi over USB", "Pasangkan Wi-Fi"));
    wifi_pair_btn.add_css_class("suggested-action");
    let wifi_skip_btn = gtk::Button::with_label(tr(en, "Skip", "Lewati"));
    wifi_actions.append(&wifi_pair_btn);
    wifi_actions.append(&wifi_skip_btn);

    wifi_page.append(&wifi_group);
    wifi_page.append(&wifi_spacer);
    wifi_page.append(&wifi_actions);

    // Step 4: Summary & Start
    let done_page = gtk::Box::new(gtk::Orientation::Vertical, 14);
    done_page.set_margin_top(16);
    done_page.set_margin_bottom(16);
    done_page.set_margin_start(18);
    done_page.set_margin_end(18);

    let done_status = adw::StatusPage::builder()
        .icon_name("emblem-ok-symbolic")
        .title(tr(en, "iPhone Ready", "iPhone Siap"))
        .description(tr(
            en,
            "Your device is configured and ready to mirror.",
            "Perangkat Anda sudah siap digunakan untuk mirroring.",
        ))
        .build();
    done_status.set_vexpand(true);

    let done_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    done_actions.set_halign(gtk::Align::End);
    let done_close_btn = gtk::Button::with_label(tr(en, "Done", "Selesai"));
    let done_start_btn = gtk::Button::with_label(tr(en, "Start Mirroring", "Mulai Mirror"));
    done_start_btn.add_css_class("suggested-action");
    done_actions.append(&done_close_btn);
    done_actions.append(&done_start_btn);

    done_page.append(&done_status);
    done_page.append(&done_actions);

    stack.add_named(&deps_page, Some("deps"));
    stack.add_named(&usb_page, Some("usb"));
    stack.add_named(&wifi_page, Some("wifi"));
    stack.add_named(&done_page, Some("done"));
    stack.set_visible_child_name("deps");

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&stack));
    win.set_content(Some(&toolbar));

    let current_dep_report: Rc<RefCell<HostDependencyReport>> =
        Rc::new(RefCell::new(diagnostics::probe_host_dependencies()));
    let deps_installing = Rc::new(Cell::new(false));

    let sync_deps_ui: Rc<dyn Fn(Option<&(bool, String)>)> = {
        let report_ref = current_dep_report.clone();
        let busy = deps_installing.clone();
        let rows = dep_row_widgets.clone();
        let install_btn = deps_install_btn.clone();
        let check_btn = deps_check_btn.clone();
        let next_btn = deps_next_btn.clone();
        let spin = deps_spinner.clone();
        let status_lbl = deps_status_lbl.clone();
        Rc::new(move |install_outcome: Option<&(bool, String)>| {
            let report = diagnostics::probe_host_dependencies();
            for (idx, (row, icon)) in rows.iter().enumerate() {
                if let Some(item) = report.items.get(idx) {
                    row.set_title(&gtk::glib::markup_escape_text(if en {
                        item.title_en
                    } else {
                        item.title_id
                    }));
                    row.set_subtitle(&gtk::glib::markup_escape_text(if en {
                        &item.detail_en
                    } else {
                        &item.detail_id
                    }));
                    icon.set_icon_name(Some(if item.ok {
                        "emblem-ok-symbolic"
                    } else if item.required {
                        "dialog-error-symbolic"
                    } else {
                        "dialog-warning-symbolic"
                    }));
                }
            }

            if let Some((ok, msg)) = install_outcome {
                busy.set(false);
                if *ok && report.all_required_ok {
                    status_lbl.set_label(tr(
                        en,
                        "Dependencies verified. Click Continue to plug in your iPhone.",
                        "Dependensi terverifikasi. Klik Lanjutkan untuk mencolokkan iPhone.",
                    ));
                } else {
                    status_lbl.set_label(msg);
                }
            } else if busy.get() {
                status_lbl.set_label(tr(
                    en,
                    "Installing missing system dependencies...",
                    "Memasang dependensi sistem yang kurang...",
                ));
            } else if report.all_required_ok {
                status_lbl.set_label(if report.all_ok {
                    tr(
                        en,
                        "All required and recommended dependencies are installed.",
                        "Semua dependensi wajib dan disarankan sudah lengkap.",
                    )
                } else {
                    tr(
                        en,
                        "Required dependencies ready (optional items can still be installed).",
                        "Dependensi wajib siap (komponen tambahan masih bisa dipasang).",
                    )
                });
            } else {
                status_lbl.set_label(tr(
                    en,
                    "Required dependencies missing. Click Install All first.",
                    "Dependensi wajib belum lengkap. Klik Pasang Semua terlebih dahulu.",
                ));
            }

            spin.set_visible(busy.get());
            check_btn.set_sensitive(!busy.get());
            let can_install = !report.all_ok && report.install_script.is_some();
            install_btn.set_visible(can_install);
            install_btn.set_sensitive(!busy.get() && can_install);
            next_btn.set_sensitive(!busy.get() && report.all_required_ok);
            *report_ref.borrow_mut() = report;
        })
    };

    hub.clear_deps_install_result();
    let sync_deps_for_sub = {
        let sync = sync_deps_ui.clone();
        let busy_guard = deps_installing.clone();
        Rc::new(move |outcome: Option<&(bool, String)>| {
            if outcome.is_some() && !busy_guard.get() {
                return;
            }
            sync(outcome);
        })
    };
    sync_deps_ui(None);
    let deps_sub_id = hub.subscribe_deps(sync_deps_for_sub);

    let active_device: Rc<RefCell<Option<WizardDeviceInfo>>> = Rc::new(RefCell::new(None));
    let pairing_in_flight = Rc::new(Cell::new(false));

    hub.clear_wifi_setup_result();

    let sync_wizard_ui: Rc<dyn Fn(&[WizardDeviceInfo], Option<&(bool, String)>)> = {
        let active_dev = active_device.clone();
        let pairing_busy = pairing_in_flight.clone();
        let usb_row = usb_status_row.clone();
        let usb_icon = usb_status_icon.clone();
        let usb_next = usb_next_btn.clone();
        let wifi_row = wifi_status_row.clone();
        let wifi_icon = wifi_status_icon.clone();
        let wifi_spin = wifi_spinner.clone();
        let wifi_pair = wifi_pair_btn.clone();
        let wifi_skip = wifi_skip_btn.clone();
        let done_sp = done_status.clone();
        Rc::new(move |list: &[WizardDeviceInfo], wifi_outcome: Option<&(bool, String)>| {
            let chosen = list
                .iter()
                .find(|d| d.connection == "USB" && d.paired)
                .or_else(|| list.iter().find(|d| d.connection == "USB"))
                .or_else(|| list.iter().find(|d| d.paired))
                .cloned();
            *active_dev.borrow_mut() = chosen.clone();

            match &chosen {
                Some(dev) if dev.connection == "USB" && dev.paired => {
                    usb_icon.set_icon_name(Some("emblem-ok-symbolic"));
                    usb_row.set_title(&gtk::glib::markup_escape_text(&format!(
                        "{} ({})",
                        dev.name, dev.model
                    )));
                    usb_row.set_subtitle(tr(
                        en,
                        "USB paired and trusted",
                        "USB sudah terhubung dan dipercaya",
                    ));
                    usb_next.set_sensitive(true);
                }
                Some(dev) if dev.connection == "USB" && !dev.paired => {
                    usb_icon.set_icon_name(Some("dialog-warning-symbolic"));
                    usb_row.set_title(tr(
                        en,
                        "USB iPhone awaiting Trust",
                        "iPhone USB menunggu persetujuan Trust",
                    ));
                    let short: String = dev.udid.chars().take(8).collect();
                    usb_row.set_subtitle(&gtk::glib::markup_escape_text(&format!(
                        "{short} — {}",
                        tr(
                            en,
                            "Unlock iPhone and tap Trust This Computer",
                            "Buka kunci iPhone dan ketuk Percayai Komputer Ini"
                        )
                    )));
                    usb_next.set_sensitive(false);
                }
                Some(dev) => {
                    usb_icon.set_icon_name(Some("emblem-ok-symbolic"));
                    usb_row.set_title(&gtk::glib::markup_escape_text(&format!(
                        "{} ({})",
                        dev.name, dev.connection
                    )));
                    usb_row.set_subtitle(tr(
                        en,
                        "Paired device already available over Wi-Fi",
                        "Perangkat terpasang sudah tersedia lewat Wi-Fi",
                    ));
                    usb_next.set_sensitive(true);
                }
                None => {
                    usb_icon.set_icon_name(Some("network-offline-symbolic"));
                    usb_row.set_title(tr(en, "Waiting for USB iPhone...", "Menunggu iPhone USB..."));
                    usb_row.set_subtitle(tr(
                        en,
                        "Plug in your device and unlock it",
                        "Sambungkan perangkat dan buka kuncinya",
                    ));
                    usb_next.set_sensitive(false);
                }
            }

            if let Some(dev) = &chosen {
                if dev.wifi_paired {
                    pairing_busy.set(false);
                    wifi_spin.set_visible(false);
                    wifi_icon.set_icon_name(Some("emblem-ok-symbolic"));
                    wifi_row.set_title(&gtk::glib::markup_escape_text(tr(
                        en,
                        "Wi-Fi pairing saved",
                        "Pairing Wi-Fi tersimpan",
                    )));
                    let detail = match &dev.wifi_ip {
                        Some(ip) => format!("IP {ip}"),
                        None => tr(en, "Ready for wireless mirroring", "Siap untuk mirroring nirkabel")
                            .to_string(),
                    };
                    wifi_row.set_subtitle(&gtk::glib::markup_escape_text(&detail));
                    wifi_pair.set_label(tr(en, "Refresh Wi-Fi", "Perbarui Wi-Fi"));
                    wifi_pair.set_sensitive(dev.connection == "USB" && dev.paired);
                    wifi_pair.remove_css_class("suggested-action");
                    wifi_skip.set_label(tr(en, "Continue", "Lanjutkan"));
                    wifi_skip.add_css_class("suggested-action");
                } else if let Some((false, err_msg)) = wifi_outcome {
                    pairing_busy.set(false);
                    wifi_spin.set_visible(false);
                    wifi_icon.set_icon_name(Some("dialog-warning-symbolic"));
                    wifi_row.set_title(&gtk::glib::markup_escape_text(tr(
                        en,
                        "Wi-Fi pairing failed",
                        "Pairing Wi-Fi gagal",
                    )));
                    wifi_row.set_subtitle(&gtk::glib::markup_escape_text(err_msg));
                    wifi_pair.set_label(tr(en, "Retry Wi-Fi Pairing", "Coba Ulang Wi-Fi"));
                    wifi_pair.set_sensitive(dev.connection == "USB" && dev.paired);
                    wifi_pair.add_css_class("suggested-action");
                    wifi_skip.set_label(tr(en, "Skip", "Lewati"));
                    wifi_skip.remove_css_class("suggested-action");
                } else if pairing_busy.get() {
                    wifi_spin.set_visible(true);
                    wifi_row.set_title(&gtk::glib::markup_escape_text(tr(
                        en,
                        "Pairing Wi-Fi over USB...",
                        "Memasang Wi-Fi via USB...",
                    )));
                    wifi_row.set_subtitle(&gtk::glib::markup_escape_text(tr(
                        en,
                        "Keep your iPhone unlocked until complete",
                        "Biarkan iPhone tidak terkunci hingga selesai",
                    )));
                    wifi_pair.set_sensitive(false);
                    wifi_pair.add_css_class("suggested-action");
                    wifi_skip.set_label(tr(en, "Skip", "Lewati"));
                    wifi_skip.remove_css_class("suggested-action");
                } else {
                    wifi_spin.set_visible(false);
                    wifi_icon.set_icon_name(Some("network-wireless-symbolic"));
                    wifi_row.set_title(&gtk::glib::markup_escape_text(tr(
                        en,
                        "Wi-Fi Pairing",
                        "Pairing Wi-Fi",
                    )));
                    wifi_row.set_subtitle(&gtk::glib::markup_escape_text(tr(
                        en,
                        "Not configured yet (requires USB cable)",
                        "Belum dikonfigurasi (butuh kabel USB)",
                    )));
                    wifi_pair.set_label(tr(en, "Pair Wi-Fi over USB", "Pasangkan Wi-Fi"));
                    wifi_pair.set_sensitive(dev.connection == "USB" && dev.paired);
                    wifi_pair.add_css_class("suggested-action");
                    wifi_skip.set_label(tr(en, "Skip", "Lewati"));
                    wifi_skip.remove_css_class("suggested-action");
                }

                let wifi_text = if dev.wifi_paired {
                    tr(en, "USB + Wi-Fi ready", "Siap USB + Wi-Fi")
                } else {
                    tr(en, "USB ready", "Siap USB")
                };
                done_sp.set_title(&format!("{} — {}", dev.name, wifi_text));
                done_sp.set_description(Some(&format!(
                    "{}{}",
                    dev.model,
                    dev.wifi_ip
                        .as_deref()
                        .map(|ip| format!(" · Wi-Fi {ip}"))
                        .unwrap_or_default()
                )));
            } else if let Some((false, err_msg)) = wifi_outcome {
                pairing_busy.set(false);
                wifi_spin.set_visible(false);
                wifi_icon.set_icon_name(Some("dialog-warning-symbolic"));
                wifi_row.set_title(tr(en, "Wi-Fi pairing failed", "Pairing Wi-Fi gagal"));
                wifi_row.set_subtitle(&gtk::glib::markup_escape_text(err_msg));
                wifi_pair.set_sensitive(false);
            }
        })
    };

    let (initial_snapshot, initial_outcome) = hub.snapshot();
    sync_wizard_ui(&initial_snapshot, initial_outcome.as_ref());
    let sub_id = hub.subscribe(sync_wizard_ui.clone());

    let set_step = {
        let stack = stack.clone();
        let title = header_title.clone();
        let back = back_btn.clone();
        Rc::new(move |step_name: &str| {
            stack.set_visible_child_name(step_name);
            match step_name {
                "deps" => {
                    title.set_subtitle(tr(
                        en,
                        "Step 1 of 4 · System Dependencies",
                        "Langkah 1 dari 4 · Dependensi Sistem",
                    ));
                    back.set_visible(false);
                }
                "usb" => {
                    title.set_subtitle(tr(
                        en,
                        "Step 2 of 4 · Connect USB",
                        "Langkah 2 dari 4 · Hubungkan USB",
                    ));
                    back.set_visible(true);
                }
                "wifi" => {
                    title.set_subtitle(tr(
                        en,
                        "Step 3 of 4 · Wi-Fi Pairing",
                        "Langkah 3 dari 4 · Pairing Wi-Fi",
                    ));
                    back.set_visible(true);
                }
                "done" => {
                    title.set_subtitle(tr(en, "Step 4 of 4 · Ready", "Langkah 4 dari 4 · Siap"));
                    back.set_visible(true);
                }
                _ => {}
            }
        })
    };

    deps_check_btn.connect_clicked({
        let sync = sync_deps_ui.clone();
        let hub_ref = hub.clone();
        let busy = deps_installing.clone();
        move |_| {
            busy.set(false);
            hub_ref.clear_deps_install_result();
            sync(None);
        }
    });
    deps_install_btn.connect_clicked({
        let report_ref = current_dep_report.clone();
        let busy = deps_installing.clone();
        let sync = sync_deps_ui.clone();
        let on_install = actions.on_install_deps.clone();
        let hub_ref = hub.clone();
        move |_| {
            let script_opt = report_ref.borrow().install_script.clone();
            let Some(script) = script_opt else {
                return;
            };
            hub_ref.clear_deps_install_result();
            busy.set(true);
            sync(None);
            on_install(script);
        }
    });
    deps_next_btn.connect_clicked({
        let go = set_step.clone();
        let on_refresh = actions.on_refresh.clone();
        move |_| {
            on_refresh();
            go("usb");
        }
    });
    usb_refresh_btn.connect_clicked({
        let on_refresh = actions.on_refresh.clone();
        move |_| on_refresh()
    });
    usb_next_btn.connect_clicked({
        let go = set_step.clone();
        move |_| go("wifi")
    });
    wifi_skip_btn.connect_clicked({
        let go = set_step.clone();
        move |_| go("done")
    });
    wifi_pair_btn.connect_clicked({
        let active_dev = active_device.clone();
        let busy = pairing_in_flight.clone();
        let on_setup_wifi = actions.on_setup_wifi.clone();
        let sync = sync_wizard_ui.clone();
        let hub_ref = hub.clone();
        move |_| {
            let udid = active_dev
                .borrow()
                .as_ref()
                .map(|d| d.udid.clone())
                .unwrap_or_default();
            if udid.is_empty() {
                return;
            }
            hub_ref.clear_wifi_setup_result();
            busy.set(true);
            let (snap, outcome) = hub_ref.snapshot();
            sync(&snap, outcome.as_ref());
            on_setup_wifi(udid);
        }
    });
    back_btn.connect_clicked({
        let stack = stack.clone();
        let go = set_step.clone();
        move |_| match stack.visible_child_name().as_deref() {
            Some("usb") => go("deps"),
            Some("wifi") => go("usb"),
            Some("done") => go("wifi"),
            _ => {}
        }
    });
    done_close_btn.connect_clicked({
        let w = win.clone();
        move |_| w.close()
    });
    done_start_btn.connect_clicked({
        let w = win.clone();
        let active_dev = active_device.clone();
        let start = actions.on_start_mirror.clone();
        move |_| {
            if let Some(dev) = active_dev.borrow().clone() {
                let use_wifi = dev.connection != "USB" || (dev.wifi_paired && dev.wifi_reachable);
                w.close();
                start(dev.udid, use_wifi, dev.wifi_ip);
            } else {
                w.close();
            }
        }
    });

    win.connect_close_request({
        let hub_ref = hub.clone();
        move |_| {
            hub_ref.unsubscribe(sub_id);
            hub_ref.unsubscribe(deps_sub_id);
            gtk::glib::Propagation::Proceed
        }
    });
    win.present();
}
