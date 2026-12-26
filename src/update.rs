//! An update leaves the running service in place, so it is replaced by the
//! installed version. The Flatpak portal starts that version, which a
//! sandboxed process cannot do itself.

use std::rc::Rc;

use gio::prelude::*;
use serde::{Deserialize, Serialize};

const PORTAL: &str = "org.freedesktop.portal.Flatpak";
const PORTAL_PATH: &str = "/org/freedesktop/portal/Flatpak";
/// Created by Flatpak in the running version's files once another is
/// installed.
const UPDATED: &str = "/app/.updated";
const SPAWN_LATEST_VERSION: u32 = 1 << 1;
const TIMEOUT_MS: i32 = 10_000;

/// Marks a service started to replace the running one. Its value is a
/// `Handover`. A later version reads what an earlier one wrote, so names and
/// meanings stay as they are.
const TAKE_OVER: &str = "--take-over=";

/// What the replaced service knows that is stored nowhere else.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Handover {
    /// Failed attempts to register the device again.
    pub registration_failures: usize,
    /// Unix seconds of the last reported location.
    pub location_sent_at: i64,
}

impl Handover {
    fn to_argument(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        format!("{TAKE_OVER}{json}")
    }

    fn from_argument(argument: &str) -> Option<Self> {
        let json = argument.strip_prefix(TAKE_OVER)?;
        Some(serde_json::from_str(json).unwrap_or_default())
    }

    /// `None` for a service that was not started to replace another.
    pub fn from_arguments() -> Option<Self> {
        std::env::args().find_map(|argument| Self::from_argument(&argument))
    }
}

/// `1.2.3` as numbers; a suffix such as `-devel` is ignored.
fn parse_version(version: &str) -> Vec<u32> {
    version
        .split('.')
        .map(|part| {
            let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().unwrap_or(0)
        })
        .collect()
}

pub fn is_older(version: &str, than: &str) -> bool {
    parse_version(version) < parse_version(than)
}

fn is_sandboxed() -> bool {
    crate::control::sandbox::Policy::current().sandboxed
}

/// Runs `on_update` once another version is installed, until the monitor is
/// dropped. `None` outside Flatpak. The portal's update monitor is not used:
/// it goes to the network every 30 minutes and skips metered connections.
pub fn watch(on_update: impl Fn() + 'static) -> Option<gio::FileMonitor> {
    if !is_sandboxed() {
        return None;
    }
    let marker = gio::File::for_path(UPDATED);
    let check = {
        let marker = marker.clone();
        move || {
            if marker.query_exists(gio::Cancellable::NONE) {
                on_update();
            }
        }
    };
    let check = Rc::new(check);
    let monitor = marker
        .monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
        .inspect_err(|err| log::warn!("Updates are not watched for: {err}"))
        .ok()?;
    monitor.connect_changed({
        let check = check.clone();
        move |_, _, _, _| check()
    });
    // For an update from before the watch started.
    check();
    Some(monitor)
}

/// Starts the installed service in place of the one named in D-Bus.
pub async fn start_installed(handover: &Handover) -> Result<(), glib::Error> {
    let argument = handover.to_argument();
    if !is_sandboxed() {
        return gio::Subprocess::newv(
            &["sanctum-service".as_ref(), argument.as_ref()],
            gio::SubprocessFlags::NONE,
        )
        .map(drop);
    }
    // Byte strings with a terminating zero.
    let bytes = |text: &str| [text.as_bytes(), &[0]].concat().to_variant();
    let empty = |kind: &str| {
        glib::Variant::parse(Some(glib::VariantTy::new(kind).expect("valid type")), "{}")
            .expect("an empty dictionary")
    };
    let parameters = glib::Variant::tuple_from_iter([
        bytes("/"),
        glib::Variant::array_from_iter_with_type(
            glib::VariantTy::BYTE_STRING,
            [bytes("sanctum-service"), bytes(&argument)],
        ),
        empty("a{uh}"),
        empty("a{ss}"),
        SPAWN_LATEST_VERSION.to_variant(),
        glib::VariantDict::new(None).end(),
    ]);
    let bus = gio::bus_get_future(gio::BusType::Session).await?;
    call(&bus, "Spawn", &parameters).await.map(drop)
}

async fn call(
    bus: &gio::DBusConnection,
    method: &str,
    parameters: &glib::Variant,
) -> Result<glib::Variant, glib::Error> {
    bus.call_future(
        Some(PORTAL),
        PORTAL_PATH,
        PORTAL,
        method,
        Some(parameters),
        None,
        gio::DBusCallFlags::NONE,
        TIMEOUT_MS,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_older("1.2.2", "1.2.3"));
        assert!(is_older("0.1.9", "0.1.10"));
        assert!(!is_older("0.1.10", "0.1.9"));
        assert!(!is_older("1.2.3", "1.2.3"));
        assert!(!is_older("1.3.0", "1.2.3-devel"));
        assert!(!is_older("1.2.3-devel", "1.2.3"));
    }

    #[test]
    fn hands_over() {
        let handover = Handover {
            registration_failures: 5,
            location_sent_at: 1_700_000_000,
        };
        assert_eq!(
            Handover::from_argument(&handover.to_argument()),
            Some(handover)
        );
        assert_eq!(Handover::from_argument("--gapplication-service"), None);
        // From a version that knows more or fewer values.
        assert_eq!(
            Handover::from_argument(r#"--take-over={"registration_failures":2,"new":true}"#),
            Some(Handover {
                registration_failures: 2,
                ..Handover::default()
            })
        );
        assert_eq!(
            Handover::from_argument("--take-over="),
            Some(Handover::default())
        );
    }
}
