//! Native GTK4 and libadwaita user interface.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gtk4 as gtk;
use libadwaita as adw;

use crate::backend::{Backend, Command, DeviceInfo, Event, TouchPhase};
use crate::wifi;

pub const APP_ID: &str = "io.github.kelvindaniyar.IphoneLink";

struct AppState {
    backend: Rc<Backend>,
    window: adw::ApplicationWindow,
    toast: adw::ToastOverlay,
    list: gtk::ListBox,
    stack: gtk::Stack,
    detail: adw::PreferencesPage,
    empty: adw::StatusPage,
    title: adw::WindowTitle,
    current: RefCell<Option<DeviceInfo>>,
    mirror: Rc<RefCell<Option<Rc<MirrorWindow>>>>,
    suppress_selection: Cell<bool>,
}

pub fn build(app: &adw::Application, backend: Rc<Backend>) {
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("iPhone Link")
        .default_width(980)
        .default_height(720)
        .build();

    let toast = adw::ToastOverlay::new();
    let split = adw::NavigationSplitView::new();

    let sidebar = adw::ToolbarView::new();
    let sidebar_header = adw::HeaderBar::new();
    let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh.set_tooltip_text(Some("Refresh devices"));
    sidebar_header.pack_end(&refresh);
    sidebar.add_top_bar(&sidebar_header);

    let sidebar_page = adw::PreferencesPage::new();
    let device_group = adw::PreferencesGroup::builder().title("Devices").build();
    let list = gtk::ListBox::new();
    list.add_css_class("navigation-sidebar");
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.set_vexpand(true);
    device_group.add(&list);
    sidebar_page.add(&device_group);
    sidebar.set_content(Some(&sidebar_page));
    sidebar.add_bottom_bar(&small_note(
        "Mirroring works over USB. Pair the iPhone with this computer first.",
    ));

    let sidebar_nav = adw::NavigationPage::builder()
        .title("iPhone Link")
        .child(&sidebar)
        .build();

    let content = adw::ToolbarView::new();
    let content_header = adw::HeaderBar::new();
    let title = adw::WindowTitle::new("iPhone Link", "");
    content_header.set_title_widget(Some(&title));

    let menu_model = gtk::gio::Menu::new();
    menu_model.append(Some("About iPhone Link"), Some("win.about"));
    let menu_button = gtk::MenuButton::new();
    menu_button.set_icon_name("open-menu-symbolic");
    menu_button.set_menu_model(Some(&menu_model));
    menu_button.set_tooltip_text(Some("Main Menu"));
    content_header.pack_end(&menu_button);
    content.add_top_bar(&content_header);

    let empty = adw::StatusPage::builder()
        .icon_name("phone-symbolic")
        .title("No iPhone Selected")
        .description("Connect an iPhone by USB, unlock it, and choose it from the sidebar.")
        .vexpand(true)
        .build();

    let detail = adw::PreferencesPage::new();
    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.add_named(&empty, Some("empty"));
    stack.add_named(&detail, Some("detail"));
    stack.set_visible_child_name("empty");
    content.set_content(Some(&stack));

    let content_nav = adw::NavigationPage::builder()
        .title("iPhone Link")
        .child(&content)
        .build();

    split.set_sidebar(Some(&sidebar_nav));
    split.set_content(Some(&content_nav));
    split.set_min_sidebar_width(260.0);
    split.set_max_sidebar_width(340.0);
    toast.set_child(Some(&split));
    window.set_content(Some(&toast));

    let state = Rc::new(AppState {
        backend: backend.clone(),
        window: window.clone(),
        toast: toast.clone(),
        list,
        stack,
        detail,
        empty,
        title,
        current: RefCell::new(None),
        mirror: Rc::new(RefCell::new(None)),
        suppress_selection: Cell::new(false),
    });

    install_about_action(&state);
    wire_sidebar(&state, &refresh);
    install_event_pump(&state);
    window.present();
}

fn small_note(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_wrap(true);
    label.set_xalign(0.0);
    label.add_css_class("caption");
    label.add_css_class("dim-label");
    label.set_margin_top(8);
    label.set_margin_bottom(12);
    label.set_margin_start(12);
    label.set_margin_end(12);
    label
}

fn install_about_action(state: &Rc<AppState>) {
    let action = gtk::gio::SimpleAction::new("about", None);
    let window = state.window.clone();
    action.connect_activate(move |_, _| {
        let about = adw::AboutDialog::builder()
            .application_name("iPhone Link")
            .application_icon(APP_ID)
            .developer_name("Kelvin Daniyar")
            .developers(vec!["Kelvin Daniyar"])
            .version(env!("CARGO_PKG_VERSION"))
            .comments("View and control an iPhone from the desktop over USB.")
            .license_type(gtk::License::Gpl30)
            .build();
        about.present(Some(&window));
    });
    state.window.add_action(&action);
}

fn wire_sidebar(state: &Rc<AppState>, refresh: &gtk::Button) {
    refresh.connect_clicked({
        let backend = state.backend.clone();
        move |_| backend.send(Command::Refresh)
    });

    let state_weak = Rc::downgrade(state);
    state.list.connect_row_selected(move |_, row| {
        let Some(state) = state_weak.upgrade() else {
            return;
        };
        if state.suppress_selection.get() {
            return;
        }
        let Some(row) = row else { return };
        let udid = row.widget_name().to_string();
        if udid.is_empty() {
            return;
        }
        let known = state
            .current
            .borrow()
            .as_ref()
            .map(|device| device.udid == udid)
            .unwrap_or(false);
        if !known {
            *state.current.borrow_mut() = Some(DeviceInfo {
                udid: udid.clone(),
                name: "iPhone".into(),
                ..DeviceInfo::default()
            });
            state.title.set_subtitle("Loading...");
            state.empty.set_title("Reading Device");
            state
                .empty
                .set_description(Some("Unlock the iPhone and trust this computer if asked."));
            state.stack.set_visible_child_name("empty");
        }
        state.backend.send(Command::Select(udid));
    });
}

fn install_event_pump(state: &Rc<AppState>) {
    let state_weak = Rc::downgrade(state);
    gtk::glib::timeout_add_local(Duration::from_millis(80), move || {
        let Some(state) = state_weak.upgrade() else {
            return gtk::glib::ControlFlow::Break;
        };
        while let Ok(event) = state.backend.events.try_recv() {
            handle_event(&state, event);
        }
        gtk::glib::ControlFlow::Continue
    });
}

fn handle_event(state: &Rc<AppState>, event: Event) {
    match event {
        Event::Devices(ref devices) => rebuild_devices(state, devices.clone()),
        Event::Device(ref info) => {
            let selected = state
                .current
                .borrow()
                .as_ref()
                .map(|current| current.udid == info.udid)
                .unwrap_or(true);
            if selected {
                show_device(state, info.clone());
            }
        }
        Event::Error(ref message) => {
            if state.mirror.borrow().is_none() {
                let toast = adw::Toast::new(message);
                toast.set_timeout(8);
                state.toast.add_toast(toast);
            }
        }
        Event::Toast(ref message) => {
            let toast = adw::Toast::new(message);
            toast.set_timeout(6);
            state.toast.add_toast(toast);
        }
        Event::Status(ref message) => {
            if state.mirror.borrow().is_none() && state.current.borrow().is_none() {
                state.empty.set_description(Some(message));
            }
        }
        Event::Progress(_, _) | Event::Ready | Event::Stopped => {}
    }

    if let Some(mirror) = state.mirror.borrow().as_ref() {
        mirror.handle_event(&event);
    }
}

fn rebuild_devices(state: &Rc<AppState>, devices: Vec<DeviceInfo>) {
    while let Some(child) = state.list.first_child() {
        state.list.remove(&child);
    }

    let selected = state
        .current
        .borrow()
        .as_ref()
        .map(|device| device.udid.clone());
    state.suppress_selection.set(true);

    if devices.is_empty() {
        let row = adw::ActionRow::builder()
            .title("No iPhone Connected")
            .subtitle("Connect by USB, unlock the iPhone, and trust this computer.")
            .build();
        row.set_activatable(false);
        state.list.append(&row);
        state.suppress_selection.set(false);
        *state.current.borrow_mut() = None;
        state.title.set_subtitle("");
        state.empty.set_title("No iPhone Connected");
        state.empty.set_description(Some(
            "Connect an iPhone by USB, unlock it, and trust this computer.",
        ));
        state.stack.set_visible_child_name("empty");
        return;
    }

    let mut selected_row = None;
    for info in devices {
        let subtitle = if info.model.is_empty() {
            info.connection.clone()
        } else {
            format!("{} - {}", info.model, info.connection)
        };
        let row = adw::ActionRow::builder()
            .title(&info.name)
            .subtitle(&subtitle)
            .build();
        row.set_widget_name(&info.udid);
        row.set_activatable(true);
        row.add_prefix(&gtk::Image::from_icon_name("phone-symbolic"));
        state.list.append(&row);
        if selected.as_deref() == Some(info.udid.as_str()) {
            selected_row = Some(row);
        }
    }

    if let Some(row) = selected_row {
        state.list.select_row(Some(&row));
    } else {
        *state.current.borrow_mut() = None;
        state.title.set_subtitle("");
        state.stack.set_visible_child_name("empty");
    }
    state.suppress_selection.set(false);
}

fn show_device(state: &Rc<AppState>, info: DeviceInfo) {
    let udid = info.udid.clone();
    *state.current.borrow_mut() = Some(info.clone());
    state.title.set_subtitle(&info.name);
    state.empty.set_title("No iPhone Selected");
    state
        .empty
        .set_description(Some("Choose an iPhone from the sidebar."));
    state.stack.set_visible_child_name("detail");

    while let Some(child) = state.detail.first_child() {
        let Some(group) = child.downcast_ref::<adw::PreferencesGroup>() else {
            break;
        };
        state.detail.remove(group);
    }

    let device_group = adw::PreferencesGroup::builder().title("Device").build();
    add_value_row(&device_group, "Name", &info.name);
    if !info.model.is_empty() {
        add_value_row(&device_group, "Model", &info.model);
    }
    let system = match (info.version.as_str(), info.build.as_str()) {
        ("", "") => String::new(),
        (version, "") => format!("iOS {version}"),
        ("", build) => build.to_string(),
        (version, build) => format!("iOS {version} ({build})"),
    };
    if !system.is_empty() {
        add_value_row(&device_group, "System", &system);
    }
    add_value_row(&device_group, "Connection", &info.connection);

    let wifi_row = adw::ActionRow::builder().title("Wi-Fi").build();
    let wifi_button = gtk::Button::with_label(if wifi::has_record(&udid) {
        "Set Up Again"
    } else {
        "Set Up"
    });
    wifi_button.add_css_class("flat");
    wifi_button.set_valign(gtk::Align::Center);
    if info.connection == "Wi-Fi" {
        wifi_row.set_subtitle("Connected over Wi-Fi.");
        wifi_button.set_sensitive(false);
    } else if wifi::has_record(&udid) {
        wifi_row.set_subtitle(
            "Pairing is ready. Unplug the USB cable, then refresh to connect over Wi-Fi.",
        );
    } else {
        wifi_row.set_subtitle("Pair once over USB to mirror without a cable.");
    }
    {
        let backend = state.backend.clone();
        let target = udid.clone();
        wifi_button.connect_clicked(move |_| {
            backend.send(Command::SetupWifi(target.clone()));
        });
    }
    wifi_row.add_suffix(&wifi_button);
    device_group.add(&wifi_row);
    let battery = match (info.battery, info.charging) {
        (Some(level), true) => format!("{level}% - charging"),
        (Some(level), false) => format!("{level}%"),
        (None, _) => "Unavailable".into(),
    };
    add_value_row(&device_group, "Battery", &battery);
    let developer_mode = match info.developer_mode {
        Some(true) => "On",
        Some(false) => "Off",
        None => "Unknown",
    };
    add_value_row(&device_group, "Developer Mode", developer_mode);
    state.detail.add(&device_group);

    let screen_group = adw::PreferencesGroup::builder().title("Screen").build();
    let major = info
        .version
        .split('.')
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .unwrap_or(0);
    let button = adw::ButtonRow::builder()
        .title("Open Screen")
        .end_icon_name("go-next-symbolic")
        .build();

    if major >= 27 {
        screen_group.set_description(Some(
            "Mirror the display and control the iPhone with the mouse and keyboard.",
        ));
        let state_weak = Rc::downgrade(state);
        let target = info.clone();
        button.connect_activated(move |_| {
            if let Some(state) = state_weak.upgrade() {
                open_mirror(&state, target.clone());
            }
        });
    } else {
        let message = if major == 0 {
            "Unlock the iPhone and trust this computer to check mirroring support."
        } else {
            "Screen mirroring needs iOS 27 or later on this iPhone."
        };
        screen_group.set_description(Some(message));
        button.set_sensitive(false);
    }
    screen_group.add(&button);
    state.detail.add(&screen_group);

    let technical_group = adw::PreferencesGroup::builder()
        .title("Technical")
        .description("Hardware and connection identifiers.")
        .build();
    add_value_row(&technical_group, "Product Type", &info.product_type);
    add_value_row(&technical_group, "UDID", &udid);
    state.detail.add(&technical_group);
}

fn add_value_row(group: &adw::PreferencesGroup, title: &str, value: &str) {
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(if value.is_empty() { "Unknown" } else { value })
        .build();
    row.set_subtitle_selectable(true);
    group.add(&row);
}

fn open_mirror(state: &Rc<AppState>, info: DeviceInfo) {
    if let Some(existing) = state.mirror.borrow().as_ref() {
        existing.present();
        return;
    }
    let Some(application) = state.window.application() else {
        return;
    };
    let mirror = match MirrorWindow::new(
        &application,
        info.clone(),
        state.backend.clone(),
        state.mirror.clone(),
    ) {
        Ok(mirror) => mirror,
        Err(error) => {
            let toast = adw::Toast::new(&error);
            toast.set_timeout(8);
            state.toast.add_toast(toast);
            return;
        }
    };
    mirror.present();
    *state.mirror.borrow_mut() = Some(mirror);
    state.backend.send(Command::StartMirror(info.udid));
}

struct MirrorWindow {
    window: adw::ApplicationWindow,
    backend: Rc<Backend>,
    info: DeviceInfo,
    stack: gtk::Stack,
    picture: gtk::Picture,
    status: adw::StatusPage,
    toast: adw::ToastOverlay,
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    closed: Rc<Cell<bool>>,
    failed: Rc<Cell<bool>>,
}

impl MirrorWindow {
    fn new(
        application: &gtk::Application,
        info: DeviceInfo,
        backend: Rc<Backend>,
        slot: Rc<RefCell<Option<Rc<MirrorWindow>>>>,
    ) -> Result<Rc<Self>, String> {
        let (pipeline, appsrc, paintable) = build_pipeline()?;

        let window = adw::ApplicationWindow::builder()
            .application(application)
            .title(&info.name)
            .default_width(430)
            .default_height(900)
            .build();

        let header = adw::HeaderBar::new();
        let title = adw::WindowTitle::new(&info.name, "Screen");
        header.set_title_widget(Some(&title));

        let home = icon_button("go-home-symbolic", "Home");
        let lock = icon_button("changes-prevent-symbolic", "Lock");
        header.pack_start(&home);
        header.pack_start(&lock);

        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        controls.set_halign(gtk::Align::Center);
        controls.set_margin_top(6);
        controls.set_margin_bottom(6);
        let volume_down = icon_button("audio-volume-low-symbolic", "Volume Down");
        let volume_up = icon_button("audio-volume-high-symbolic", "Volume Up");
        let mute = icon_button("audio-volume-muted-symbolic", "Mute");
        let siri = icon_button("system-search-symbolic", "Siri");
        controls.append(&volume_down);
        controls.append(&volume_up);
        controls.append(&mute);
        controls.append(&siri);

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.add_bottom_bar(&controls);

        let picture = gtk::Picture::builder().hexpand(true).vexpand(true).build();
        picture.set_content_fit(gtk::ContentFit::Contain);
        picture.add_css_class("mirror-picture");
        picture.set_paintable(Some(&paintable));

        let status = adw::StatusPage::builder()
            .icon_name("video-display-symbolic")
            .title("Connecting")
            .description("Starting the screen stream...")
            .vexpand(true)
            .build();
        let spinner = gtk::Spinner::new();
        spinner.set_size_request(32, 32);
        spinner.start();
        status.set_child(Some(&spinner));

        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::Crossfade);
        stack.add_named(&status, Some("status"));
        stack.add_named(&picture, Some("video"));
        stack.set_visible_child_name("status");
        toolbar.set_content(Some(&stack));

        let toast = adw::ToastOverlay::new();
        toast.set_child(Some(&toolbar));
        window.set_content(Some(&toast));

        let keys = Rc::new(RefCell::new(HashSet::new()));
        let closed = Rc::new(Cell::new(false));
        let failed = Rc::new(Cell::new(false));
        let size = Rc::new(Cell::new((0u32, 0u32)));

        install_css();

        let retry = gtk::Button::with_label("Try Again");
        retry.add_css_class("pill");
        retry.add_css_class("suggested-action");
        retry.set_halign(gtk::Align::Center);
        retry.connect_clicked({
            let backend = backend.clone();
            let udid = info.udid.clone();
            let status = status.clone();
            let stack = stack.clone();
            let spinner = spinner.clone();
            let failed = failed.clone();
            move |_| {
                failed.set(false);
                status.set_title("Connecting");
                status.set_description(Some("Starting the screen stream..."));
                status.set_child(Some(&spinner));
                spinner.start();
                stack.set_visible_child_name("status");
                backend.send(Command::StartMirror(udid.clone()));
            }
        });

        for (button, name) in [
            (&home, "home"),
            (&lock, "lock"),
            (&volume_down, "volume-down"),
            (&volume_up, "volume-up"),
            (&mute, "mute"),
            (&siri, "siri"),
        ] {
            let backend = backend.clone();
            let name = name.to_string();
            button.connect_clicked(move |_| backend.send(Command::Button(name.clone())));
        }

        let touching = Rc::new(Cell::new(false));
        let click = gtk::GestureClick::new();
        click.set_button(1);
        click.connect_pressed({
            let backend = backend.clone();
            let picture = picture.clone();
            let touching = touching.clone();
            move |_, _, x, y| {
                if touching.replace(true) {
                    return;
                }
                let (x, y) = normalized(&picture, x, y);
                backend.send(Command::Touch {
                    phase: TouchPhase::Start,
                    x,
                    y,
                });
            }
        });
        click.connect_released({
            let backend = backend.clone();
            let picture = picture.clone();
            let touching = touching.clone();
            move |_, _, x, y| {
                if !touching.replace(false) {
                    return;
                }
                let (x, y) = normalized(&picture, x, y);
                backend.send(Command::Touch {
                    phase: TouchPhase::End,
                    x,
                    y,
                });
            }
        });
        picture.add_controller(click);

        let right = gtk::GestureClick::new();
        right.set_button(3);
        right.connect_pressed({
            let backend = backend.clone();
            move |_, _, _, _| backend.send(Command::Button("home".into()))
        });
        picture.add_controller(right);

        let drag = gtk::GestureDrag::new();
        let drag_origin = Rc::new(Cell::new((0.0f64, 0.0f64)));
        drag.connect_drag_begin({
            let drag_origin = drag_origin.clone();
            move |_, start_x, start_y| drag_origin.set((start_x, start_y))
        });
        drag.connect_drag_update({
            let backend = backend.clone();
            let picture = picture.clone();
            let drag_origin = drag_origin.clone();
            let touching = touching.clone();
            move |_, offset_x, offset_y| {
                if !touching.get() {
                    return;
                }
                let (start_x, start_y) = drag_origin.get();
                let (x, y) = normalized(&picture, start_x + offset_x, start_y + offset_y);
                backend.send(Command::Touch {
                    phase: TouchPhase::Move,
                    x,
                    y,
                });
            }
        });
        drag.connect_drag_end({
            let backend = backend.clone();
            let picture = picture.clone();
            let drag_origin = drag_origin.clone();
            let touching = touching.clone();
            move |_, offset_x, offset_y| {
                if !touching.replace(false) {
                    return;
                }
                let (start_x, start_y) = drag_origin.get();
                let (x, y) = normalized(&picture, start_x + offset_x, start_y + offset_y);
                backend.send(Command::Touch {
                    phase: TouchPhase::End,
                    x,
                    y,
                });
            }
        });
        picture.add_controller(drag);

        let keyboard = gtk::EventControllerKey::new();
        keyboard.connect_key_pressed({
            let backend = backend.clone();
            let keys = keys.clone();
            let window = window.clone();
            move |_, key, _, _| {
                if key == gtk::gdk::Key::Escape {
                    window.close();
                    return gtk::glib::Propagation::Stop;
                }
                let Some(usage) = hid_usage(key) else {
                    return gtk::glib::Propagation::Proceed;
                };
                if keys.borrow().contains(&usage) && !repeatable(usage) {
                    return gtk::glib::Propagation::Stop;
                }
                keys.borrow_mut().insert(usage);
                backend.send(Command::Key { usage, down: true });
                gtk::glib::Propagation::Stop
            }
        });
        keyboard.connect_key_released({
            let backend = backend.clone();
            let keys = keys.clone();
            move |_, key, _, _| {
                let Some(usage) = hid_usage(key) else { return };
                keys.borrow_mut().remove(&usage);
                backend.send(Command::Key { usage, down: false });
            }
        });
        window.add_controller(keyboard);

        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave({
            let backend = backend.clone();
            let keys = keys.clone();
            move |_| {
                for usage in keys.borrow_mut().drain() {
                    backend.send(Command::Key { usage, down: false });
                }
            }
        });
        window.add_controller(focus);

        let backend_close = backend.clone();
        let pipeline_close = pipeline.clone();
        let appsrc_close = appsrc.clone();
        let keys_close = keys.clone();
        let closed_close = closed.clone();
        let slot_close = slot.clone();
        window.connect_close_request(move |_| {
            closed_close.set(true);
            for usage in keys_close.borrow().iter() {
                backend_close.send(Command::Key {
                    usage: *usage,
                    down: false,
                });
            }
            keys_close.borrow_mut().clear();
            backend_close.send(Command::StopMirror);
            let _ = appsrc_close.end_of_stream();
            let _ = pipeline_close.set_state(gst::State::Null);
            *slot_close.borrow_mut() = None;
            gtk::glib::Propagation::Proceed
        });

        let mirror = Rc::new(Self {
            window,
            backend,
            info,
            stack,
            picture,
            status,
            toast,
            pipeline,
            appsrc,
            closed,
            failed,
        });

        install_bus_watch(&mirror);
        install_frame_pump(&mirror);

        {
            let mirror = Rc::downgrade(&mirror);
            let size = size.clone();
            gtk::glib::timeout_add_local(Duration::from_millis(500), move || {
                let Some(mirror) = mirror.upgrade() else {
                    return gtk::glib::ControlFlow::Break;
                };
                if mirror.closed.get() {
                    return gtk::glib::ControlFlow::Break;
                }
                if let Some(paintable) = mirror.picture.paintable() {
                    let width = paintable.intrinsic_width().max(0) as u32;
                    let height = paintable.intrinsic_height().max(0) as u32;
                    if width > 0 && height > 0 && size.get() != (width, height) {
                        size.set((width, height));
                        mirror.backend.send(Command::VideoSize(width, height));
                    }
                }
                gtk::glib::ControlFlow::Continue
            });
        }

        Ok(mirror)
    }

    fn present(&self) {
        self.window.present();
    }

    fn handle_event(&self, event: &Event) {
        if self.closed.get() {
            return;
        }
        match event {
            Event::Status(message) => self.show_status(message, "Starting the screen stream..."),
            Event::Progress(progress, message) => {
                self.show_status(message, &format!("{:.0}% complete", progress * 100.0))
            }
            Event::Ready => {
                let _ = self.pipeline.set_state(gst::State::Playing);
                self.show_status(
                    "Waiting for Video",
                    "The connection is open. The first frame may take a few seconds.",
                );
            }
            Event::Error(message) => {
                self.failed.set(true);
                self.show_error(message);
            }
            Event::Stopped if !self.failed.get() => self.show_error("The screen stream stopped."),
            Event::Stopped => {}
            _ => {}
        }
    }

    fn show_status(&self, title: &str, description: &str) {
        self.status.set_title(title);
        self.status.set_description(Some(description));
        if self.status.child().is_none() {
            let spinner = gtk::Spinner::new();
            spinner.set_size_request(32, 32);
            spinner.start();
            self.status.set_child(Some(&spinner));
        }
        self.stack.set_visible_child_name("status");
    }

    fn show_error(&self, message: &str) {
        self.status.set_title("Cannot Mirror");
        self.status.set_description(Some(message));
        let retry = gtk::Button::with_label("Try Again");
        retry.add_css_class("pill");
        retry.add_css_class("suggested-action");
        retry.set_halign(gtk::Align::Center);
        retry.connect_clicked({
            let backend = self.backend.clone();
            let udid = self.info.udid.clone();
            move |_| backend.send(Command::StartMirror(udid.clone()))
        });
        self.status.set_child(Some(&retry));
        self.stack.set_visible_child_name("status");
        let toast = adw::Toast::new(message);
        toast.set_timeout(8);
        self.toast.add_toast(toast);
    }
}

fn install_frame_pump(mirror: &Rc<MirrorWindow>) {
    let frames = mirror.backend.frames.clone();
    let appsrc = mirror.appsrc.clone();
    let pipeline = mirror.pipeline.clone();
    let stack = mirror.stack.clone();
    let closed = mirror.closed.clone();
    let started = Rc::new(Cell::new(false));
    gtk::glib::timeout_add_local(Duration::from_millis(8), move || {
        if closed.get() {
            return gtk::glib::ControlFlow::Break;
        }
        let mut pushed = 0;
        while pushed < 4 {
            match frames.try_recv() {
                Ok(data) => {
                    let buffer = gst::Buffer::from_slice(data);
                    if appsrc.push_buffer(buffer).is_err() {
                        break;
                    }
                    pushed += 1;
                    if !started.get() {
                        started.set(true);
                        let _ = pipeline.set_state(gst::State::Playing);
                        stack.set_visible_child_name("video");
                    }
                }
                Err(_) => break,
            }
        }
        gtk::glib::ControlFlow::Continue
    });
}

fn install_bus_watch(mirror: &Rc<MirrorWindow>) {
    let Some(bus) = mirror.pipeline.bus() else {
        return;
    };
    let status = mirror.status.clone();
    let stack = mirror.stack.clone();
    let overlay = mirror.toast.clone();
    let closed = mirror.closed.clone();
    let failed = mirror.failed.clone();
    let backend = mirror.backend.clone();
    let udid = mirror.info.udid.clone();
    bus.add_watch_local(move |_, message| {
        if closed.get() {
            return gtk::glib::ControlFlow::Continue;
        }
        if let gst::MessageView::Error(error) = message.view() {
            failed.set(true);
            let text = format!("Video pipeline: {}", error.error());
            status.set_title("Video Error");
            status.set_description(Some(&text));
            let retry = gtk::Button::with_label("Try Again");
            retry.add_css_class("pill");
            retry.add_css_class("suggested-action");
            retry.set_halign(gtk::Align::Center);
            retry.connect_clicked({
                let backend = backend.clone();
                let udid = udid.clone();
                let status = status.clone();
                let stack = stack.clone();
                let failed = failed.clone();
                move |_| {
                    failed.set(false);
                    status.set_title("Connecting");
                    status.set_description(Some("Starting the screen stream..."));
                    status.set_child(gtk::Widget::NONE);
                    stack.set_visible_child_name("status");
                    backend.send(Command::StartMirror(udid.clone()));
                }
            });
            status.set_child(Some(&retry));
            stack.set_visible_child_name("status");
            let toast = adw::Toast::new(&text);
            toast.set_timeout(8);
            overlay.add_toast(toast);
        }
        gtk::glib::ControlFlow::Continue
    })
    .ok();
}

fn build_pipeline() -> Result<(gst::Pipeline, gst_app::AppSrc, gtk::gdk::Paintable), String> {
    gst::init().map_err(|error| format!("GStreamer: {error}"))?;
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("appsrc")
        .name("source")
        .build()
        .map_err(|error| format!("appsrc: {error}"))?;
    let parse = gst::ElementFactory::make("h265parse")
        .build()
        .map_err(|error| format!("h265parse: {error}. Install gstreamer1.0-plugins-bad."))?;
    let decode = gst::ElementFactory::make("avdec_h265")
        .build()
        .map_err(|error| format!("avdec_h265: {error}. Install gstreamer1.0-libav."))?;
    let convert = gst::ElementFactory::make("videoconvert")
        .build()
        .map_err(|error| format!("videoconvert: {error}. Install gstreamer1.0-plugins-base."))?;
    let sink = gst::ElementFactory::make("gtk4paintablesink")
        .build()
        .map_err(|error| format!("gtk4paintablesink: {error}. Install gstreamer1.0-gtk4."))?;

    pipeline
        .add_many([&src, &parse, &decode, &convert, &sink])
        .map_err(|error| format!("pipeline: {error}"))?;
    gst::Element::link_many([&src, &parse, &decode, &convert, &sink])
        .map_err(|error| format!("pipeline link: {error}"))?;

    let appsrc = src
        .downcast::<gst_app::AppSrc>()
        .map_err(|_| "appsrc has an unexpected type".to_string())?;
    appsrc.set_format(gst::Format::Time);
    appsrc.set_is_live(true);
    appsrc.set_stream_type(gst_app::AppStreamType::Stream);
    appsrc.set_max_bytes(8 * 1024 * 1024);
    appsrc.set_do_timestamp(true);
    let caps = gst::Caps::builder("video/x-h265")
        .field("stream-format", "byte-stream")
        .field("alignment", "au")
        .build();
    appsrc.set_caps(Some(&caps));

    let paintable = sink.property::<gtk::gdk::Paintable>("paintable");
    Ok((pipeline, appsrc, paintable))
}

fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.add_css_class("flat");
    button.set_tooltip_text(Some(tooltip));
    button
}

fn normalized(picture: &gtk::Picture, x: f64, y: f64) -> (f64, f64) {
    let width = picture.width().max(1) as f64;
    let height = picture.height().max(1) as f64;
    let Some(paintable) = picture.paintable() else {
        return ((x / width).clamp(0.0, 1.0), (y / height).clamp(0.0, 1.0));
    };
    let video_width = paintable.intrinsic_width().max(1) as f64;
    let video_height = paintable.intrinsic_height().max(1) as f64;
    let scale = (width / video_width).min(height / video_height);
    let drawn_width = video_width * scale;
    let drawn_height = video_height * scale;
    let left = (width - drawn_width) / 2.0;
    let top = (height - drawn_height) / 2.0;
    (
        ((x - left) / drawn_width).clamp(0.0, 1.0),
        ((y - top) / drawn_height).clamp(0.0, 1.0),
    )
}

fn repeatable(usage: u16) -> bool {
    matches!(usage, 0x2A | 0x4F | 0x50 | 0x51 | 0x52)
}

fn hid_usage(key: gtk::gdk::Key) -> Option<u16> {
    use gtk::gdk::Key;
    match key {
        Key::Shift_L => return Some(0xE1),
        Key::Shift_R => return Some(0xE5),
        Key::Control_L => return Some(0xE0),
        Key::Control_R => return Some(0xE4),
        Key::Alt_L => return Some(0xE2),
        Key::Alt_R => return Some(0xE6),
        Key::Super_L | Key::Meta_L => return Some(0xE3),
        Key::Super_R | Key::Meta_R => return Some(0xE7),
        Key::Return | Key::KP_Enter => return Some(0x28),
        Key::Escape => return Some(0x29),
        Key::BackSpace => return Some(0x2A),
        Key::Tab | Key::ISO_Left_Tab => return Some(0x2B),
        Key::Delete => return Some(0x4C),
        Key::Home => return Some(0x4A),
        Key::End => return Some(0x4D),
        Key::Page_Up => return Some(0x4B),
        Key::Page_Down => return Some(0x4E),
        Key::Right => return Some(0x4F),
        Key::Left => return Some(0x50),
        Key::Down => return Some(0x51),
        Key::Up => return Some(0x52),
        _ => {}
    }
    let ch = key.to_unicode()?;
    let lower = ch.to_ascii_lowercase();
    Some(match lower {
        'a'..='z' => 0x04 + (lower as u16 - 'a' as u16),
        '1'..='9' => 0x1E + (lower as u16 - '1' as u16),
        '0' => 0x27,
        ' ' => 0x2C,
        '-' => 0x2D,
        '=' => 0x2E,
        '[' => 0x2F,
        ']' => 0x30,
        '\\' => 0x31,
        ';' => 0x33,
        '\'' => 0x34,
        '\u{60}' => 0x35,
        ',' => 0x36,
        '.' => 0x37,
        '/' => 0x38,
        '!' => 0x1E,
        '@' => 0x1F,
        '#' => 0x20,
        '$' => 0x21,
        '%' => 0x22,
        '^' => 0x23,
        '&' => 0x24,
        '*' => 0x25,
        '(' => 0x26,
        ')' => 0x27,
        '_' => 0x2D,
        '+' => 0x2E,
        '{' => 0x2F,
        '}' => 0x30,
        '|' => 0x31,
        ':' => 0x33,
        '"' => 0x34,
        '<' => 0x36,
        '>' => 0x37,
        '?' => 0x38,
        '~' => 0x35,
        _ => return None,
    })
}

fn install_css() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let css = gtk::CssProvider::new();
        css.load_from_data(".mirror-picture { background-color: #000000; }");
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &css,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    });
}
