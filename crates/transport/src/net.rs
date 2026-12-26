//! Sockets: one UDP socket and one ICE-TCP listener per local address.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Semaphore, mpsc, watch};

use str0m::net::Protocol;
use ws_proto::lock::IgnorePoison;

/// Most ICE-TCP connections a browser will reasonably open at once.
const MAX_TCP_CONNS: usize = 8;
/// ICE-TCP connections from one IP.
const MAX_TCP_PER_IP: usize = 2;
/// RFC 4571 frames are length-prefixed with a u16.
const MAX_FRAME: usize = u16::MAX as usize;
/// An ICE-TCP connection must open with a STUN check this soon.
const TCP_FIRST_STUN: Duration = Duration::from_secs(2);
/// Silence this long on an ICE-TCP connection means the peer is gone.
const TCP_IDLE: Duration = Duration::from_secs(30);
/// Queued outgoing frames per ICE-TCP connection.
const TCP_WRITE_QUEUE: usize = 16;
const TCP_SNDBUF: usize = 128 * 1024;
/// UDP send buffer.
const UDP_SNDBUF: usize = 1024 * 1024;
/// Peers admitted at once.
const MAX_PEERS: usize = 16;
/// Per-source packet budget.
const PEER_PPS: f64 = 5_000.0;
const PEER_BURST: f64 = 1_000.0;
/// STUN checks from sources not yet admitted, per reader.
const UNKNOWN_STUN_PPS: f64 = 100.0;
const UNKNOWN_STUN_BURST: f64 = 50.0;

pub struct Packet {
    pub proto: Protocol,
    pub source: SocketAddr,
    pub destination: SocketAddr,
    pub data: Vec<u8>,
}

/// Which packets the readers let through, set by the run loop for each new session.
pub struct Filter {
    ufrag: Option<Vec<u8>>,
    /// Admitted sources, and whether str0m has answered them.
    peers: HashMap<SocketAddr, bool>,
    /// Unconfirmed peers, oldest first: evicted to make room.
    unconfirmed: VecDeque<SocketAddr>,
    /// Bumped on every reset; ICE-TCP connections of an older session close.
    epoch: watch::Sender<u64>,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            ufrag: None,
            peers: HashMap::new(),
            unconfirmed: VecDeque::new(),
            epoch: watch::Sender::new(0),
        }
    }
}

/// Taken whatever state a panic left it in: it only keeps noise away from str0m, which checks each
/// packet itself, and the next reset clears it.
pub type SharedFilter = Arc<Mutex<Filter>>;

impl Filter {
    /// A new session: admit checks for `ufrag` and forget earlier peers.
    pub fn reset(&mut self, ufrag: Option<&str>) {
        self.ufrag = ufrag.map(|u| u.as_bytes().to_vec());
        self.peers.clear();
        self.unconfirmed.clear();
        self.epoch.send_modify(|e| *e += 1);
    }

    /// str0m sent to `addr`.
    pub fn confirm(&mut self, addr: SocketAddr) {
        if let Some(confirmed) = self.peers.get_mut(&addr) {
            *confirmed = true;
        }
    }

    /// Whether to pass a packet from `source` on.
    fn admit(&mut self, source: SocketAddr, data: &[u8], budget: impl FnOnce() -> bool) -> bool {
        if self.peers.contains_key(&source) {
            return true;
        }
        if !self.is_valid_check(data) || !budget() {
            return false;
        }
        if self.peers.len() >= MAX_PEERS {
            let evicted = loop {
                match self.unconfirmed.pop_front() {
                    Some(a) if self.peers.get(&a) == Some(&false) => break Some(a),
                    Some(_) => continue,
                    None => break None,
                }
            };
            match evicted {
                Some(a) => {
                    self.peers.remove(&a);
                }
                None => return false,
            }
        }
        self.peers.insert(source, false);
        self.unconfirmed.push_back(source);
        true
    }

    fn is_valid_check(&self, data: &[u8]) -> bool {
        self.ufrag
            .as_deref()
            .is_some_and(|u| binding_request_for(data, u))
    }
}

/// True if `data` is a STUN Binding request whose USERNAME is `<ufrag>:<remote ufrag>`.
fn binding_request_for(data: &[u8], ufrag: &[u8]) -> bool {
    const HEADER: usize = 20;
    const MAGIC: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
    const USERNAME: u16 = 0x0006;
    if data.len() < HEADER || data[0..2] != [0x00, 0x01] || data[4..8] != MAGIC {
        return false;
    }
    let len = u16::from_be_bytes([data[2], data[3]]) as usize;
    let Some(mut attrs) = data.get(HEADER..HEADER + len) else {
        return false;
    };
    while attrs.len() >= 4 {
        let kind = u16::from_be_bytes([attrs[0], attrs[1]]);
        let n = u16::from_be_bytes([attrs[2], attrs[3]]) as usize;
        let Some(value) = attrs.get(4..4 + n) else {
            return false;
        };
        if kind == USERNAME {
            return value.len() > ufrag.len()
                && value.starts_with(ufrag)
                && value[ufrag.len()] == b':';
        }
        let padded = (4 + n + 3) & !3;
        attrs = attrs.get(padded..).unwrap_or(&[]);
    }
    false
}

struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn new(burst: f64, now: Instant) -> Self {
        Self {
            tokens: burst,
            at: now,
        }
    }

    fn take(&mut self, rate: f64, burst: f64, now: Instant) -> bool {
        let dt = now.duration_since(self.at).as_secs_f64();
        self.at = now;
        self.tokens = (self.tokens + dt * rate).min(burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

type TcpWriters = Arc<Mutex<HashMap<(SocketAddr, SocketAddr), mpsc::Sender<Vec<u8>>>>>;

pub struct Net {
    udp: Vec<(SocketAddr, Arc<UdpSocket>)>,
    tcp_writers: TcpWriters,
    pub udp_addrs: Vec<SocketAddr>,
    pub tcp_addrs: Vec<SocketAddr>,
}

impl Net {
    pub async fn bind(
        ips: &[IpAddr],
        udp_port: u16,
        extra_udp_ports: &[u16],
        tcp_port: Option<u16>,
        filter: SharedFilter,
        incoming: mpsc::Sender<Packet>,
    ) -> io::Result<Net> {
        let tcp_writers: TcpWriters = Arc::default();
        let tcp_permits = Arc::new(Semaphore::new(MAX_TCP_CONNS));
        let mut net = Net {
            udp: Vec::new(),
            tcp_writers: tcp_writers.clone(),
            udp_addrs: Vec::new(),
            tcp_addrs: Vec::new(),
        };
        for ip in ips {
            let mut udp_ports = vec![udp_port];
            for p in extra_udp_ports {
                if *p != 0 && !udp_ports.contains(p) {
                    udp_ports.push(*p);
                }
            }
            for (i, port) in udp_ports.into_iter().enumerate() {
                let socket = match UdpSocket::bind(SocketAddr::new(*ip, port)).await {
                    Ok(s) => Arc::new(s),
                    Err(e) if i > 0 => {
                        tracing::warn!(%ip, port, "extra UDP port not bound: {e}");
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if let Err(e) = socket2::SockRef::from(&*socket).set_send_buffer_size(UDP_SNDBUF) {
                    tracing::debug!("udp send buffer: {e}");
                }
                let local = socket.local_addr()?;
                net.udp_addrs.push(local);
                net.udp.push((local, socket.clone()));
                tokio::spawn(udp_reader(socket, local, filter.clone(), incoming.clone()));
            }

            if let Some(port) = tcp_port {
                let listener = TcpListener::bind(SocketAddr::new(*ip, port)).await?;
                net.tcp_addrs.push(listener.local_addr()?);
                tokio::spawn(tcp_acceptor(
                    listener,
                    tcp_permits.clone(),
                    tcp_writers.clone(),
                    filter.clone(),
                    incoming.clone(),
                ));
            }
        }
        Ok(net)
    }

    /// Send without waiting.
    pub fn send(
        &self,
        proto: Protocol,
        source: SocketAddr,
        destination: SocketAddr,
        data: &[u8],
    ) -> bool {
        match proto {
            Protocol::Udp => {
                let Some((_, sock)) = self.udp.iter().find(|(a, _)| *a == source) else {
                    tracing::debug!(%source, "no UDP socket for source");
                    return true;
                };
                match sock.try_send_to(data, destination) {
                    Ok(_) => true,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
                    Err(e) => {
                        tracing::debug!(%destination, "udp send: {e}");
                        true
                    }
                }
            }
            Protocol::Tcp => {
                let writers = self.tcp_writers.lock().ignore_poison();
                match writers.get(&(source, destination)) {
                    Some(tx) => tx.try_send(data.to_vec()).is_ok(),
                    None => true,
                }
            }
            other => {
                tracing::debug!(?other, "unsupported transmit protocol");
                true
            }
        }
    }
}

async fn udp_reader(
    socket: Arc<UdpSocket>,
    local: SocketAddr,
    filter: SharedFilter,
    incoming: mpsc::Sender<Packet>,
) {
    let mut buf = vec![0u8; 2048];
    let mut unknown = Bucket::new(UNKNOWN_STUN_BURST, Instant::now());
    let mut peers: HashMap<SocketAddr, Bucket> = HashMap::new();
    loop {
        let (n, source) = match socket.recv_from(&mut buf).await {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => continue,
            Err(e) => {
                tracing::warn!(%local, "udp receive failed: {e}");
                return;
            }
        };
        let data = &buf[..n];
        let now = Instant::now();
        let admitted = filter.lock().ignore_poison().admit(source, data, || {
            unknown.take(UNKNOWN_STUN_PPS, UNKNOWN_STUN_BURST, now)
        });
        if !admitted {
            continue;
        }
        if peers.len() > MAX_PEERS {
            peers.retain(|a, _| filter.lock().ignore_poison().peers.contains_key(a));
        }
        let bucket = peers
            .entry(source)
            .or_insert_with(|| Bucket::new(PEER_BURST, now));
        if !bucket.take(PEER_PPS, PEER_BURST, now) {
            continue;
        }
        let pkt = Packet {
            proto: Protocol::Udp,
            source,
            destination: local,
            data: data.to_vec(),
        };
        match incoming.try_send(pkt) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => return,
        }
    }
}

async fn tcp_acceptor(
    listener: TcpListener,
    permits: Arc<Semaphore>,
    writers: TcpWriters,
    filter: SharedFilter,
    incoming: mpsc::Sender<Packet>,
) {
    let per_ip: PerIp = Arc::default();
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(s) => s,
            Err(e) => {
                tracing::debug!("tcp accept: {e}");
                continue;
            }
        };
        let Some(ip_slot) = IpSlot::take(&per_ip, peer.ip()) else {
            tracing::debug!(%peer, "too many ICE-TCP connections from this address");
            continue;
        };
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            tracing::debug!(%peer, "too many ICE-TCP connections");
            continue;
        };
        let Ok(local) = stream.local_addr() else {
            continue;
        };
        let _ = stream.set_nodelay(true);
        let _ = socket2::SockRef::from(&stream).set_send_buffer_size(TCP_SNDBUF);
        let (writers, filter, incoming) = (writers.clone(), filter.clone(), incoming.clone());
        tokio::spawn(async move {
            tcp_conn(stream, local, peer, writers, filter, incoming).await;
            drop((permit, ip_slot));
        });
    }
}

type PerIp = Arc<Mutex<HashMap<IpAddr, usize>>>;

/// One of an IP's ICE-TCP connection slots, given back on drop.
struct IpSlot(PerIp, IpAddr);

impl IpSlot {
    fn take(per_ip: &PerIp, ip: IpAddr) -> Option<Self> {
        let mut map = per_ip.lock().ignore_poison();
        let n = map.entry(ip).or_default();
        if *n >= MAX_TCP_PER_IP {
            return None;
        }
        *n += 1;
        Some(Self(per_ip.clone(), ip))
    }
}

impl Drop for IpSlot {
    fn drop(&mut self) {
        let mut map = self.0.lock().ignore_poison();
        if let Some(n) = map.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                map.remove(&self.1);
            }
        }
    }
}

async fn read_frame<'a>(
    rd: &mut (impl AsyncReadExt + Unpin),
    buf: &'a mut [u8],
) -> io::Result<&'a [u8]> {
    let mut len = [0u8; 2];
    rd.read_exact(&mut len).await?;
    let n = u16::from_be_bytes(len) as usize;
    rd.read_exact(&mut buf[..n]).await?;
    Ok(&buf[..n])
}

async fn tcp_conn(
    stream: TcpStream,
    local: SocketAddr,
    peer: SocketAddr,
    writers: TcpWriters,
    filter: SharedFilter,
    incoming: mpsc::Sender<Packet>,
) {
    let (mut rd, mut wr) = stream.into_split();
    let mut buf = vec![0u8; MAX_FRAME];

    let checked = match tokio::time::timeout(TCP_FIRST_STUN, read_frame(&mut rd, &mut buf)).await {
        Ok(Ok(f)) => {
            let filter = filter.lock().ignore_poison();
            filter
                .is_valid_check(f)
                .then(|| (f.to_vec(), filter.epoch.subscribe()))
        }
        _ => None,
    };
    let Some((first, mut epoch)) = checked else {
        tracing::debug!(%peer, "ICE-TCP connection without a valid first check");
        return;
    };

    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(TCP_WRITE_QUEUE);
    writers.lock().ignore_poison().insert((local, peer), tx);

    let writer = tokio::spawn(async move {
        while let Some(data) = rx.recv().await {
            if data.len() > MAX_FRAME {
                continue;
            }
            let mut frame = Vec::with_capacity(2 + data.len());
            frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
            frame.extend_from_slice(&data);
            if wr.write_all(&frame).await.is_err() {
                return;
            }
        }
    });

    let mut bucket = Bucket::new(PEER_BURST, Instant::now());
    let mut next = Some(first);
    loop {
        let data = match next.take() {
            Some(d) => d,
            None => tokio::select! {
                read = tokio::time::timeout(TCP_IDLE, read_frame(&mut rd, &mut buf)) => match read {
                    Ok(Ok(f)) => f.to_vec(),
                    _ => break,
                },
                _ = epoch.changed() => break,
            },
        };
        if !bucket.take(PEER_PPS, PEER_BURST, Instant::now()) {
            continue;
        }
        let pkt = Packet {
            proto: Protocol::Tcp,
            source: peer,
            destination: local,
            data,
        };
        match incoming.try_send(pkt) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => break,
        }
    }
    writers.lock().ignore_poison().remove(&(local, peer));
    writer.abort();
}

/// Private and other non-loopback IPv4 addresses of this machine's interfaces, for when none are
/// configured.
pub fn lan_ips() -> Vec<IpAddr> {
    let mut ips: Vec<IpAddr> = local_ip_address::list_afinet_netifas()
        .unwrap_or_default()
        .into_iter()
        .map(|(_, ip)| ip)
        .filter(|ip| match ip {
            IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified(),
            IpAddr::V6(_) => false,
        })
        .collect();
    ips.sort();
    ips.dedup();
    ips
}

/// Those of [`lan_ips`] on adapters with a default gateway: where other devices can be. It leaves
/// out the host-only adapters of virtual machines, containers and most VPNs, whose addresses no
/// phone can reach and which can change with every restart of the PC.
pub fn routed_lan_ips() -> Vec<IpAddr> {
    routed(lan_ips(), &adapters())
}

/// An adapter's IPv4 addresses and default gateways.
#[derive(Debug, Default)]
struct Adapter {
    ips: Vec<Ipv4Addr>,
    gateways: Vec<Ipv4Addr>,
}

/// The addresses in `ips` that an adapter with a gateway has. 0.0.0.0, which full-tunnel VPNs show
/// as theirs, is none.
fn routed(ips: Vec<IpAddr>, adapters: &[Adapter]) -> Vec<IpAddr> {
    let routed: Vec<IpAddr> = adapters
        .iter()
        .filter(|a| a.gateways.iter().any(|g| !g.is_unspecified()))
        .flat_map(|a| a.ips.iter().copied().map(IpAddr::V4))
        .collect();
    ips.into_iter().filter(|ip| routed.contains(ip)).collect()
}

#[cfg(windows)]
fn adapters() -> Vec<Adapter> {
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, WIN32_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN, SOCKET_ADDRESS};

    /// # Safety
    /// `addr` must be one Windows filled in, with what it points to still there.
    unsafe fn ipv4(addr: &SOCKET_ADDRESS) -> Option<Ipv4Addr> {
        if addr.lpSockaddr.is_null() || (addr.iSockaddrLength as usize) < size_of::<SOCKADDR_IN>() {
            return None;
        }
        // SAFETY: not null and long enough, as just checked, and valid as the caller promises.
        let addr = unsafe { addr.lpSockaddr.cast::<SOCKADDR_IN>().read_unaligned() };
        // SAFETY: every bit pattern is a u32.
        let ip = unsafe { addr.sin_addr.S_un.S_addr };
        (addr.sin_family == AF_INET).then(|| Ipv4Addr::from(ip.to_ne_bytes()))
    }

    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024;
    // The size asked for can be too small again when an adapter appears between two calls.
    for _ in 0..4 {
        // Of u64 for the alignment of the structures in it.
        let mut buffer = vec![0u64; (size as usize).div_ceil(size_of::<u64>())];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: `first` points to at least `size` writable bytes, and `size` outlives the call.
        let result =
            unsafe { GetAdaptersAddresses(AF_INET.0.into(), flags, None, Some(first), &mut size) };
        match WIN32_ERROR(result) {
            WIN32_ERROR(0) => {}
            ERROR_BUFFER_OVERFLOW => continue,
            ERROR_NO_DATA => return Vec::new(),
            e => {
                tracing::warn!(error = e.0, "can't list the network adapters");
                return Vec::new();
            }
        }
        let mut adapters = Vec::new();
        let mut next: *const IP_ADAPTER_ADDRESSES_LH = first;
        // SAFETY: on success Windows left a list in `buffer`, which lives to the end of the loop,
        // and each `Next` is null or the next entry.
        while let Some(adapter) = unsafe { next.as_ref() } {
            next = adapter.Next;
            let mut found = Adapter::default();
            let mut unicast = adapter.FirstUnicastAddress.cast_const();
            // SAFETY: as for the adapters.
            while let Some(entry) = unsafe { unicast.as_ref() } {
                unicast = entry.Next;
                // SAFETY: Windows filled it in, in `buffer`.
                found.ips.extend(unsafe { ipv4(&entry.Address) });
            }
            let mut gateway = adapter.FirstGatewayAddress.cast_const();
            // SAFETY: as for the adapters.
            while let Some(entry) = unsafe { gateway.as_ref() } {
                gateway = entry.Next;
                // SAFETY: Windows filled it in, in `buffer`.
                found.gateways.extend(unsafe { ipv4(&entry.Address) });
            }
            adapters.push(found);
        }
        return adapters;
    }
    tracing::warn!("can't list the network adapters: the list keeps growing");
    Vec::new()
}

#[cfg(target_os = "linux")]
fn adapters() -> Vec<Adapter> {
    let routes = std::fs::read_to_string("/proc/net/route")
        .inspect_err(|e| tracing::warn!("can't read the routes: {e}"))
        .unwrap_or_default();
    let gateways = default_gateways(&routes);
    local_ip_address::list_afinet_netifas()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(name, ip)| match ip {
            IpAddr::V4(ip) => Some(Adapter {
                ips: vec![ip],
                gateways: gateways
                    .iter()
                    .filter(|(of, _)| *of == name)
                    .map(|(_, gateway)| *gateway)
                    .collect(),
            }),
            IpAddr::V6(_) => None,
        })
        .collect()
}

/// The interface and gateway of each default route in the text of `/proc/net/route`, which has
/// addresses as the hex of a native-endian number.
#[cfg(any(target_os = "linux", test))]
fn default_gateways(routes: &str) -> Vec<(String, Ipv4Addr)> {
    routes
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (name, to, gateway) = (fields.next()?, fields.next()?, fields.next()?);
            let gateway = u32::from_str_radix(gateway, 16).ok()?;
            (to == "00000000").then(|| (name.to_string(), Ipv4Addr::from(gateway.to_ne_bytes())))
        })
        .collect()
}

/// Which adapters have a gateway is not looked up here, so all count as having one.
#[cfg(not(any(windows, target_os = "linux")))]
fn adapters() -> Vec<Adapter> {
    lan_ips()
        .into_iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(ip) => Some(Adapter {
                ips: vec![ip],
                gateways: vec![Ipv4Addr::LOCALHOST],
            }),
            IpAddr::V6(_) => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_adapters_with_a_gateway_are_routed() {
        let ip = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        let adapter = |ips: &[&str], gateways: &[&str]| Adapter {
            ips: ips.iter().map(|s| ip(s)).collect(),
            gateways: gateways.iter().map(|s| ip(s)).collect(),
        };
        let adapters = [
            adapter(&["192.168.50.150", "192.168.50.151"], &["192.168.50.1"]),
            // Hyper-V, WSL and the like: other devices can't reach them.
            adapter(&["172.25.208.1"], &[]),
            adapter(&["192.168.16.1"], &[]),
            // A VPN that takes all traffic.
            adapter(&["10.8.0.2"], &["0.0.0.0"]),
            adapter(&["10.0.0.7"], &["0.0.0.0", "10.0.0.1"]),
            adapter(&["169.254.83.107"], &["169.254.0.1"]),
        ];
        let ips = |list: &[&str]| -> Vec<IpAddr> { list.iter().map(|s| ip(s).into()).collect() };
        let all = ips(&[
            "10.0.0.7",
            "10.8.0.2",
            "172.25.208.1",
            "192.168.16.1",
            "192.168.50.150",
            "192.168.50.151",
        ]);
        assert_eq!(
            routed(all.clone(), &adapters),
            ips(&["10.0.0.7", "192.168.50.150", "192.168.50.151"])
        );
        assert_eq!(routed(all, &[]), ips(&[]));
    }

    #[test]
    fn this_machines_routed_addresses_are_among_its_addresses() {
        let all = lan_ips();
        let routed = routed_lan_ips();
        println!("{routed:?} of {all:?}");
        assert!(routed.iter().all(|ip| all.contains(ip)));

        // A lookup that finds nothing would pass that. Another one finds the addresses, and on
        // Windows the route table says whether there is a gateway; both find none without a network.
        if cfg!(any(windows, target_os = "linux")) {
            let adapters = adapters();
            let known = |ip: &IpAddr| adapters.iter().any(|a| a.ips.iter().any(|v4| ip == v4));
            assert!(all.iter().all(known), "{all:?} not all in {adapters:?}");
            if cfg!(windows) && local_ip_address::local_ip().is_ok() {
                let gateway = adapters.iter().any(|a| !a.gateways.is_empty());
                assert!(gateway, "no gateway in {adapters:?}");
            }
        }
    }

    #[test]
    fn linux_default_routes_are_read_from_the_route_table() {
        let hex = |s: &str| {
            let n = u32::from_ne_bytes(s.parse::<Ipv4Addr>().unwrap().octets());
            format!("{n:08X}")
        };
        let table = format!(
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\n\
             eth0\t00000000\t{}\t0003\t0\t0\t100\t00000000\n\
             eth0\t{}\t00000000\t0001\t0\t0\t100\t{}\n\
             docker0\t{}\t00000000\t0001\t0\t0\t0\t{}\n\
             wg0\t00000000\t00000000\t0001\t0\t0\t50\t00000000\nshort\n",
            hex("192.168.1.1"),
            hex("192.168.1.0"),
            hex("255.255.255.0"),
            hex("172.17.0.0"),
            hex("255.255.0.0"),
        );
        assert_eq!(
            default_gateways(&table),
            [
                ("eth0".into(), Ipv4Addr::new(192, 168, 1, 1)),
                ("wg0".into(), Ipv4Addr::UNSPECIFIED)
            ]
        );
        assert_eq!(default_gateways(""), []);
    }

    fn binding(username: &[u8]) -> Vec<u8> {
        let mut attrs = Vec::new();
        attrs.extend_from_slice(&[0x80, 0x29, 0x00, 0x03, 1, 2, 3, 0]);
        attrs.extend_from_slice(&0x0006u16.to_be_bytes());
        attrs.extend_from_slice(&(username.len() as u16).to_be_bytes());
        attrs.extend_from_slice(username);
        while attrs.len() % 4 != 0 {
            attrs.push(0);
        }
        let mut m = vec![0x00, 0x01];
        m.extend_from_slice(&(attrs.len() as u16).to_be_bytes());
        m.extend_from_slice(&[0x21, 0x12, 0xA4, 0x42]);
        m.extend_from_slice(&[7; 12]);
        m.extend_from_slice(&attrs);
        m
    }

    #[test]
    fn admits_only_checks_for_our_ufrag() {
        assert!(binding_request_for(&binding(b"abcd:wxyz"), b"abcd"));
        assert!(!binding_request_for(&binding(b"abcde:wxyz"), b"abcd"));
        assert!(!binding_request_for(&binding(b"zzzz:abcd"), b"abcd"));
        assert!(!binding_request_for(&binding(b"abcd"), b"abcd"));
        let mut response = binding(b"abcd:wxyz");
        response[0..2].copy_from_slice(&[0x01, 0x01]);
        assert!(!binding_request_for(&response, b"abcd"));
        let truncated = binding(b"abcd:wxyz");
        assert!(!binding_request_for(
            &truncated[..truncated.len() - 4],
            b"abcd"
        ));
        assert!(!binding_request_for(&[0x80; 200], b"abcd"));
    }

    #[test]
    fn spoofed_checks_cannot_lock_out_a_confirmed_peer() {
        let mut f = Filter::default();
        f.reset(Some("abcd"));
        let check = binding(b"abcd:wxyz");
        let addr = |port| SocketAddr::from(([10, 0, 0, 1], port));
        // The real browser is admitted and str0m answers it.
        assert!(f.admit(addr(1), &check, || true));
        f.confirm(addr(1));
        for port in 100..200 {
            assert!(f.admit(addr(port), &check, || true));
        }
        assert_eq!(f.peers.len(), MAX_PEERS);
        assert!(f.admit(addr(1), &[0x80; 20], || false));
        assert!(f.admit(addr(2), &check, || true));
        assert!(!f.admit(addr(3), &[0x80; 20], || panic!("budget spent")));
        assert!(!f.admit(addr(3), &binding(b"zzzz:wxyz"), || panic!("budget spent")));
    }

    #[tokio::test]
    async fn new_session_closes_old_tcp_connections() {
        let filter = SharedFilter::default();
        filter.lock().unwrap().reset(Some("abcd"));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, _rx) = mpsc::channel(16);
        tokio::spawn(tcp_acceptor(
            listener,
            Arc::new(Semaphore::new(MAX_TCP_CONNS)),
            TcpWriters::default(),
            filter.clone(),
            tx,
        ));
        let mut conn = TcpStream::connect(addr).await.unwrap();
        let check = binding(b"abcd:wxyz");
        let mut framed = (check.len() as u16).to_be_bytes().to_vec();
        framed.extend_from_slice(&check);
        conn.write_all(&framed).await.unwrap();
        let mut b = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_millis(200), conn.read(&mut b)).await;
        assert!(read.is_err(), "closed early: {read:?}");
        filter.lock().unwrap().reset(Some("efgh"));
        let read = tokio::time::timeout(Duration::from_secs(1), conn.read(&mut b)).await;
        assert!(matches!(read, Ok(Ok(0)) | Ok(Err(_))), "{read:?}");
    }

    #[test]
    fn per_ip_slots() {
        let per_ip = PerIp::default();
        let ip: IpAddr = [10, 0, 0, 1].into();
        let a = IpSlot::take(&per_ip, ip).unwrap();
        let _b = IpSlot::take(&per_ip, ip).unwrap();
        assert!(IpSlot::take(&per_ip, ip).is_none());
        assert!(IpSlot::take(&per_ip, [10, 0, 0, 2].into()).is_some());
        drop(a);
        assert!(IpSlot::take(&per_ip, ip).is_some());
    }

    #[test]
    fn bucket_caps_rate() {
        let now = Instant::now();
        let mut b = Bucket::new(10.0, now);
        assert_eq!((0..20).filter(|_| b.take(100.0, 10.0, now)).count(), 10);
        let later = now + Duration::from_millis(100);
        assert_eq!((0..20).filter(|_| b.take(100.0, 10.0, later)).count(), 10);
    }
}
