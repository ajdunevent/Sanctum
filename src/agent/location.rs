//! Location from GeoClue through the location portal, sent to Home Assistant's
//! device tracker with `update_location`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use futures_channel::oneshot;
use futures_util::future::{Either, select};
use glib::prelude::*;
use serde_json::{Value, json};

use super::dbus::{self, PropertyMap};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const LOCATION: &str = "org.freedesktop.portal.Location";
/// Collects changes that come together, such as steps of the interval setting.
const SETTLE: Duration = Duration::from_millis(500);
const CLOSE_RETRY: Duration = Duration::from_secs(2);
const CLOSE_RETRY_MAX: Duration = Duration::from_secs(60);
const PORTAL_RETURN: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accuracy {
    City,
    Street,
    Exact,
}

impl Accuracy {
    pub fn from_setting(value: &str) -> Self {
        match value {
            "city" => Self::City,
            "exact" => Self::Exact,
            _ => Self::Street,
        }
    }

    /// The portal's levels: 2 city, 4 street, 5 exact.
    fn portal_level(self) -> u32 {
        match self {
            Self::City => 2,
            Self::Street => 4,
            Self::Exact => 5,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fix {
    pub latitude: f64,
    pub longitude: f64,
    pub accuracy: f64,
    pub altitude: Option<f64>,
    pub speed: Option<f64>,
    pub heading: Option<f64>,
}

impl Fix {
    /// Unknown values arrive as negative numbers, or -G_MAXDOUBLE for altitude.
    fn from_portal(location: &HashMap<String, glib::Variant>) -> Option<Self> {
        let known = |key: &str, min: f64| location.value::<f64>(key).filter(|v| *v >= min);
        Some(Self {
            latitude: location.value("Latitude")?,
            longitude: location.value("Longitude")?,
            accuracy: location.value::<f64>("Accuracy").unwrap_or(0.0).max(0.0),
            altitude: known("Altitude", -1.0e6),
            speed: known("Speed", 0.0),
            heading: known("Heading", 0.0),
        })
    }

    /// `update_location` data.
    pub fn payload(&self, battery: Option<i64>) -> Value {
        let mut data = json!({
            "gps": [self.latitude, self.longitude],
            "gps_accuracy": self.accuracy.round() as i64,
        });
        for (key, value) in [
            ("altitude", self.altitude),
            ("speed", self.speed),
            ("course", self.heading),
        ] {
            if let Some(value) = value {
                data[key] = json!(value.round() as i64);
            }
        }
        if let Some(battery) = battery {
            data["battery"] = json!(battery);
        }
        data
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Status {
    #[default]
    Off,
    Starting,
    Running,
    /// The portal refused or is missing; the text is shown in settings.
    Failed(String),
}

type FixHandler = Rc<dyn Fn(Fix)>;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Request {
    accuracy: Accuracy,
    interval_seconds: u32,
}

/// Holds one portal session. The portal keeps a listener for each session it
/// has closed, so sessions are reused where possible.
pub struct Tracker {
    wanted: Cell<Option<Request>>,
    /// Bumped by each change to what is wanted.
    revision: Cell<u64>,
    /// Ends the wait for an answer that is no longer wanted.
    changed: RefCell<Option<oneshot::Sender<()>>>,
    /// Set while `work` runs, the one place that opens and closes sessions.
    working: Cell<bool>,
    /// Known before the portal has answered, so that a session it creates
    /// after the call timed out is closed as well.
    session: RefCell<Option<String>>,
    unanswered: Cell<bool>,
    subscription: RefCell<Option<gio::SignalSubscription>>,
    portal_watch: RefCell<Option<gio::SignalSubscription>>,
    started_at: Cell<Option<Instant>>,
    status: RefCell<Status>,
    on_fix: FixHandler,
    on_status: Rc<dyn Fn()>,
}

impl Tracker {
    pub fn new(on_fix: impl Fn(Fix) + 'static, on_status: impl Fn() + 'static) -> Rc<Self> {
        Rc::new(Self {
            wanted: Cell::default(),
            revision: Cell::default(),
            changed: RefCell::default(),
            working: Cell::default(),
            session: RefCell::default(),
            unanswered: Cell::default(),
            subscription: RefCell::default(),
            portal_watch: RefCell::default(),
            started_at: Cell::default(),
            status: RefCell::default(),
            on_fix: Rc::new(on_fix),
            on_status: Rc::new(on_status),
        })
    }

    pub fn status(&self) -> Status {
        self.status.borrow().clone()
    }

    fn set_status(&self, status: Status) {
        if *self.status.borrow() != status {
            self.status.replace(status);
            (self.on_status)();
        }
    }

    pub fn stop(self: &Rc<Self>) {
        self.set_status(Status::Off);
        if self.wanted.take().is_some() {
            self.update();
        }
    }

    /// Keeps a session that already matches.
    pub fn start(self: &Rc<Self>, accuracy: Accuracy, interval_seconds: u32) {
        let request = Request {
            accuracy,
            interval_seconds,
        };
        let failed = matches!(*self.status.borrow(), Status::Failed(_));
        if self.wanted.replace(Some(request)) != Some(request) || failed {
            self.update();
        }
    }

    /// Opens a new session for a fresh fix, unless the current one works and is
    /// newer than `min_age`.
    pub fn refresh(self: &Rc<Self>, min_age: Duration) {
        let recent = self
            .started_at
            .get()
            .is_some_and(|started| started.elapsed() < min_age);
        let failed = matches!(*self.status.borrow(), Status::Failed(_));
        if self.wanted.get().is_some() && (failed || !recent) {
            self.update();
        }
    }

    fn update(self: &Rc<Self>) {
        self.revision.set(self.revision.get() + 1);
        self.subscription.replace(None);
        if self.wanted.get().is_some() {
            self.started_at.set(Some(Instant::now()));
            self.set_status(Status::Starting);
        }
        if let Some(changed) = self.changed.take() {
            let _ = changed.send(());
        }
        if !self.working.replace(true) {
            let this = self.clone();
            glib::spawn_future_local(async move {
                this.work().await;
                this.working.set(false);
            });
        }
    }

    async fn work(self: &Rc<Self>) {
        let mut retried = None;
        loop {
            let revision = self.revision.get();
            let is_current = || self.revision.get() == revision;
            self.close_session().await;
            if let Some(request) = self.wanted.get() {
                glib::timeout_future(SETTLE).await;
                if !is_current() {
                    continue;
                }
                let result = self.open_session(request).await;
                if !is_current() {
                    continue;
                }
                match result {
                    Ok(()) => self.set_status(Status::Running),
                    Err(message) => {
                        log::info!("Location unavailable: {message}");
                        self.subscription.replace(None);
                        self.set_status(Status::Failed(message));
                        let hung = self.unanswered.get();
                        self.close_session().await;
                        if hung && is_current() && retried.replace(revision) != Some(revision) {
                            self.set_status(Status::Starting);
                            continue;
                        }
                    }
                }
            }
            if is_current() {
                return;
            }
        }
    }

    /// Returns once the portal has answered, so that sessions do not pile up
    /// behind a portal that hangs.
    async fn close_session(&self) {
        let Some(session) = self.session.take() else {
            return;
        };
        let Some(bus) = dbus::session().await else {
            return;
        };
        let mut unanswered = self.unanswered.take();
        let mut delay = CLOSE_RETRY;
        loop {
            let result = dbus::call(
                &bus,
                PORTAL,
                &session,
                "org.freedesktop.portal.Session",
                "Close",
                None,
            )
            .await;
            match result {
                Ok(_) => return,
                Err(err) if timed_out(&err) => {
                    unanswered = true;
                    glib::timeout_future(delay).await;
                    delay = (delay * 2).min(CLOSE_RETRY_MAX);
                }
                // A portal that has just recovered can answer this call before
                // it creates the session, so the call is repeated once.
                Err(_) if unanswered => {
                    unanswered = false;
                    glib::timeout_future(CLOSE_RETRY).await;
                }
                Err(err) => {
                    log::debug!("Closing the location session: {err}");
                    return;
                }
            }
        }
    }

    async fn open_session(self: &Rc<Self>, request: Request) -> Result<(), String> {
        let bus = dbus::session()
            .await
            .ok_or_else(|| "no session bus".to_owned())?;
        self.watch_portal(&bus);
        let sender = bus
            .unique_name()
            .map(|name| name.trim_start_matches(':').replace('.', "_"))
            .unwrap_or_default();

        let session_token = token();
        let session = format!("{PORTAL_PATH}/session/{sender}/{session_token}");
        self.session.replace(Some(session.clone()));
        let (changed, mut was_changed) = oneshot::channel();
        self.changed.replace(Some(changed));
        let options = glib::VariantDict::new(None);
        options.insert("session_handle_token", session_token);
        options.insert("distance-threshold", 0u32);
        options.insert("time-threshold", request.interval_seconds);
        options.insert("accuracy", request.accuracy.portal_level());
        dbus::call(
            &bus,
            PORTAL,
            PORTAL_PATH,
            LOCATION,
            "CreateSession",
            // A Variant inside a Rust tuple would be boxed as `v`, so the
            // `(a{sv})` arguments are built from parts.
            Some(glib::Variant::tuple_from_iter([options.end()])),
        )
        .await
        .map_err(|err| self.call_failed(&err))?;

        if was_changed.try_recv() != Ok(None) {
            return Err("no longer wanted".to_owned());
        }
        let on_fix = self.on_fix.clone();
        let session_path = session.clone();
        self.subscription.replace(Some(bus.subscribe_to_signal(
            Some(PORTAL),
            Some(LOCATION),
            Some("LocationUpdated"),
            Some(PORTAL_PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                let parameters = signal.parameters;
                if parameters.child_value(0).str() != Some(session_path.as_str()) {
                    return;
                }
                let location = parameters
                    .child_value(1)
                    .get::<HashMap<String, glib::Variant>>();
                if let Some(fix) = location.as_ref().and_then(Fix::from_portal) {
                    on_fix(fix);
                }
            },
        )));

        // The Response signal can arrive before Start returns, so the request
        // path is predicted and watched first.
        let handle_token = token();
        let request = format!("{PORTAL_PATH}/request/{sender}/{handle_token}");
        let (response_sender, response) = oneshot::channel::<u32>();
        let response_sender = RefCell::new(Some(response_sender));
        let _watch = bus.subscribe_to_signal(
            Some(PORTAL),
            Some("org.freedesktop.portal.Request"),
            Some("Response"),
            Some(&request),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let (Some(code), Some(sender)) = (
                    signal.parameters.child_value(0).get::<u32>(),
                    response_sender.take(),
                ) {
                    let _ = sender.send(code);
                }
            },
        );
        let options = glib::VariantDict::new(None);
        options.insert("handle_token", handle_token);
        dbus::call(
            &bus,
            PORTAL,
            PORTAL_PATH,
            LOCATION,
            "Start",
            Some(glib::Variant::tuple_from_iter([
                glib::variant::ObjectPath::try_from(session)
                    .map_err(|_| "unexpected portal reply".to_owned())?
                    .to_variant(),
                "".to_variant(),
                options.end(),
            ])),
        )
        .await
        .map_err(|err| self.call_failed(&err))?;
        // The user can take any time to answer the permission dialog.
        match select(response, was_changed).await {
            Either::Left((Ok(0), _)) => Ok(()),
            Either::Left((Ok(1), _)) => Err("Location access was denied".to_owned()),
            _ => Err("Location is unavailable".to_owned()),
        }
    }

    fn call_failed(&self, err: &glib::Error) -> String {
        self.unanswered.set(timed_out(err));
        err.message().to_owned()
    }

    /// A restarted portal has lost the session and says nothing about it.
    fn watch_portal(self: &Rc<Self>, bus: &gio::DBusConnection) {
        if self.portal_watch.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.portal_watch.replace(Some(bus.subscribe_to_signal(
            Some("org.freedesktop.DBus"),
            Some("org.freedesktop.DBus"),
            Some("NameOwnerChanged"),
            Some("/org/freedesktop/DBus"),
            Some(PORTAL),
            gio::DBusSignalFlags::NONE,
            move |signal| {
                let lost = signal.parameters.child_value(2).str() == Some("");
                let weak = weak.clone();
                if lost {
                    glib::timeout_add_local_once(PORTAL_RETURN, move || {
                        if let Some(tracker) = weak.upgrade()
                            && tracker.wanted.get().is_some()
                        {
                            log::info!("The portal restarted; starting location again");
                            tracker.update();
                        }
                    });
                }
            },
        )));
    }
}

fn timed_out(err: &glib::Error) -> bool {
    err.matches(gio::IOErrorEnum::TimedOut)
        || err.matches(gio::DBusError::NoReply)
        || err.matches(gio::DBusError::Timeout)
}

fn token() -> String {
    format!("sanctum{}", glib::random_int())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_fix_payload() {
        let mut location = HashMap::new();
        location.insert("Latitude".to_owned(), 41.88.to_variant());
        location.insert("Longitude".to_owned(), (-87.63).to_variant());
        location.insert("Accuracy".to_owned(), 12.4.to_variant());
        location.insert("Altitude".to_owned(), f64::MIN.to_variant());
        location.insert("Speed".to_owned(), (-1.0).to_variant());
        location.insert("Heading".to_owned(), 90.0.to_variant());
        let fix = Fix::from_portal(&location).unwrap();
        let payload = fix.payload(Some(80));
        assert_eq!(payload["gps"], json!([41.88, -87.63]));
        assert_eq!(payload["gps_accuracy"], 12);
        assert_eq!(payload["course"], 90);
        assert_eq!(payload["battery"], 80);
        assert!(payload.get("altitude").is_none());
        assert!(payload.get("speed").is_none());
    }
}
