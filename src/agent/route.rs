//! The connection that reaches Home Assistant. NetworkManager's primary
//! connection can be a different one, as with mobile data next to a Wi-Fi
//! network that has IPv6 only.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

use gio::prelude::*;

use super::dbus;
use super::network::{MANAGER_PATH, NETWORK_MANAGER, object_path};
use crate::ha::ServerUrl;

const DEVICE: &str = "org.freedesktop.NetworkManager.Device";

/// The D-Bus path of the active connection on the way to `server`. `None`
/// when the server has no route or NetworkManager does not know the device.
pub async fn connection_to(system: &gio::DBusConnection, server: &ServerUrl) -> Option<String> {
    let interface = addresses(server)
        .await
        .into_iter()
        .find_map(interface_for)?;
    let reply = dbus::call(
        system,
        NETWORK_MANAGER,
        MANAGER_PATH,
        NETWORK_MANAGER,
        "GetDeviceByIpIface",
        Some((interface,).to_variant()),
    )
    .await
    .ok()?;
    let device = reply.child_value(0).str()?.to_owned();
    let properties = dbus::properties(system, NETWORK_MANAGER, &device, DEVICE).await?;
    object_path(&properties, "ActiveConnection")
}

async fn addresses(server: &ServerUrl) -> Vec<IpAddr> {
    let host = server.host().trim_matches(['[', ']']);
    if let Ok(address) = host.parse() {
        return vec![address];
    }
    gio::Resolver::default()
        .lookup_by_name_future(host)
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|address| address.to_string().parse().ok())
        .collect()
}

/// Connecting a UDP socket sends nothing; the kernel picks the route and
/// binds the socket to an address of its interface.
fn interface_for(target: IpAddr) -> Option<String> {
    let any: IpAddr = match target {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind(SocketAddr::new(any, 0)).ok()?;
    socket.connect(SocketAddr::new(target, 443)).ok()?;
    interface_with(socket.local_addr().ok()?.ip())
}

fn interface_with(address: IpAddr) -> Option<String> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `list` is a valid place for the result, which is freed below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }
    let mut found = None;
    let mut next = list;
    // SAFETY: the entries stay valid until freeifaddrs, their names are C
    // strings, and an address is read as the type its family names.
    unsafe {
        while let Some(entry) = next.as_ref() {
            next = entry.ifa_next;
            let Some(family) = entry.ifa_addr.as_ref().map(|a| i32::from(a.sa_family)) else {
                continue;
            };
            let own = match family {
                libc::AF_INET => {
                    let v4 = &*entry.ifa_addr.cast::<libc::sockaddr_in>();
                    IpAddr::from(Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr)))
                }
                libc::AF_INET6 => {
                    let v6 = &*entry.ifa_addr.cast::<libc::sockaddr_in6>();
                    IpAddr::from(v6.sin6_addr.s6_addr)
                }
                _ => continue,
            };
            if own == address {
                let name = std::ffi::CStr::from_ptr(entry.ifa_name);
                found = Some(name.to_string_lossy().into_owned());
                break;
            }
        }
        libc::freeifaddrs(list);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_loopback_interface() {
        assert_eq!(
            interface_for(Ipv4Addr::LOCALHOST.into()).as_deref(),
            Some("lo")
        );
    }

    #[test]
    fn unknown_addresses_have_no_interface() {
        assert_eq!(interface_with("192.0.2.1".parse().unwrap()), None);
    }
}
