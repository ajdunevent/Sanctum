//! Picks the server address for the current network: the internal URL on a home
//! network, otherwise the external URL, then the Nabu Casa remote UI URL.

use gio::prelude::*;

use super::server::ServerUrl;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Endpoints {
    pub internal: Option<ServerUrl>,
    pub external: Option<ServerUrl>,
    pub remote_ui: Option<ServerUrl>,
    /// Wi-Fi SSIDs, NetworkManager connection names or interface names.
    pub home_networks: Vec<String>,
}

impl Endpoints {
    /// `primary` is the address used at sign-in and fills any gap. `None`
    /// when away from the home networks with only a private http address:
    /// another device can hold that address there and would receive the token.
    pub fn choose(&self, primary: &ServerUrl, networks: &Networks) -> Option<ServerUrl> {
        let at_home = networks
            .names
            .iter()
            .any(|network| self.home_networks.contains(network));
        let chosen = if at_home {
            self.internal.as_ref()
        } else {
            self.external.as_ref().or(self.remote_ui.as_ref())
        }
        .unwrap_or(primary);
        let away = networks.known && !self.home_networks.is_empty() && !at_home;
        (!(away && chosen.is_private_http())).then(|| chosen.clone())
    }
}

const NM_BUS: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";

/// The active connections' names. Empty when NetworkManager is unavailable.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Networks {
    /// Wi-Fi network names.
    pub ssids: Vec<String>,
    /// NetworkManager connection names, loopback left out.
    pub connections: Vec<String>,
    /// SSIDs, connection names such as "Home VPN", and interface names such
    /// as wg0, for matching against home networks.
    pub names: Vec<String>,
    /// False when NetworkManager could not be asked.
    pub known: bool,
}

pub async fn current_networks() -> Networks {
    match query_networks().await {
        Ok(networks) => networks,
        Err(err) => {
            log::debug!("Network lookup unavailable: {err}");
            Networks::default()
        }
    }
}

impl Networks {
    /// What "Add Current Network" adds: the Wi-Fi network, or the connection
    /// names when not on Wi-Fi.
    pub fn current(&self) -> &[String] {
        if self.ssids.is_empty() {
            &self.connections
        } else {
            &self.ssids
        }
    }
}

async fn query_networks() -> Result<Networks, glib::Error> {
    let bus = gio::bus_get_future(gio::BusType::System).await?;
    let active = property(&bus, NM_PATH, NM_BUS, "ActiveConnections").await?;
    let paths = active
        .get::<Vec<glib::variant::ObjectPath>>()
        .unwrap_or_default();

    let mut networks = Networks {
        known: true,
        ..Networks::default()
    };
    for path in paths {
        let iface = "org.freedesktop.NetworkManager.Connection.Active";
        if let Some(id) = property(&bus, path.as_str(), iface, "Id")
            .await
            .ok()
            .and_then(|id| id.get::<String>())
        {
            if id != "lo" {
                networks.connections.push(id.clone());
            }
            networks.names.push(id);
        }
        let devices = property(&bus, path.as_str(), iface, "Devices")
            .await
            .ok()
            .and_then(|devices| devices.get::<Vec<glib::variant::ObjectPath>>());
        for device in devices.unwrap_or_default() {
            if let Ok(name) = property(
                &bus,
                device.as_str(),
                "org.freedesktop.NetworkManager.Device",
                "Interface",
            )
            .await
            {
                networks.names.extend(name.get::<String>());
            }
        }
        // A connection can go away between these calls, which leaves out
        // its name alone.
        if let Some(ssid) = connection_ssid(&bus, path.as_str(), iface).await {
            networks.names.push(ssid.clone());
            networks.ssids.push(ssid);
        }
    }
    Ok(networks)
}

/// `None` for connections other than Wi-Fi.
async fn connection_ssid(bus: &gio::DBusConnection, path: &str, iface: &str) -> Option<String> {
    let kind = property(bus, path, iface, "Type").await.ok()?;
    if kind.get::<String>().as_deref() != Some("802-11-wireless") {
        return None;
    }
    // For Wi-Fi connections the specific object is the access point.
    let access_point = property(bus, path, iface, "SpecificObject")
        .await
        .ok()?
        .get::<glib::variant::ObjectPath>()?;
    let ssid = property(
        bus,
        access_point.as_str(),
        "org.freedesktop.NetworkManager.AccessPoint",
        "Ssid",
    )
    .await
    .ok()?
    .get::<Vec<u8>>()?;
    (!ssid.is_empty()).then(|| String::from_utf8_lossy(&ssid).into_owned())
}

async fn property(
    bus: &gio::DBusConnection,
    path: &str,
    interface: &str,
    name: &str,
) -> Result<glib::Variant, glib::Error> {
    let reply = bus
        .call_future(
            Some(NM_BUS),
            path,
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&(interface, name).to_variant()),
            Some(glib::VariantTy::new("(v)").expect("valid type string")),
            gio::DBusCallFlags::NONE,
            2000,
        )
        .await?;
    Ok(reply.child_value(0).as_variant().unwrap_or(reply))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(value: &str) -> ServerUrl {
        ServerUrl::parse(value).unwrap()
    }

    fn endpoints() -> Endpoints {
        Endpoints {
            internal: Some(url("http://ha.local:8123")),
            external: Some(url("https://ha.example.com")),
            remote_ui: Some(url("https://abc.ui.nabu.casa")),
            home_networks: vec!["Home".into()],
        }
    }

    fn on(names: &[&str]) -> Networks {
        Networks {
            names: names.iter().map(ToString::to_string).collect(),
            known: true,
            ..Networks::default()
        }
    }

    #[test]
    fn home_network_uses_internal() {
        let primary = url("http://10.0.0.2:8123");
        assert_eq!(
            endpoints().choose(&primary, &on(&["Guest", "Home"])),
            Some(url("http://ha.local:8123"))
        );
    }

    #[test]
    fn away_uses_external_then_remote_ui() {
        let primary = url("http://10.0.0.2:8123");
        let mut endpoints = endpoints();
        assert_eq!(
            endpoints.choose(&primary, &on(&["Cafe"])),
            Some(url("https://ha.example.com"))
        );
        endpoints.external = None;
        assert_eq!(
            endpoints.choose(&primary, &on(&[])),
            Some(url("https://abc.ui.nabu.casa"))
        );
    }

    #[test]
    fn primary_fills_gaps() {
        let primary = url("http://10.0.0.2:8123");
        assert_eq!(
            Endpoints::default().choose(&primary, &on(&["Home"])),
            Some(primary.clone())
        );
        let home_only = Endpoints {
            home_networks: vec!["Home".into()],
            ..Endpoints::default()
        };
        assert_eq!(
            home_only.choose(&primary, &on(&["Home"])),
            Some(primary.clone())
        );
    }

    #[test]
    fn private_http_stays_on_home_networks() {
        let home_only = Endpoints {
            home_networks: vec!["Home".into()],
            ..Endpoints::default()
        };
        let private = url("http://10.0.0.2:8123");
        assert_eq!(home_only.choose(&private, &on(&["Cafe"])), None);
        assert_eq!(home_only.choose(&private, &on(&[])), None);
        for safe in ["https://10.0.0.2:8123", "http://ha.example.com:8123"] {
            assert_eq!(
                home_only.choose(&url(safe), &on(&["Cafe"])),
                Some(url(safe))
            );
        }
        assert_eq!(
            home_only.choose(&private, &Networks::default()),
            Some(private.clone())
        );
    }
}
