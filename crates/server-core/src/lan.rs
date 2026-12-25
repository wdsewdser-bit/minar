//! 本机局域网地址探测与来源登记 / Local LAN address discovery and origin registration.
//!
//! 只接受 RFC1918 私网 IPv4：公网地址的明文 http 永远不会进入白名单。
//! Only RFC1918 private IPv4 counts; cleartext http for public addresses is never allowlisted.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

/// 私网地址判定（10/8、172.16/12、192.168/16）/ RFC1918 predicate.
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

/// 排序权重：192.168/16 最像家用网段 / Home routers most often hand out 192.168/16.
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

/// 本机所有可用的局域网 IPv4，按家用常见度排序 / All usable LAN IPv4 addresses, most typical first.
pub fn local_ipv4_addresses() -> Vec<Ipv4Addr> {
    let mut ips = platform_addresses();
    ips.retain(|ip| rank(*ip).is_some());
    ips.sort_by_key(|ip| (rank(*ip).unwrap_or(9), *ip));
    ips.dedup();
    ips
}

/// 主局域网地址（二维码与对外展示用）/ Primary LAN address for QR payloads and display.
pub fn primary_lan_address() -> Option<Ipv4Addr> {
    local_ipv4_addresses().into_iter().next()
}

/// 精确 Host allowlist 条目 / Exact Host allowlist entry.
pub fn host_for(ip: Ipv4Addr, port: u16) -> String {
    format!("{ip}:{port}")
}

/// 精确 Origin allowlist 条目 / Exact Origin allowlist entry.
pub fn origin_for(ip: Ipv4Addr, port: u16) -> String {
    format!("http://{ip}:{port}")
}

/// 浏览器入口基址 / Browser base URL.
pub fn base_url(ip: Ipv4Addr, port: u16) -> String {
    origin_for(ip, port)
}

/// 监听地址 / Listener socket address.
pub fn socket_for(ip: Ipv4Addr, port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(ip), port)
}

#[cfg(windows)]
fn platform_addresses() -> Vec<Ipv4Addr> {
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
        // u64 缓冲保证地址对齐 / A u64 buffer keeps the adapter structs aligned.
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
                        out.push(Ipv4Addr::from(raw.to_ne_bytes()));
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

#[cfg(not(windows))]
fn platform_addresses() -> Vec<Ipv4Addr> {
    use std::net::UdpSocket;
    let mut out = Vec::new();
    // 无发包的路由查询：connect 只选出口接口 / Route lookup without traffic.
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("192.0.2.1:9").is_ok() {
            if let Ok(std::net::SocketAddr::V4(addr)) = sock.local_addr() {
                out.push(*addr.ip());
            }
        }
    }
    out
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
        assert!(bind_when_available("10.255.255.254:8787".parse().unwrap(), &mut rx, |_| {}).await.is_none());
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
    fn detection_priority_prefers_192_168_then_10_then_172_16() {
        assert!(rank(Ipv4Addr::new(192, 168, 1, 6)) < rank(Ipv4Addr::new(10, 0, 0, 5)));
        assert!(rank(Ipv4Addr::new(10, 0, 0, 5)) < rank(Ipv4Addr::new(172, 16, 5, 4)));
        assert_eq!(rank(Ipv4Addr::new(8, 8, 8, 8)), None);
        assert_eq!(rank(Ipv4Addr::new(127, 0, 0, 1)), None);
    }

    #[test]
    fn detected_addresses_keep_detection_priority() {
        let ips = local_ipv4_addresses();
        let mut expected = ips.clone();
        expected.sort_by_key(|ip| (rank(*ip).unwrap_or(9), *ip));
        assert_eq!(expected, ips, "detection order must follow rank, not a plain sort");
    }

    #[test]
    fn detected_addresses_are_private_and_deduplicated() {
        let ips = local_ipv4_addresses();
        let mut sorted = ips.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), ips.len(), "duplicates: {ips:?}");
        for ip in ips {
            assert!(ip.is_private() && !ip.is_loopback(), "non-LAN address: {ip}");
        }
    }
}
