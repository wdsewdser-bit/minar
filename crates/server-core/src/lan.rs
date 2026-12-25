//! The addresses of this computer in the local network, and the hosts and origins that they add.
//!
//! Only private IPv4 addresses (RFC 1918) count: plain http on a public address is never allowed.

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

/// Whether a host is a private address: 10/8, 172.16/12 or 192.168/16.
pub fn is_private_lan_host(host: &str) -> bool {
    host.parse::<Ipv4Addr>().map(|ip| ip.is_private() && !ip.is_loopback()).unwrap_or(false)
}

/// Listens on a LAN address as soon as that works, and tries again until then: a network can come up late. Returns
/// `None` when the server stops first. `report` gets a reason once, and again only when it is a different one.
pub async fn bind_when_available(
    addr: SocketAddr,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    report: impl FnMut(&std::io::Error),
) -> Option<tokio::net::TcpListener> {
    retry_bind(stop, std::time::Duration::from_secs(10), || tokio::net::TcpListener::bind(addr), report).await
}
async fn retry_bind<F, Fut>(
    stop: &mut tokio::sync::watch::Receiver<bool>,
    interval: std::time::Duration,
    mut bind: F,
    mut report: impl FnMut(&std::io::Error),
) -> Option<tokio::net::TcpListener>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<tokio::net::TcpListener>>,
{
    let mut reported = None;
    loop {
        if *stop.borrow() {
            return None;
        }
        match bind().await {
            Ok(listener) => return Some(listener),
            Err(error) if reported == Some(error.kind()) => {}
            Err(error) => {
                reported = Some(error.kind());
                report(&error);
            }
        }
        tokio::select! {
            _ = stop.wait_for(|stop| *stop) => return None,
            _ = tokio::time::sleep(interval) => {},
        }
    }
}

/// How well a phone reaches an address of this computer, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(windows, allow(dead_code, reason = "every address of Windows counts as Adapter"))]
enum Reach {
    /// This computer uses the address for the internet, so the router of the network is on that side.
    DefaultRoute,
    /// Another adapter: a second network, or the bridge of a virtual machine or a container.
    Adapter,
    /// A tunnel such as a VPN. The phone is hardly ever at its other end.
    Tunnel,
}

/// Home routers most often hand out 192.168/16.
fn rank(ip: Ipv4Addr) -> Option<u8> {
    if !ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
        return None;
    }
    Some(match ip.octets()[0] {
        192 => 0,
        10 => 1,
        _ => 2,
    })
}

/// All private IPv4 addresses of this computer. The first one is the best guess for a phone.
pub fn local_ipv4_addresses() -> Vec<Ipv4Addr> {
    best_first(platform_addresses())
}

fn best_first(found: Vec<(Reach, Ipv4Addr)>) -> Vec<Ipv4Addr> {
    let mut private: Vec<_> = found.into_iter().filter_map(|(reach, ip)| Some((reach, rank(ip)?, ip))).collect();
    private.sort_unstable();
    let mut seen = HashSet::new();
    private.into_iter().map(|(_, _, ip)| ip).filter(|ip| seen.insert(*ip)).collect()
}

/// The address in the QR code.
pub fn primary_lan_address() -> Option<Ipv4Addr> {
    local_ipv4_addresses().into_iter().next()
}

/// The host that requests to this address name.
pub fn host_for(ip: Ipv4Addr, port: u16) -> String {
    format!("{ip}:{port}")
}

/// The origin of the page that this address serves.
pub fn origin_for(ip: Ipv4Addr, port: u16) -> String {
    format!("http://{ip}:{port}")
}

/// The address of the page.
pub fn base_url(ip: Ipv4Addr, port: u16) -> String {
    origin_for(ip, port)
}

pub fn socket_for(ip: Ipv4Addr, port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(ip), port)
}

#[cfg(windows)]
fn platform_addresses() -> Vec<(Reach, Ipv4Addr)> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN};

    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 32 * 1024;
    let mut out = Vec::new();
    for _ in 0..4 {
        // A buffer of u64 keeps the structs aligned.
        let mut buf: Vec<u64> = vec![0; (size as usize).div_ceil(8)];
        let size_ref = &mut size;
        let rc = unsafe {
            GetAdaptersAddresses(AF_UNSPEC as u32, flags, std::ptr::null(), buf.as_mut_ptr().cast(), size_ref)
        };
        if rc == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if rc != 0 {
            break;
        }
        let mut adapter = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        while !adapter.is_null() {
            let node = unsafe { &*adapter };
            let mut unicast = node.FirstUnicastAddress;
            while !unicast.is_null() {
                let entry = unsafe { &*unicast };
                if !entry.Address.lpSockaddr.is_null() {
                    let sa = unsafe { &*(entry.Address.lpSockaddr as *const SOCKADDR_IN) };
                    if sa.sin_family == AF_INET {
                        let raw = unsafe { sa.sin_addr.S_un.S_addr };
                        out.push((Reach::Adapter, Ipv4Addr::from(raw.to_ne_bytes())));
                    }
                }
                unicast = entry.Next;
            }
            adapter = node.Next;
        }
        break;
    }
    out
}

#[cfg(unix)]
fn platform_addresses() -> Vec<(Reach, Ipv4Addr)> {
    let default_route = default_route_address();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: list is a valid place for the result.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return default_route.map(|ip| (Reach::DefaultRoute, ip)).into_iter().collect();
    }
    let mut out = Vec::new();
    let mut next = list;
    // SAFETY: the entries and what they point to stay valid until freeifaddrs.
    while let Some(entry) = unsafe { next.as_ref() } {
        next = entry.ifa_next;
        let has = |flag: libc::c_int| entry.ifa_flags as libc::c_int & flag != 0;
        // A bridge without a running container and an adapter without a cable are up, but not running.
        if has(libc::IFF_LOOPBACK) || !has(libc::IFF_UP) || !has(libc::IFF_RUNNING) {
            continue;
        }
        // SAFETY: an address is null or valid, and its family says what it is.
        let ip = unsafe {
            match entry.ifa_addr.as_ref() {
                Some(address) if libc::c_int::from(address.sa_family) == libc::AF_INET => {
                    let address = entry.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned();
                    Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr))
                }
                _ => continue,
            }
        };
        let reach = if has(libc::IFF_POINTOPOINT) {
            Reach::Tunnel
        } else if default_route == Some(ip) {
            Reach::DefaultRoute
        } else {
            Reach::Adapter
        };
        out.push((reach, ip));
    }
    // SAFETY: list comes from getifaddrs, and nothing uses it any more.
    unsafe { libc::freeifaddrs(list) };
    out
}

/// The address that this computer uses for the internet. Nothing is sent: connect only chooses the route.
#[cfg(any(unix, test))]
fn default_route_address() -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(address) => Some(*address.ip()),
        SocketAddr::V6(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_address_is_tried_until_it_works_and_every_new_reason_is_reported_once() {
        use std::io::ErrorKind::{AddrInUse, AddrNotAvailable};
        let (_stop, mut rx) = tokio::sync::watch::channel(false);
        let mut attempts = [AddrNotAvailable, AddrNotAvailable, AddrInUse, AddrInUse, AddrInUse].into_iter();
        let mut reported = Vec::new();
        let listener = retry_bind(
            &mut rx,
            std::time::Duration::from_millis(1),
            || {
                let failure = attempts.next();
                async move {
                    match failure {
                        Some(kind) => Err(std::io::Error::from(kind)),
                        None => tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await,
                    }
                }
            },
            |error| reported.push(error.kind()),
        )
        .await
        .unwrap();
        assert!(listener.local_addr().unwrap().ip().is_loopback());
        assert_eq!(reported, [AddrNotAvailable, AddrInUse]);
    }

    #[tokio::test]
    async fn a_server_that_stops_does_not_wait_for_an_address() {
        let (stop, mut rx) = tokio::sync::watch::channel(false);
        stop.send(true).unwrap();
        assert!(bind_when_available("10.254.253.252:8787".parse().unwrap(), &mut rx, |_| {}).await.is_none());
    }
    #[test]
    fn private_predicate_excludes_public_and_benchmark_ranges() {
        assert!(is_private_lan_host("192.168.1.6"));
        assert!(is_private_lan_host("10.0.0.7"));
        assert!(is_private_lan_host("172.16.5.4"));
        assert!(!is_private_lan_host("198.18.0.1"));
        assert!(!is_private_lan_host("8.8.8.8"));
        assert!(!is_private_lan_host("127.0.0.1"));
        assert!(!is_private_lan_host("::1"));
        assert!(!is_private_lan_host("example.com"));
    }

    #[test]
    fn entries_are_exact_host_and_origin_pairs() {
        let ip = Ipv4Addr::new(192, 168, 1, 6);
        assert_eq!(host_for(ip, 8787), "192.168.1.6:8787");
        assert_eq!(origin_for(ip, 8787), "http://192.168.1.6:8787");
        assert_eq!(base_url(ip, 8787), "http://192.168.1.6:8787");
    }

    #[test]
    fn the_first_address_is_the_one_that_a_phone_most_likely_reaches() {
        use Reach::{Adapter, DefaultRoute, Tunnel};
        let ip = |text: &str| text.parse::<Ipv4Addr>().unwrap();
        let found = [
            (Tunnel, "192.168.9.9"),
            (Adapter, "172.17.0.1"),
            (Adapter, "10.0.0.5"),
            (Adapter, "192.168.122.1"),
            (Adapter, "192.168.56.1"),
            (DefaultRoute, "172.16.5.4"),
            (Adapter, "8.8.8.8"),
            (Adapter, "127.0.0.1"),
            (Adapter, "169.254.3.4"),
            (Adapter, "172.16.5.4"),
        ];
        let expected = ["172.16.5.4", "192.168.56.1", "192.168.122.1", "10.0.0.5", "172.17.0.1", "192.168.9.9"];
        assert_eq!(best_first(found.map(|(reach, text)| (reach, ip(text))).to_vec()), expected.map(ip));
    }

    #[test]
    fn the_private_addresses_of_this_computer_are_found_once_each() {
        let ips = local_ipv4_addresses();
        assert_eq!(ips.iter().collect::<HashSet<_>>().len(), ips.len(), "{ips:?}");
        assert!(ips.iter().all(|ip| ip.is_private() && !ip.is_loopback()), "{ips:?}");
        if let Some(own) = default_route_address().filter(Ipv4Addr::is_private) {
            assert!(ips.contains(&own), "{own} is missing in {ips:?}");
        }
    }
}
