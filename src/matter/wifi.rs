//! Wi-Fi networks for a device to join, from the phone's own scan, and the
//! passwords saved for them.

use std::collections::HashMap;

use crate::agent::dbus::{self, PropertyMap};
use crate::agent::network::NETWORK_MANAGER;

const MANAGER_PATH: &str = "/org/freedesktop/NetworkManager";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const ACCESS_POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const DEVICE_TYPE_WIFI: u32 = 2;

#[derive(Clone, Debug, PartialEq)]
pub struct Network {
    pub ssid: Vec<u8>,
    pub name: String,
    pub strength: u8,
    /// Most Matter Wi-Fi devices only join 2.4 GHz networks.
    pub two_ghz: bool,
    pub secured: bool,
    pub current: bool,
}

/// Networks the phone sees: the current one first, then those with a
/// 2.4 GHz access point, then by signal.
pub async fn networks() -> Vec<Network> {
    let Some(system) = dbus::system().await else {
        return Vec::new();
    };
    let devices = dbus::call(
        &system,
        NETWORK_MANAGER,
        MANAGER_PATH,
        NETWORK_MANAGER,
        "GetDevices",
        None,
    )
    .await
    .ok()
    .and_then(|reply| reply.child_value(0).get::<Vec<glib::variant::ObjectPath>>())
    .unwrap_or_default();

    let mut found: Vec<Network> = Vec::new();
    for device in devices {
        let path = device.as_str();
        let Some(props) = dbus::properties(&system, NETWORK_MANAGER, path, DEVICE).await else {
            continue;
        };
        if props.value::<u32>("DeviceType") != Some(DEVICE_TYPE_WIFI) {
            continue;
        }
        let active = dbus::properties(&system, NETWORK_MANAGER, path, WIRELESS)
            .await
            .and_then(|wireless| wireless.value::<glib::variant::ObjectPath>("ActiveAccessPoint"))
            .map(|ap| ap.as_str().to_owned());
        let points = dbus::call(
            &system,
            NETWORK_MANAGER,
            path,
            WIRELESS,
            "GetAllAccessPoints",
            None,
        )
        .await
        .ok()
        .and_then(|reply| reply.child_value(0).get::<Vec<glib::variant::ObjectPath>>())
        .unwrap_or_default();
        for point in points {
            let Some(ap) =
                dbus::properties(&system, NETWORK_MANAGER, point.as_str(), ACCESS_POINT).await
            else {
                continue;
            };
            let ssid = ap.value::<Vec<u8>>("Ssid").unwrap_or_default();
            if ssid.is_empty() {
                continue;
            }
            let secured = ap.value::<u32>("Flags").unwrap_or(0) != 0
                || ap.value::<u32>("WpaFlags").unwrap_or(0) != 0
                || ap.value::<u32>("RsnFlags").unwrap_or(0) != 0;
            merge(
                &mut found,
                Network {
                    name: dbus::bytes_to_string(&ssid),
                    ssid,
                    strength: ap.value::<u8>("Strength").unwrap_or(0),
                    two_ghz: ap.value::<u32>("Frequency").unwrap_or(0) < 3000,
                    secured,
                    current: active.as_deref() == Some(point.as_str()),
                },
            );
        }
    }
    sort(&mut found);
    found
}

/// Whether the phone has a Wi-Fi or wired connection, which commissioning
/// needs to reach the device on the local network. `None` when
/// NetworkManager cannot be read.
pub async fn on_local_network() -> Option<bool> {
    let system = dbus::system().await?;
    let manager = dbus::properties(&system, NETWORK_MANAGER, MANAGER_PATH, NETWORK_MANAGER).await?;
    let active = manager
        .value::<Vec<glib::variant::ObjectPath>>("ActiveConnections")
        .unwrap_or_default();
    for path in active {
        let kind = dbus::properties(&system, NETWORK_MANAGER, path.as_str(), ACTIVE)
            .await
            .and_then(|props| props.value::<String>("Type"));
        if matches!(kind.as_deref(), Some("802-11-wireless" | "802-3-ethernet")) {
            return Some(true);
        }
    }
    Some(false)
}

/// Access points of one network are combined into one entry.
fn merge(found: &mut Vec<Network>, network: Network) {
    match found.iter_mut().find(|known| known.ssid == network.ssid) {
        Some(known) => {
            known.strength = known.strength.max(network.strength);
            known.two_ghz |= network.two_ghz;
            known.secured |= network.secured;
            known.current |= network.current;
        }
        None => found.push(network),
    }
}

fn sort(networks: &mut [Network]) {
    networks.sort_by(|a, b| {
        b.current
            .cmp(&a.current)
            .then(b.two_ghz.cmp(&a.two_ghz))
            .then(b.strength.cmp(&a.strength))
            .then_with(|| a.name.cmp(&b.name))
    });
}

const SCHEMA_NAME: &str = "net.dunevent.Sanctum.WiFi";
const ATTR_SSID: &str = "ssid";

fn schema() -> libsecret::Schema {
    let mut attributes = HashMap::new();
    attributes.insert(ATTR_SSID, libsecret::SchemaAttributeType::String);
    libsecret::Schema::new(SCHEMA_NAME, libsecret::SchemaFlags::NONE, attributes)
}

pub async fn saved_password(name: &str) -> Option<String> {
    libsecret::password_lookup_future(Some(&schema()), HashMap::from([(ATTR_SSID, name)]))
        .await
        .inspect_err(|err| log::warn!("Could not read a saved Wi-Fi password: {err}"))
        .ok()
        .flatten()
        .map(|password| password.to_string())
}

pub async fn save_password(name: &str, password: &str) {
    let label = format!("Sanctum: Wi-Fi password for {name}");
    if let Err(err) = libsecret::password_store_future(
        Some(&schema()),
        HashMap::from([(ATTR_SSID, name)]),
        None,
        &label,
        password,
    )
    .await
    {
        log::warn!("Could not save the Wi-Fi password: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn network(name: &str, strength: u8, two_ghz: bool, current: bool) -> Network {
        Network {
            ssid: name.as_bytes().to_vec(),
            name: name.into(),
            strength,
            two_ghz,
            secured: true,
            current,
        }
    }

    #[test]
    fn merges_and_orders() {
        let mut found = Vec::new();
        merge(&mut found, network("home", 40, false, false));
        merge(&mut found, network("home", 70, true, true));
        merge(&mut found, network("cafe", 90, false, false));
        merge(&mut found, network("iot", 20, true, false));
        sort(&mut found);
        let names: Vec<_> = found.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["home", "iot", "cafe"]);
        assert_eq!(found[0].strength, 70);
        assert!(found[0].two_ghz && found[0].current);
    }
}
