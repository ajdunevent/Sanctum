//! The window app's connection to `sanctum-service`: starting it, telling it
//! the sign-in changed, and following the states it exports.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;

use crate::agent::{Snapshot, dbus};
use crate::config::VERSION;
use crate::service::{self, action};
use crate::update;

type Handler = Rc<dyn Fn()>;

#[derive(Default)]
pub struct ServiceLink {
    group: RefCell<Option<gio::DBusActionGroup>>,
    handlers: RefCell<Vec<(usize, Handler)>>,
    next_handler: Cell<usize>,
    watching: Cell<bool>,
}

impl ServiceLink {
    pub fn new() -> Rc<Self> {
        Rc::default()
    }

    /// Follows the service while it is on the bus. A new process gets a new
    /// action group, so no state from an earlier one is kept.
    pub fn watch(self: &Rc<Self>) {
        if self.watching.replace(true) {
            return;
        }
        let id = service::id();
        let weak = Rc::downgrade(self);
        let appeared = move |connection: gio::DBusConnection, name: &str, _: &str| {
            let Some(this) = weak.upgrade() else {
                return;
            };
            let group =
                gio::DBusActionGroup::get(&connection, Some(name), &service::object_path(name));
            let changed = Rc::downgrade(&this);
            group.connect_action_state_changed(None, move |_, _, _| {
                if let Some(this) = changed.upgrade() {
                    this.emit_changed();
                }
            });
            let added = Rc::downgrade(&this);
            group.connect_action_added(None, move |_, _| {
                if let Some(this) = added.upgrade() {
                    this.emit_changed();
                }
            });
            // Listing makes the group fetch the actions and their states.
            let _ = group.list_actions();
            this.group.replace(Some(group));
            this.emit_changed();
        };
        let weak = Rc::downgrade(self);
        let vanished = move |_: gio::DBusConnection, _: &str| {
            if let Some(this) = weak.upgrade()
                && this.group.take().is_some()
            {
                this.emit_changed();
            }
        };
        // The watch lasts as long as the process.
        let _ = gio::bus_watch_name(
            gio::BusType::Session,
            &id,
            gio::BusNameWatcherFlags::NONE,
            appeared,
            vanished,
        );
    }

    /// Runs `f` when the service appears or goes, or a state changes.
    pub fn connect_changed(&self, f: impl Fn() + 'static) -> usize {
        let id = self.next_handler.get();
        self.next_handler.set(id + 1);
        self.handlers.borrow_mut().push((id, Rc::new(f)));
        id
    }

    pub fn disconnect(&self, id: usize) {
        self.handlers
            .borrow_mut()
            .retain(|(handler, _)| *handler != id);
    }

    fn emit_changed(&self) {
        let handlers: Vec<Handler> = self
            .handlers
            .borrow()
            .iter()
            .map(|(_, f)| f.clone())
            .collect();
        for handler in handlers {
            handler();
        }
    }

    fn state(&self, name: &str) -> Option<glib::Variant> {
        self.group.borrow().as_ref()?.action_state(name)
    }

    pub fn registration_alert(&self) -> bool {
        self.state(action::REGISTRATION_ALERT)
            .and_then(|state| state.get::<bool>())
            .unwrap_or(false)
    }

    pub fn snapshot(&self) -> Snapshot {
        self.state(action::SENSORS)
            .and_then(|state| state.get::<String>())
            .map(|json| Snapshot::from_json(&json))
            .unwrap_or_default()
    }

    /// Starts the service if needed. It reads the sign-in when it starts. One
    /// left running by an update is replaced.
    pub fn ensure(&self) {
        glib::spawn_future_local(async {
            match running_version().await {
                Running::Current => {}
                Running::Outdated => {
                    log::info!("The service is from an earlier version");
                    call_future(
                        "org.gtk.Actions",
                        "Activate",
                        activate_parameters(action::REPLACE),
                        false,
                    )
                    .await;
                }
                Running::Unversioned => {
                    log::info!("The service is from before 1.2.3; restarting it");
                    quit_and_wait().await;
                }
            }
            call_future(
                "org.freedesktop.Application",
                "Activate",
                glib::Variant::tuple_from_iter([platform_data()]),
                true,
            )
            .await;
        });
    }

    /// Makes the service read the sign-in again, starting it if needed. It
    /// stops itself when the device is no longer signed in as a companion.
    pub fn reload(&self) {
        activate(action::RELOAD, true);
    }

    /// Stops the service if it is running. Awaited before the window app
    /// quits, which would otherwise drop the call.
    pub async fn quit(&self) {
        call_future(
            "org.gtk.Actions",
            "Activate",
            activate_parameters(action::QUIT),
            false,
        )
        .await;
    }
}

enum Running {
    /// Includes a newer service, as when this window was open during an
    /// update, and none at all.
    Current,
    Outdated,
    /// Before 1.2.3 the service had no version to report.
    Unversioned,
}

async fn running_version() -> Running {
    let Ok(connection) = gio::bus_get_future(gio::BusType::Session).await else {
        return Running::Current;
    };
    let id = service::id();
    if !dbus::has_owner(&connection, &id).await {
        return Running::Current;
    }
    let reply = dbus::call(
        &connection,
        &id,
        &service::object_path(&id),
        "org.gtk.Actions",
        "Describe",
        Some((action::VERSION,).to_variant()),
    )
    .await;
    // The reply is ((enabled, parameter type, [state])).
    let version = match reply {
        Ok(reply) => reply
            .child_value(0)
            .child_value(2)
            .try_child_value(0)
            .and_then(|state| state.as_variant())
            .and_then(|state| state.get::<String>()),
        // It quit in the meantime.
        Err(_) if !dbus::has_owner(&connection, &id).await => return Running::Current,
        Err(_) => None,
    };
    match version {
        Some(version) if update::is_older(&version, VERSION) => Running::Outdated,
        Some(_) => Running::Current,
        None => Running::Unversioned,
    }
}

async fn quit_and_wait() {
    call_future(
        "org.gtk.Actions",
        "Activate",
        activate_parameters(action::QUIT),
        false,
    )
    .await;
    let Ok(connection) = gio::bus_get_future(gio::BusType::Session).await else {
        return;
    };
    let id = service::id();
    for _ in 0..50 {
        if !dbus::has_owner(&connection, &id).await {
            return;
        }
        glib::timeout_future(std::time::Duration::from_millis(100)).await;
    }
    log::warn!("The earlier service did not quit");
}

fn activate(name: &str, start: bool) {
    call(
        "org.gtk.Actions",
        "Activate",
        activate_parameters(name),
        start,
    );
}

fn activate_parameters(name: &str) -> glib::Variant {
    let no_parameter: Vec<glib::Variant> = Vec::new();
    glib::Variant::tuple_from_iter([
        name.to_variant(),
        no_parameter.to_variant(),
        platform_data(),
    ])
}

/// An empty `a{sv}`.
fn platform_data() -> glib::Variant {
    glib::VariantDict::new(None).end()
}

/// `start` lets D-Bus start the service. Where it cannot, as in a development
/// build that is not installed, the service is started as a child process.
fn call(interface: &'static str, method: &'static str, parameters: glib::Variant, start: bool) {
    glib::spawn_future_local(call_future(interface, method, parameters, start));
}

async fn call_future(
    interface: &'static str,
    method: &'static str,
    parameters: glib::Variant,
    start: bool,
) {
    let connection = match gio::bus_get_future(gio::BusType::Session).await {
        Ok(connection) => connection,
        Err(err) => {
            log::warn!("No session bus for the service: {err}");
            return;
        }
    };
    let id = service::id();
    let flags = if start {
        gio::DBusCallFlags::NONE
    } else {
        gio::DBusCallFlags::NO_AUTO_START
    };
    let result = connection
        .call_future(
            Some(&id),
            &service::object_path(&id),
            interface,
            method,
            Some(&parameters),
            None,
            flags,
            -1,
        )
        .await;
    match result {
        Ok(_) => {}
        Err(err) if start && err.matches(gio::DBusError::ServiceUnknown) => {
            log::info!("Starting sanctum-service directly: {err}");
            if let Err(err) =
                gio::Subprocess::newv(&["sanctum-service".as_ref()], gio::SubprocessFlags::NONE)
            {
                log::warn!("Could not start sanctum-service: {err}");
            }
        }
        Err(err) if !start => log::debug!("Service not running for {method}: {err}"),
        Err(err) => log::warn!("Could not reach sanctum-service: {err}"),
    }
}
