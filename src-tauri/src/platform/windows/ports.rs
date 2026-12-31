//! Port inspection. Used to *report* conflicts — never to stop the other process
//! (trd.md §7: port conflicts are surfaced, unrelated processes are never terminated).

use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::time::Duration;

use windows::Win32::Foundation::NO_ERROR;
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP_STATE_ESTAB, MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID,
    MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_CLASS, TCP_TABLE_OWNER_PID_CONNECTIONS,
    TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::Networking::WinSock::{ADDRESS_FAMILY, AF_INET, AF_INET6};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortOwner {
    pub pid: u32,
    /// Executable file name if it could be read (another user's process may hide it).
    pub image: Option<String>,
}

/// Why a port can't be used on 127.0.0.1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortUse {
    /// A program is listening on it (on 127.0.0.1 or on all addresses).
    Listener(PortOwner),
    /// Windows refuses the port: it's in an excluded port range (Hyper-V, WSL, Docker…).
    Reserved,
    /// Binding fails but no listener is known (e.g. a socket bound without listening).
    Unknown,
}

/// True if a service could listen on `port` on 127.0.0.1 right now.
pub fn is_free(port: u16) -> bool {
    port_use(port).is_none()
}

/// What keeps `port` from being used on 127.0.0.1, if anything.
///
/// The listener table is the authority; a test bind catches what it can't show (reserved
/// ranges, bound-but-not-listening sockets). A failed bind is retried briefly, because a
/// socket a process just closed can take a moment to be released.
pub fn port_use(port: u16) -> Option<PortUse> {
    if let Some(owner) = listener_owner(port) {
        return Some(PortUse::Listener(owner));
    }
    let mut last = None;
    for attempt in 0..4 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
        match TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)) {
            Ok(_) => return None,
            // WSAEACCES: the port is in one of Windows' excluded port ranges.
            Err(e)
                if e.raw_os_error() == Some(10013)
                    || e.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                return Some(PortUse::Reserved);
            }
            Err(_) => last = Some(PortUse::Unknown),
        }
        if let Some(owner) = listener_owner(port) {
            return Some(PortUse::Listener(owner));
        }
    }
    last
}

/// The process listening on `port` (IPv4), if any. Only listeners that would clash with a
/// service on 127.0.0.1 count: those on 127.0.0.1 itself or on all addresses (0.0.0.0) —
/// a program listening on another address (a VPN or LAN adapter) doesn't block us.
pub fn listener_owner(port: u16) -> Option<PortOwner> {
    let mut size = 0u32;
    // SAFETY: first call with no buffer queries the required size.
    unsafe {
        GetExtendedTcpTable(
            None,
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
    }
    let mut buf = vec![0u8; size as usize + 1024];
    size = buf.len() as u32;
    // SAFETY: `buf` is writable and at least `size` bytes.
    let rc = unsafe {
        GetExtendedTcpTable(
            Some(buf.as_mut_ptr() as *mut _),
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if rc != NO_ERROR.0 {
        return None;
    }
    // SAFETY: on success the buffer holds a MIB_TCPTABLE_OWNER_PID with `dwNumEntries` rows.
    let table = unsafe { &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID) };
    let rows: &[MIB_TCPROW_OWNER_PID] =
        unsafe { std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize) };
    rows.iter()
        .filter(|r| u16::from_be(r.dwLocalPort as u16) == port)
        .filter(|r| clashes_with_loopback(r.dwLocalAddr))
        // A listener on exactly 127.0.0.1 is the more specific answer.
        .max_by_key(|r| r.dwLocalAddr != 0)
        .map(|r| PortOwner {
            pid: r.dwOwningPid,
            image: super::job::identity(r.dwOwningPid).and_then(|i| {
                i.image
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            }),
        })
}

/// The bytes of one of Windows' TCP tables, aligned for its rows.
fn tcp_table(family: ADDRESS_FAMILY, class: TCP_TABLE_CLASS) -> Option<Vec<u32>> {
    let mut size = 0u32;
    // SAFETY: first call with no buffer queries the required size.
    unsafe { GetExtendedTcpTable(None, &mut size, false, family.0 as u32, class, 0) };
    // Room for connections made between the two calls.
    let mut buf = vec![0u32; size as usize / 4 + 1024];
    size = (buf.len() * 4) as u32;
    // SAFETY: `buf` is writable and `size` bytes long.
    let rc = unsafe {
        GetExtendedTcpTable(
            Some(buf.as_mut_ptr() as *mut _),
            &mut size,
            false,
            family.0 as u32,
            class,
            0,
        )
    };
    (rc == NO_ERROR.0).then_some(buf)
}

/// True while another program on this computer holds a connection to `port` on 127.0.0.1 or
/// [::1] (for an app behind a site: its web server, for an open WebSocket). Devluma's own
/// health checks don't count.
pub fn has_clients(port: u16) -> bool {
    let me = std::process::id();
    let estab = MIB_TCP_STATE_ESTAB.0 as u32;
    let to_port = |remote: u32| u16::from_be(remote as u16) == port;
    let v4 = tcp_table(AF_INET, TCP_TABLE_OWNER_PID_CONNECTIONS).is_some_and(|buf| {
        // SAFETY: on success the buffer holds the table with `dwNumEntries` rows.
        let rows: &[MIB_TCPROW_OWNER_PID] = unsafe {
            let t = buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID;
            std::slice::from_raw_parts(
                std::ptr::addr_of!((*t).table).cast(),
                (*t).dwNumEntries as usize,
            )
        };
        rows.iter().any(|r| {
            r.dwState == estab
                && r.dwOwningPid != me
                && to_port(r.dwRemotePort)
                && Ipv4Addr::from(r.dwRemoteAddr.to_ne_bytes()).is_loopback()
        })
    });
    v4 || tcp_table(AF_INET6, TCP_TABLE_OWNER_PID_CONNECTIONS).is_some_and(|buf| {
        // SAFETY: as above, for the IPv6 table.
        let rows: &[MIB_TCP6ROW_OWNER_PID] = unsafe {
            let t = buf.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID;
            std::slice::from_raw_parts(
                std::ptr::addr_of!((*t).table).cast(),
                (*t).dwNumEntries as usize,
            )
        };
        rows.iter().any(|r| {
            r.dwState == estab
                && r.dwOwningPid != me
                && to_port(r.dwRemotePort)
                && std::net::Ipv6Addr::from(r.ucRemoteAddr).is_loopback()
        })
    })
}

/// `dwLocalAddr` holds the address in network byte order: 0.0.0.0 or 127.0.0.1.
fn clashes_with_loopback(addr: u32) -> bool {
    let ip = Ipv4Addr::from(addr.to_ne_bytes());
    ip.is_unspecified() || ip == Ipv4Addr::LOCALHOST
}

/// Who is using `port`, for messages: "httpd.exe (PID 1234)". `None` if the port is free.
pub fn used_by(port: u16) -> Option<String> {
    port_use(port).map(|u| describe_use(&u))
}

pub fn describe_use(u: &PortUse) -> String {
    match u {
        PortUse::Listener(o) => describe(o),
        PortUse::Reserved => "Windows (the port is in a reserved range, often set aside by Hyper-V, WSL or Docker; `netsh interface ipv4 show excludedportrange protocol=tcp` lists them)".to_owned(),
        PortUse::Unknown => "another program".to_owned(),
    }
}

/// "httpd.exe (PID 1234)". PID 4 is Windows itself: its HTTP.sys driver, which serves IIS
/// and other HTTP.sys services.
pub fn describe(owner: &PortOwner) -> String {
    if owner.pid == 4 {
        return "Windows (PID 4, HTTP.sys — for example IIS or the World Wide Web Publishing Service)"
            .to_owned();
    }
    format!(
        "{} (PID {})",
        owner.image.as_deref().unwrap_or("a process"),
        owner.pid
    )
}

/// Bounded TCP health check against loopback.
pub fn accepts_connections(port: u16, timeout: Duration) -> bool {
    TcpStream::connect_timeout(
        &SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into(),
        timeout,
    )
    .is_ok()
}

/// Like `accepts_connections`, on [::1].
pub fn accepts_connections_v6(port: u16, timeout: Duration) -> bool {
    TcpStream::connect_timeout(
        &std::net::SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, port, 0, 0).into(),
        timeout,
    )
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_and_wildcard_listeners_clash() {
        let addr = |a: [u8; 4]| u32::from_ne_bytes(a);
        assert!(clashes_with_loopback(addr([0, 0, 0, 0])));
        assert!(clashes_with_loopback(addr([127, 0, 0, 1])));
        assert!(!clashes_with_loopback(addr([192, 168, 1, 5])));
        assert!(!clashes_with_loopback(addr([127, 0, 0, 2])));
        assert!(describe_use(&PortUse::Reserved).contains("excludedportrange"));
    }

    #[test]
    fn reports_our_own_listener_as_the_owner() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!is_free(port));
        let owner = listener_owner(port).expect("listener must be found");
        assert_eq!(owner.pid, std::process::id());
        assert!(owner.image.unwrap().to_lowercase().ends_with(".exe"));
        assert!(accepts_connections(port, Duration::from_secs(1)));
        let who = used_by(port).unwrap();
        assert!(
            who.ends_with(&format!("(PID {})", std::process::id())),
            "{who}"
        );
        drop(listener);
        assert!(is_free(port));
        assert_eq!(used_by(port), None);
        assert!(
            describe(&PortOwner {
                pid: 4,
                image: None
            })
            .contains("HTTP.sys")
        );
        assert!(!accepts_connections(port, Duration::from_millis(200)));
    }
}
