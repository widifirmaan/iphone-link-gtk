mod app;
mod backend;
mod ddi;
mod wifi;

use std::rc::Rc;

use gtk::prelude::*;
use gtk4 as gtk;
use libadwaita as adw;

fn main() {
    let app = adw::Application::builder()
        .application_id(app::APP_ID)
        .build();
    app.connect_startup(|_| {
        gtk::Window::set_default_icon_name(app::APP_ID);
        gtk::glib::set_application_name("iPhone Link");
    });
    app.connect_activate(|app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        let backend = Rc::new(backend::Backend::new());
        app::build(app, backend);
    });
    app.run();
}
