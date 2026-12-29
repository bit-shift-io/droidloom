//! LAN service discovery for the cell behind the host's NAT.
//!
//! Android finds casting targets, printers, media servers and smart-home
//! devices with multicast: mDNS on 224.0.0.251:5353 and SSDP on
//! 239.255.255.250:1900. Multicast is not routed, so neither Android's
//! queries nor the LAN's answers and announcements cross the NAT. This copies
//! them between the cell's link and every other multicast-capable host
//! interface, never from one LAN interface to another:
//!
//! - mDNS both ways, as it is;
//! - SSDP searches from Android out, each from its own short-lived socket so
//!   the devices' unicast replies go back to the Android port that asked;
//! - SSDP announcements from the LAN in.
//!
//! What Android then connects to goes through the NAT as any connection does.
//! A rate limit keeps a busy LAN from flooding the cell.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::{CStr, CString};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MDNS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), 5353);
const SSDP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);
/// The multicast groups and ports the cell's input chain lets through.
pub(crate) const GROUPS: [SocketAddrV4; 2] = [MDNS, SSDP];
/// RFC 6762: mDNS packets carry IP TTL 255.
const MDNS_TTL: u32 = 255;
/// `UPnP`: SSDP multicast TTL defaults to 2.
const SSDP_TTL: u32 = 2;
/// How long a search's socket waits for replies (`UPnP` MX is at most 5 s).
const SEARCH_LIFETIME: Duration = Duration::from_secs(10);
/// How often the host's interfaces are looked at again.
const INTERFACE_REFRESH: Duration = Duration::from_secs(15);
/// Datagrams copied per direction per second, at most.
const RATE_LIMIT: usize = 200;
const POLL_MS: i32 = 500;
const MAX_DATAGRAM: usize = 9000;

/// Copies discovery traffic between the cell link and the LAN until dropped.
pub(crate) struct DiscoveryRelay {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DiscoveryRelay {
    pub(crate) fn start(cell_interface: &str, cell: Ipv4Addr) -> io::Result<Self> {
        let mut relay = Relay::new(cell_interface, cell)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("droidloom-discovery".into())
            .spawn(move || relay.run(&stopping))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for DiscoveryRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One host interface with IPv4.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Interface {
    name: String,
    index: u32,
    address: Ipv4Addr,
    flags: u32,
}

/// The sockets of one interface: one per group.
struct Link {
    interface: Interface,
    mdns: Option<UdpSocket>,
    ssdp: Option<UdpSocket>,
}

/// An SSDP search from Android, waiting for the devices' replies.
struct Search {
    socket: UdpSocket,
    android_port: u16,
    until: Instant,
}

/// Counts datagrams in the last second.
#[derive(Default)]
pub(crate) struct Budget {
    sent: VecDeque<Instant>,
}

impl Budget {
    pub(crate) fn allow(&mut self, now: Instant) -> bool {
        while self
            .sent
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(1))
        {
            self.sent.pop_front();
        }
        if self.sent.len() >= RATE_LIMIT {
            return false;
        }
        self.sent.push_back(now);
        true
    }
}

struct Relay {
    cell_interface: String,
    cell: Ipv4Addr,
    inside: Option<Link>,
    outside: BTreeMap<String, Link>,
    searches: Vec<Search>,
    /// Sends SSDP replies to Android's searching sockets.
    reply: UdpSocket,
    refreshed: Option<Instant>,
    in_budget: Budget,
    out_budget: Budget,
}

impl Relay {
    fn new(cell_interface: &str, cell: Ipv4Addr) -> io::Result<Self> {
        let reply = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        bind_to_device(&reply, cell_interface)?;
        Ok(Self {
            cell_interface: cell_interface.to_string(),
            cell,
            inside: None,
            outside: BTreeMap::new(),
            searches: Vec::new(),
            reply,
            refreshed: None,
            in_budget: Budget::default(),
            out_budget: Budget::default(),
        })
    }

    fn run(&mut self, stop: &AtomicBool) {
        let mut buffer = vec![0_u8; MAX_DATAGRAM];
        while !stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            if self
                .refreshed
                .is_none_or(|t| now.duration_since(t) >= INTERFACE_REFRESH)
            {
                self.refresh();
                self.refreshed = Some(now);
            }
            self.searches.retain(|s| s.until > now);
            if !self.wait() {
                continue;
            }
            self.relay_android(&mut buffer);
            self.relay_lan(&mut buffer);
            self.search_replies(&mut buffer);
        }
    }

    /// Opens sockets for interfaces that appeared and closes those of
    /// interfaces that went away or changed.
    fn refresh(&mut self) {
        let interfaces = match interfaces() {
            Ok(interfaces) => interfaces,
            Err(error) => {
                eprintln!("droidloom-supervisor: discovery relay: list interfaces: {error}");
                return;
            }
        };
        let inside = interfaces
            .iter()
            .find(|i| i.name == self.cell_interface)
            .cloned();
        if self.inside.as_ref().map(|l| &l.interface) != inside.as_ref() {
            self.inside = inside.map(open_link);
        }
        let wanted: BTreeMap<String, Interface> = interfaces
            .into_iter()
            .filter(|i| is_lan(i, &self.cell_interface))
            .map(|i| (i.name.clone(), i))
            .collect();
        self.outside
            .retain(|name, link| wanted.get(name) == Some(&link.interface));
        for (name, interface) in wanted {
            self.outside
                .entry(name)
                .or_insert_with(|| open_link(interface));
        }
    }

    /// Waits for any socket to be readable; false on timeout.
    fn wait(&self) -> bool {
        let mut fds: Vec<libc::pollfd> = self
            .inside
            .iter()
            .chain(self.outside.values())
            .flat_map(|l| [l.mdns.as_ref(), l.ssdp.as_ref()])
            .flatten()
            .chain(self.searches.iter().map(|s| &s.socket))
            .map(|socket| libc::pollfd {
                fd: socket.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        if fds.is_empty() {
            std::thread::sleep(Duration::from_millis(POLL_MS.unsigned_abs().into()));
            return false;
        }
        let count = libc::nfds_t::try_from(fds.len()).unwrap_or(libc::nfds_t::MAX);
        // SAFETY: fds is a live array of `count` initialized pollfd entries.
        unsafe { libc::poll(fds.as_mut_ptr(), count, POLL_MS) > 0 }
    }

    fn relay_android(&mut self, buffer: &mut [u8]) {
        let Some(inside) = &self.inside else { return };
        let now = Instant::now();
        while let Some((length, from)) = inside.mdns.as_ref().and_then(|s| receive(s, buffer)) {
            if *from.ip() != self.cell || !self.out_budget.allow(now) {
                continue;
            }
            for link in self.outside.values() {
                if let Some(socket) = &link.mdns {
                    let _ = socket.send_to(&buffer[..length], MDNS);
                }
            }
        }
        while let Some((length, from)) = inside.ssdp.as_ref().and_then(|s| receive(s, buffer)) {
            if *from.ip() != self.cell
                || !is_search(&buffer[..length])
                || !self.out_budget.allow(now)
            {
                continue;
            }
            // A socket of its own, so replies reach the port that asked.
            let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
                continue;
            };
            let _ = socket.set_nonblocking(true);
            for link in self.outside.values() {
                if set_multicast_interface(&socket, &link.interface).is_ok() {
                    let _ = set_multicast_ttl(&socket, SSDP_TTL);
                    let _ = socket.send_to(&buffer[..length], SSDP);
                }
            }
            self.searches.push(Search {
                socket,
                android_port: from.port(),
                until: now + SEARCH_LIFETIME,
            });
        }
    }

    fn relay_lan(&mut self, buffer: &mut [u8]) {
        let Some(inside) = &self.inside else { return };
        let now = Instant::now();
        let own: Vec<Ipv4Addr> = self.outside.values().map(|l| l.interface.address).collect();
        for link in self.outside.values() {
            while let Some((length, from)) = link.mdns.as_ref().and_then(|s| receive(s, buffer)) {
                if own.contains(from.ip()) || !self.in_budget.allow(now) {
                    continue;
                }
                if let Some(socket) = &inside.mdns {
                    let _ = socket.send_to(&buffer[..length], MDNS);
                }
            }
            while let Some((length, from)) = link.ssdp.as_ref().and_then(|s| receive(s, buffer)) {
                if own.contains(from.ip())
                    || !is_announcement(&buffer[..length])
                    || !self.in_budget.allow(now)
                {
                    continue;
                }
                if let Some(socket) = &inside.ssdp {
                    let _ = socket.send_to(&buffer[..length], SSDP);
                }
            }
        }
    }

    fn search_replies(&mut self, buffer: &mut [u8]) {
        let now = Instant::now();
        for search in &self.searches {
            while let Some((length, _)) = receive(&search.socket, buffer) {
                if self.in_budget.allow(now) {
                    let to = SocketAddrV4::new(self.cell, search.android_port);
                    let _ = self.reply.send_to(&buffer[..length], to);
                }
            }
        }
    }
}

/// Whether the relay listens on `interface` for the LAN: up, multicast,
/// not loopback, point-to-point or the cell's own link.
pub(crate) fn is_lan(interface: &Interface, cell_interface: &str) -> bool {
    let flags = interface.flags;
    let set = |flag: libc::c_int| u32::try_from(flag).is_ok_and(|flag| flags & flag != 0);
    set(libc::IFF_UP)
        && set(libc::IFF_RUNNING)
        && set(libc::IFF_MULTICAST)
        && !set(libc::IFF_LOOPBACK)
        && !set(libc::IFF_POINTOPOINT)
        && interface.name != cell_interface
        && !interface.name.starts_with("dlh")
}

/// An SSDP search request.
pub(crate) fn is_search(datagram: &[u8]) -> bool {
    datagram.starts_with(b"M-SEARCH ")
}

/// An SSDP announcement: a device saying it is there or leaving.
pub(crate) fn is_announcement(datagram: &[u8]) -> bool {
    datagram.starts_with(b"NOTIFY ")
}

fn receive(socket: &UdpSocket, buffer: &mut [u8]) -> Option<(usize, SocketAddrV4)> {
    match socket.recv_from(buffer) {
        Ok((length, std::net::SocketAddr::V4(from))) => Some((length, from)),
        _ => None,
    }
}

fn open_link(interface: Interface) -> Link {
    let open = |group: SocketAddrV4, ttl: u32| match group_socket(&interface, group, ttl) {
        Ok(socket) => Some(socket),
        Err(error) => {
            eprintln!(
                "droidloom-supervisor: discovery relay: {} on {}: {error}",
                group, interface.name
            );
            None
        }
    };
    Link {
        mdns: open(MDNS, MDNS_TTL),
        ssdp: open(SSDP, SSDP_TTL),
        interface,
    }
}

/// A socket on `interface` alone that receives `group` and sends to it
/// there, without hearing its own datagrams. It shares the port with the
/// host's own mDNS or SSDP service, if any.
fn group_socket(interface: &Interface, group: SocketAddrV4, ttl: u32) -> io::Result<UdpSocket> {
    // SAFETY: socket takes scalar arguments and returns a fresh descriptor.
    let fd = unsafe {
        libc::socket(
            libc::AF_INET,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor returned by the kernel, owned from here on.
    let socket = unsafe { UdpSocket::from_raw_fd(fd) };
    set_int(&socket, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
    set_int(&socket, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1)?;
    bind_to_device(&socket, &interface.name)?;
    let address = libc::sockaddr_in {
        sin_family: libc::sa_family_t::try_from(libc::AF_INET).map_err(io::Error::other)?,
        sin_port: group.port().to_be(),
        sin_addr: libc::in_addr { s_addr: 0 },
        sin_zero: [0; 8],
    };
    // SAFETY: address is a fully initialized sockaddr_in of the given size.
    let bound = unsafe {
        libc::bind(
            socket.as_raw_fd(),
            (&raw const address).cast(),
            socklen::<libc::sockaddr_in>(),
        )
    };
    if bound < 0 {
        return Err(io::Error::last_os_error());
    }
    let membership = membership(*group.ip(), interface);
    set_option(
        &socket,
        libc::IPPROTO_IP,
        libc::IP_ADD_MEMBERSHIP,
        &membership,
    )?;
    set_multicast_interface(&socket, interface)?;
    set_int(&socket, libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP, 0)?;
    set_multicast_ttl(&socket, ttl)?;
    Ok(socket)
}

fn membership(group: Ipv4Addr, interface: &Interface) -> libc::ip_mreqn {
    libc::ip_mreqn {
        imr_multiaddr: libc::in_addr {
            s_addr: u32::from(group).to_be(),
        },
        imr_address: libc::in_addr {
            s_addr: u32::from(interface.address).to_be(),
        },
        imr_ifindex: libc::c_int::try_from(interface.index).unwrap_or(0),
    }
}

fn set_multicast_interface(socket: &UdpSocket, interface: &Interface) -> io::Result<()> {
    let request = membership(Ipv4Addr::UNSPECIFIED, interface);
    set_option(socket, libc::IPPROTO_IP, libc::IP_MULTICAST_IF, &request)
}

fn set_multicast_ttl(socket: &UdpSocket, ttl: u32) -> io::Result<()> {
    set_int(
        socket,
        libc::IPPROTO_IP,
        libc::IP_MULTICAST_TTL,
        libc::c_int::try_from(ttl).map_err(io::Error::other)?,
    )
}

fn bind_to_device(socket: &UdpSocket, name: &str) -> io::Result<()> {
    let name = CString::new(name).map_err(io::Error::other)?;
    let bytes = name.as_bytes_with_nul();
    // SAFETY: bytes is a live NUL-terminated buffer of the given length.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            bytes.as_ptr().cast(),
            libc::socklen_t::try_from(bytes.len()).map_err(io::Error::other)?,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_int(
    socket: &UdpSocket,
    level: libc::c_int,
    name: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    set_option(socket, level, name, &value)
}

fn set_option<T>(
    socket: &UdpSocket,
    level: libc::c_int,
    name: libc::c_int,
    value: &T,
) -> io::Result<()> {
    // SAFETY: value points to a live, initialized T of the given size.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            name,
            std::ptr::from_ref(value).cast(),
            socklen::<T>(),
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn socklen<T>() -> libc::socklen_t {
    libc::socklen_t::try_from(size_of::<T>()).expect("socket option size fits socklen_t")
}

/// The host's interfaces with an IPv4 address, the first address of each.
fn interfaces() -> io::Result<Vec<Interface>> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills list with a linked list freed below.
    if unsafe { libc::getifaddrs(&raw mut list) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut found: Vec<Interface> = Vec::new();
    let mut entry = list;
    while !entry.is_null() {
        // SAFETY: entry is a live node of the list getifaddrs returned.
        let node = unsafe { &*entry };
        entry = node.ifa_next;
        if node.ifa_addr.is_null() || node.ifa_name.is_null() {
            continue;
        }
        // SAFETY: ifa_addr is non-null and points to a sockaddr.
        if i32::from(unsafe { (*node.ifa_addr).sa_family }) != libc::AF_INET {
            continue;
        }
        // SAFETY: an AF_INET address is a sockaddr_in; read it unaligned.
        let address = unsafe { node.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned() };
        // SAFETY: ifa_name is a non-null NUL-terminated string.
        let name = unsafe { CStr::from_ptr(node.ifa_name) }
            .to_string_lossy()
            .into_owned();
        if found.iter().any(|i| i.name == name) {
            continue;
        }
        let Ok(c_name) = CString::new(name.clone()) else {
            continue;
        };
        // SAFETY: a NUL-terminated interface name.
        let index = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
        if index == 0 {
            continue;
        }
        found.push(Interface {
            name,
            index,
            address: Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr)),
            flags: node.ifa_flags,
        });
    }
    // SAFETY: list came from getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(list) };
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interface(name: &str, flags: libc::c_int) -> Interface {
        Interface {
            name: name.into(),
            index: 2,
            address: Ipv4Addr::new(192, 168, 1, 2),
            flags: u32::try_from(flags).unwrap(),
        }
    }

    #[test]
    fn only_up_multicast_lan_links_are_relayed_to() {
        let lan = libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_MULTICAST;
        assert!(is_lan(&interface("wlan0", lan), "dlh1000"));
        assert!(!is_lan(&interface("dlh1000", lan), "dlh1000"));
        assert!(!is_lan(&interface("dlh1001", lan), "dlh1000"));
        assert!(!is_lan(
            &interface("lo", lan | libc::IFF_LOOPBACK),
            "dlh1000"
        ));
        assert!(!is_lan(
            &interface("tun0", lan | libc::IFF_POINTOPOINT),
            "dlh1000"
        ));
        assert!(!is_lan(
            &interface("wlan0", libc::IFF_UP | libc::IFF_RUNNING),
            "dlh1000"
        ));
        assert!(!is_lan(&interface("wlan0", libc::IFF_MULTICAST), "dlh1000"));
    }

    #[test]
    fn ssdp_searches_go_out_and_announcements_come_in() {
        assert!(is_search(b"M-SEARCH * HTTP/1.1\r\nST: ssdp:all\r\n\r\n"));
        assert!(!is_search(b"NOTIFY * HTTP/1.1\r\n\r\n"));
        assert!(is_announcement(
            b"NOTIFY * HTTP/1.1\r\nNTS: ssdp:alive\r\n\r\n"
        ));
        assert!(!is_announcement(b"HTTP/1.1 200 OK\r\n\r\n"));
    }

    #[test]
    fn the_budget_refills_after_a_second() {
        let mut budget = Budget::default();
        let start = Instant::now();
        assert!((0..RATE_LIMIT).all(|_| budget.allow(start)));
        assert!(!budget.allow(start));
        assert!(budget.allow(start + Duration::from_secs(1)));
    }

    #[test]
    fn the_host_lists_its_loopback() {
        let interfaces = interfaces().unwrap();
        assert!(interfaces.iter().any(|i| i.address == Ipv4Addr::LOCALHOST));
    }
}
