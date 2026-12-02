use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    ToggleWindow,
    ToggleStartup,
    ToggleLandscape,
    ToggleStealth,
    ToggleMute,
    CheckUpdates,
    Quit,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrayStateSnapshot {
    pub startup: bool,
    pub landscape: bool,
    pub stealth: bool,
    pub muted: bool,
    pub mirror_active: bool,
}

const SNI_XML: &str = r#"
<node>
  <interface name="org.kde.StatusNotifierItem">
    <method name="Activate">
      <arg type="i" name="x" direction="in"/>
      <arg type="i" name="y" direction="in"/>
    </method>
    <method name="SecondaryActivate">
      <arg type="i" name="x" direction="in"/>
      <arg type="i" name="y" direction="in"/>
    </method>
    <method name="ContextMenu">
      <arg type="i" name="x" direction="in"/>
      <arg type="i" name="y" direction="in"/>
    </method>
    <property name="Category" type="s" access="read"/>
    <property name="Id" type="s" access="read"/>
    <property name="Title" type="s" access="read"/>
    <property name="Status" type="s" access="read"/>
    <property name="IconName" type="s" access="read"/>
    <property name="IconThemePath" type="s" access="read"/>
    <property name="Menu" type="o" access="read"/>
    <property name="ItemIsMenu" type="b" access="read"/>
  </interface>
</node>
"#;

const DBUSMENU_XML: &str = r#"
<node>
  <interface name="com.canonical.dbusmenu">
    <method name="GetLayout">
      <arg type="i" name="parentId" direction="in"/>
      <arg type="i" name="recursionDepth" direction="in"/>
      <arg type="as" name="propertyNames" direction="in"/>
      <arg type="u" name="revision" direction="out"/>
      <arg type="(ia{sv}av)" name="layout" direction="out"/>
    </method>
    <method name="GetGroupProperties">
      <arg type="ai" name="ids" direction="in"/>
      <arg type="as" name="propertyNames" direction="in"/>
      <arg type="a(ia{sv})" name="properties" direction="out"/>
    </method>
    <method name="Event">
      <arg type="i" name="id" direction="in"/>
      <arg type="s" name="eventId" direction="in"/>
      <arg type="v" name="data" direction="in"/>
      <arg type="u" name="timestamp" direction="in"/>
    </method>
    <method name="AboutToShow">
      <arg type="i" name="id" direction="in"/>
      <arg type="b" name="needUpdate" direction="out"/>
    </method>
    <signal name="LayoutUpdated">
      <arg type="u" name="revision"/>
      <arg type="i" name="parent"/>
    </signal>
    <property name="Version" type="u" access="read"/>
    <property name="Status" type="s" access="read"/>
  </interface>
</node>
"#;

fn resolve_icon_theme_path() -> String {
    if let Some(appdir) = std::env::var_os("APPDIR") {
        let candidate = std::path::PathBuf::from(appdir).join("usr/share/icons");
        if candidate.is_dir() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    String::new()
}

pub struct LinuxTrayHost {
    connection: Option<gio::DBusConnection>,
    sni_reg_id: Option<gio::RegistrationId>,
    menu_reg_id: Option<gio::RegistrationId>,
    bus_owner_id: Option<gio::OwnerId>,
    state: Arc<Mutex<TrayStateSnapshot>>,
    revision: Arc<AtomicU32>,
}

impl LinuxTrayHost {
    pub fn start(
        events: Sender<TrayEvent>,
        wake_ui: fn(),
        initial_state: TrayStateSnapshot,
    ) -> Self {
        let state = Arc::new(Mutex::new(initial_state));
        let revision = Arc::new(AtomicU32::new(1));
        let Ok(conn) = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>) else {
            return Self::empty(state, revision);
        };
        let Ok(sni_node) = gio::DBusNodeInfo::for_xml(SNI_XML) else {
            return Self::empty(state, revision);
        };
        let Ok(menu_node) = gio::DBusNodeInfo::for_xml(DBUSMENU_XML) else {
            return Self::empty(state, revision);
        };
        let Some(sni_iface) = sni_node.lookup_interface("org.kde.StatusNotifierItem") else {
            return Self::empty(state, revision);
        };
        let Some(menu_iface) = menu_node.lookup_interface("com.canonical.dbusmenu") else {
            return Self::empty(state, revision);
        };

        let events_sni = events.clone();
        let sni_reg = conn
            .register_object("/StatusNotifierItem", &sni_iface)
            .method_call(move |_conn, _sender, _path, _iface, method, _params, invocation| {
                if matches!(method, "Activate" | "SecondaryActivate" | "ContextMenu") {
                    if events_sni.send(TrayEvent::ToggleWindow).is_ok() {
                        wake_ui();
                    }
                }
                invocation.return_value(None);
            })
            .property(|_conn, _sender, _path, _iface, prop| match prop {
                "Category" => "Hardware".to_variant(),
                "Id" => "io.github.kelvindaniyar.iphone-link".to_variant(),
                "Title" => "iPhone Link GTK".to_variant(),
                "Status" => "Active".to_variant(),
                "IconName" => "io.github.kelvindaniyar.iphone-link".to_variant(),
                "IconThemePath" => resolve_icon_theme_path().to_variant(),
                "Menu" => glib::variant::ObjectPath::try_from("/MenuBar").unwrap().to_variant(),
                "ItemIsMenu" => false.to_variant(),
                _ => "".to_variant(),
            })
            .build();

        let events_menu = events.clone();
        let menu_state = state.clone();
        let menu_rev = revision.clone();
        let menu_reg = conn
            .register_object("/MenuBar", &menu_iface)
            .method_call(move |_conn, _sender, _path, _iface, method, params, invocation| {
                match method {
                    "GetLayout" => {
                        let snap = menu_state.lock().map(|g| *g).unwrap_or_default();
                        let rev = menu_rev.load(Ordering::Relaxed);
                        let layout = build_dbusmenu_layout(snap);
                        invocation.return_value(Some(&(rev, layout).to_variant()));
                    }
                    "GetGroupProperties" => {
                        let empty: Vec<(i32, std::collections::HashMap<String, glib::Variant>)> = Vec::new();
                        invocation.return_value(Some(&(empty,).to_variant()));
                    }
                    "Event" => {
                        if let Some(id_val) = params.child_value(0).get::<i32>() {
                            let ev_name = params.child_value(1).get::<String>().unwrap_or_default();
                            if ev_name == "clicked" {
                                if let Some(ev) = map_menu_id_to_event(id_val) {
                                    if events_menu.send(ev).is_ok() {
                                        wake_ui();
                                    }
                                }
                            }
                        }
                        invocation.return_value(None);
                    }
                    "AboutToShow" => {
                        invocation.return_value(Some(&(true,).to_variant()));
                    }
                    _ => invocation.return_value(None),
                }
            })
            .property(|_conn, _sender, _path, _iface, prop| match prop {
                "Version" => 3u32.to_variant(),
                "Status" => "normal".to_variant(),
                _ => "".to_variant(),
            })
            .build();

        let (Ok(sni_reg_id), Ok(menu_reg_id)) = (sni_reg, menu_reg) else {
            return Self::empty(state, revision);
        };

        let bus_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
        let conn_clone = conn.clone();
        let bus_name_clone = bus_name.clone();
        let bus_owner_id = gio::bus_own_name_on_connection(
            &conn,
            &bus_name,
            gio::BusNameOwnerFlags::NONE,
            move |_c, _name| {
                let _ = conn_clone.call(
                    Some("org.kde.StatusNotifierWatcher"),
                    "/StatusNotifierWatcher",
                    "org.kde.StatusNotifierWatcher",
                    "RegisterStatusNotifierItem",
                    Some(&(bus_name_clone.as_str(),).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    1000,
                    None::<&gio::Cancellable>,
                    |_| {},
                );
            },
            |_c, _name| {},
        );

        Self {
            connection: Some(conn),
            sni_reg_id: Some(sni_reg_id),
            menu_reg_id: Some(menu_reg_id),
            bus_owner_id: Some(bus_owner_id),
            state,
            revision,
        }
    }

    pub fn update_state(&self, next: TrayStateSnapshot) {
        let changed = if let Ok(mut g) = self.state.lock() {
            if *g == next {
                false
            } else {
                *g = next;
                true
            }
        } else {
            false
        };
        if !changed {
            return;
        }
        let rev = self.revision.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        if let Some(conn) = &self.connection {
            let _ = conn.emit_signal(
                None,
                "/MenuBar",
                "com.canonical.dbusmenu",
                "LayoutUpdated",
                Some(&(rev, 0i32).to_variant()),
            );
        }
    }

    fn empty(state: Arc<Mutex<TrayStateSnapshot>>, revision: Arc<AtomicU32>) -> Self {
        Self {
            connection: None,
            sni_reg_id: None,
            menu_reg_id: None,
            bus_owner_id: None,
            state,
            revision,
        }
    }
}

impl Drop for LinuxTrayHost {
    fn drop(&mut self) {
        if let Some(owner) = self.bus_owner_id.take() {
            gio::bus_unown_name(owner);
        }
        if let Some(conn) = &self.connection {
            if let Some(id) = self.sni_reg_id.take() {
                let _ = conn.unregister_object(id);
            }
            if let Some(id) = self.menu_reg_id.take() {
                let _ = conn.unregister_object(id);
            }
        }
    }
}

fn map_menu_id_to_event(id: i32) -> Option<TrayEvent> {
    match id {
        1 => Some(TrayEvent::ToggleWindow),
        2 => Some(TrayEvent::ToggleStartup),
        3 => Some(TrayEvent::ToggleLandscape),
        4 => Some(TrayEvent::ToggleStealth),
        5 => Some(TrayEvent::ToggleMute),
        7 => Some(TrayEvent::CheckUpdates),
        8 => Some(TrayEvent::Quit),
        _ => None,
    }
}

fn menu_item_variant(id: i32, label: &str, checked: Option<bool>, enabled: bool) -> glib::Variant {
    let mut props = std::collections::HashMap::<String, glib::Variant>::new();
    props.insert("label".to_string(), label.to_variant());
    props.insert("enabled".to_string(), enabled.to_variant());
    props.insert("visible".to_string(), true.to_variant());
    if let Some(state) = checked {
        props.insert("toggle-type".to_string(), "checkmark".to_variant());
        props.insert("toggle-state".to_string(), if state { 1i32 } else { 0i32 }.to_variant());
    }
    let children: Vec<glib::Variant> = Vec::new();
    (id, props, children).to_variant()
}

fn build_dbusmenu_layout(
    snap: TrayStateSnapshot,
) -> (
    i32,
    std::collections::HashMap<String, glib::Variant>,
    Vec<glib::Variant>,
) {
    let mut root_props = std::collections::HashMap::<String, glib::Variant>::new();
    root_props.insert("children-display".to_string(), "submenu".to_variant());
    let children = vec![
        menu_item_variant(1, "Show / Hide iPhone Link GTK", None, true),
        menu_item_variant(2, "Launch on Startup", Some(snap.startup), true),
        menu_item_variant(3, "Landscape Mode", Some(snap.landscape), snap.mirror_active),
        menu_item_variant(4, "Stealth Dim", Some(snap.stealth), snap.mirror_active),
        menu_item_variant(5, "Mute PC Audio", Some(snap.muted), true),
        menu_item_variant(7, "Check for Updates", None, true),
        menu_item_variant(8, "Quit", None, true),
    ];
    (0, root_props, children)
}
