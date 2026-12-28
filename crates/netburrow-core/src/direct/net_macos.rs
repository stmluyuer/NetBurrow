//! 原生 Mac 网络边界。路由表只读，接口、原地址和本地前缀由一次选择固定。
//! IP_BOUND_IF 约束发送，入站另用内核提供的 IP_PKTINFO 核对实际网卡和目的地址。
use super::local_address;
use crate::RouteKind;
use quinn::{
    AsyncUdpSocket, UdpPoller,
    udp::{RecvMeta, Transmit},
};
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::BTreeMap,
    ffi::CStr,
    fmt,
    future::Future,
    io::{self, IoSliceMut},
    mem::{size_of, zeroed},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    os::fd::AsRawFd,
    pin::Pin,
    ptr, slice,
    sync::{Arc, Mutex},
    task::{Context, Poll, ready},
    time::{Duration, Instant},
};
use tokio::{
    io::{Interest, ReadBuf},
    net::UdpSocket as AsyncSocket,
};

#[derive(Clone)]
pub struct Interface {
    pub name: String,
    pub id: u64,
    pub index: u32,
    pub ip: IpAddr,
    routes: Vec<Route>,
    virtual_adapter: bool,
    view: Arc<Mutex<Network>>,
}

impl fmt::Debug for Interface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Interface(…)")
    }
}
impl PartialEq for Interface {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.index == other.index
            && self.ip == other.ip
            && self.name == other.name
            && self.routes == other.routes
    }
}
impl Eq for Interface {}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Route {
    index: u32,
    network: IpAddr,
    prefix: u8,
    gateway: Option<IpAddr>,
    blocked: bool,
    scoped: bool,
}

impl Route {
    pub(super) fn rank(self, metric: u32) -> (u8, u32) {
        (128 - self.prefix, metric)
    }

    fn contains(self, addr: IpAddr) -> bool {
        match (self.network, addr) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                (u32::from(a) ^ u32::from(b)).leading_zeros() >= u32::from(self.prefix)
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                (u128::from(a) ^ u128::from(b)).leading_zeros() >= u32::from(self.prefix)
            }
            _ => false,
        }
    }

    fn local(self, tunnel: bool) -> bool {
        if self.blocked || !local_address(self.network) || (!tunnel && self.gateway.is_some()) {
            return false;
        }
        let min = match self.network {
            IpAddr::V4(ip) => match ip.octets()[0] {
                10 => 8,
                100 => 10,
                172 => 12,
                _ => 16,
            },
            IpAddr::V6(_) => 7,
        };
        self.prefix >= min
    }

    fn broadcast(self, ip: IpAddr) -> bool {
        matches!((self.network, ip), (IpAddr::V4(net), IpAddr::V4(dest))
            if self.prefix < 31 && (u32::from(net) | (u32::MAX >> self.prefix)) == u32::from(dest))
    }
}

pub(super) fn unicast(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => !a.is_loopback() && (1..224).contains(&a.octets()[0]),
        IpAddr::V6(a) => {
            !a.is_loopback()
                && !a.is_unspecified()
                && !a.is_multicast()
                && !a.is_unicast_link_local()
                && a.to_ipv4().is_none()
        }
    }
}

pub(crate) fn valid_endpoint(addr: SocketAddr) -> bool {
    addr.port() != 0
        && unicast(addr.ip())
        && !matches!(addr, SocketAddr::V6(v) if v.scope_id() != 0 || v.flowinfo() != 0)
}

fn address(bytes: &[u8]) -> Option<IpAddr> {
    match i32::from(*bytes.get(1)?) {
        libc::AF_INET => Some(Ipv4Addr::from(<[u8; 4]>::try_from(bytes.get(4..8)?).ok()?).into()),
        libc::AF_INET6 => {
            Some(Ipv6Addr::from(<[u8; 16]>::try_from(bytes.get(8..24)?).ok()?).into())
        }
        _ => None,
    }
}

fn endpoint(bytes: &[u8]) -> Option<SocketAddr> {
    let ip = address(bytes)?;
    let port = u16::from_be_bytes(bytes.get(2..4)?.try_into().ok()?);
    Some(SocketAddr::new(ip, port))
}

struct Link {
    name: String,
    id: u64,
    virtual_adapter: bool,
    ips: Vec<IpAddr>,
}

fn links() -> io::Result<BTreeMap<u32, Link>> {
    struct List(*mut libc::ifaddrs);
    impl Drop for List {
        fn drop(&mut self) {
            unsafe { libc::freeifaddrs(self.0) }
        }
    }
    let mut head = ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let _owned = List(head);
    let mut map = BTreeMap::new();
    let mut addresses = Vec::new();
    // ifa_addr 是带 sa_len 的变长结构，不能把短的链路地址硬读成 sockaddr_dl。
    while !head.is_null() {
        let item = unsafe { &*head };
        head = item.ifa_next;
        let flags = item.ifa_flags as i32;
        if item.ifa_name.is_null()
            || item.ifa_addr.is_null()
            || flags & libc::IFF_UP == 0
            || flags & libc::IFF_LOOPBACK != 0
        {
            continue;
        }
        let index = unsafe { libc::if_nametoindex(item.ifa_name) };
        if index == 0 {
            continue;
        }
        let n = unsafe { (*item.ifa_addr).sa_len as usize };
        let bytes = unsafe { slice::from_raw_parts(item.ifa_addr.cast::<u8>(), n) };
        if bytes.get(1) == Some(&(libc::AF_LINK as u8)) && n >= 8 {
            let name = unsafe { CStr::from_ptr(item.ifa_name) }
                .to_string_lossy()
                .into_owned();
            let start = 8 + bytes[5] as usize;
            let Some(hw) = bytes.get(start..start + bytes[6] as usize) else {
                continue;
            };
            let mut identity = Sha256::new();
            identity.update(index.to_ne_bytes());
            identity.update(name.as_bytes());
            identity.update([bytes[4]]);
            identity.update(hw);
            let tunnel = flags & libc::IFF_POINTOPOINT != 0
                || [
                    "utun", "tun", "tap", "ppp", "ipsec", "gif", "bridge", "vlan", "feth", "zt",
                ]
                .iter()
                .any(|prefix| name.starts_with(prefix));
            let id = u64::from_ne_bytes(identity.finalize()[..8].try_into().unwrap());
            map.insert(
                index,
                Link {
                    name,
                    id,
                    virtual_adapter: tunnel,
                    ips: vec![],
                },
            );
        } else if let Some(ip) = address(bytes).filter(|ip| unicast(*ip)) {
            addresses.push((index, ip));
        }
    }
    for (index, ip) in addresses {
        if let Some(link) = map.get_mut(&index) {
            link.ips.push(ip);
        }
    }
    Ok(map)
}

fn bad_route() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

// Darwin 的 sockaddr 以 4 字节对齐，掩码会省略尾部的零，默认路由的掩码甚至可为空。
fn parse_route(h: &libc::rt_msghdr, mut tail: &[u8]) -> io::Result<Option<Route>> {
    let flags = h.rtm_flags;
    if h.rtm_version as i32 != libc::RTM_VERSION
        || h.rtm_type as i32 != libc::RTM_GET
        || h.rtm_index == 0
        || flags & libc::RTF_UP == 0
        || flags & (libc::RTF_LLINFO | libc::RTF_WASCLONED | libc::RTF_MULTICAST) != 0
    {
        return Ok(None);
    }
    let mut parts = [&[][..]; 3];
    for (bit, part) in parts.iter_mut().enumerate() {
        if h.rtm_addrs & (1 << bit) != 0 {
            let len = usize::from(*tail.first().ok_or_else(bad_route)?);
            *part = tail.get(..len).ok_or_else(bad_route)?;
            tail = tail
                .get(len.max(1).next_multiple_of(4)..)
                .ok_or_else(bad_route)?;
        }
    }
    let Some(network) = address(parts[0]) else {
        return Ok(None);
    };
    let (start, width) = if network.is_ipv4() { (4, 4) } else { (8, 16) };
    let prefix = if flags & libc::RTF_HOST != 0 {
        (width * 8) as u8
    } else {
        let mut mask = [0u8; 16];
        for (byte, &n) in mask[..width].iter_mut().zip(parts[2].iter().skip(start)) {
            *byte = n;
        }
        let raw = u128::from_be_bytes(mask);
        let ones = raw.leading_ones();
        if raw.count_ones() != ones {
            return Err(bad_route());
        }
        ones as u8
    };
    let gateway = (flags & libc::RTF_GATEWAY != 0)
        .then(|| address(parts[1]))
        .flatten();
    let blocked = flags
        & (libc::RTF_REJECT
            | libc::RTF_BLACKHOLE
            | libc::RTF_CONDEMNED
            | libc::RTF_DEAD
            | libc::RTF_BROADCAST
            | libc::RTF_LOCAL)
        != 0
        || (flags & libc::RTF_GATEWAY != 0 && gateway.is_none());
    Ok(Some(Route {
        index: u32::from(h.rtm_index),
        network,
        prefix,
        gateway,
        blocked,
        scoped: flags & libc::RTF_IFSCOPE != 0,
    }))
}

fn routes() -> io::Result<Vec<Route>> {
    let mut mib = [
        libc::CTL_NET,
        libc::PF_ROUTE,
        0,
        libc::AF_UNSPEC,
        libc::NET_RT_DUMP,
        0,
    ];
    for _ in 0..3 {
        let mut n = 0;
        let mut read = |out: *mut libc::c_void, count: &mut usize| unsafe {
            libc::sysctl(mib.as_mut_ptr(), 6, out, count, ptr::null_mut(), 0)
        };
        if read(ptr::null_mut(), &mut n) != 0 {
            return Err(io::Error::last_os_error());
        }
        if n > 8 * 1024 * 1024 {
            return Err(bad_route());
        }
        let mut bytes = vec![0u8; n];
        if read(bytes.as_mut_ptr().cast(), &mut n) != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOMEM) {
                continue;
            }
            return Err(err);
        }
        let mut data = bytes.get(..n).ok_or_else(bad_route)?;
        let mut list = Vec::new();
        while !data.is_empty() {
            let fixed = size_of::<libc::rt_msghdr>();
            if data.len() < fixed {
                return Err(bad_route());
            }
            let h = unsafe { data.as_ptr().cast::<libc::rt_msghdr>().read_unaligned() };
            let length = usize::from(h.rtm_msglen);
            let tail = data.get(fixed..length).ok_or_else(bad_route)?;
            if let Some(route) = parse_route(&h, tail)? {
                list.push(route);
            }
            data = &data[length..];
        }
        list.sort_unstable();
        list.dedup();
        return Ok(list);
    }
    Err(bad_route())
}

struct Network {
    updates: Option<Socket>,
    links: BTreeMap<u32, Link>,
    routes: Vec<Route>,
    read_at: Instant,
}

impl Network {
    fn read() -> io::Result<Self> {
        // 只读内核路由通知，不发路由消息。无法订阅时逐次读取，不依赖过期缓存。
        let updates = Socket::new(Domain::from(libc::PF_ROUTE), Type::RAW, None)
            .ok()
            .filter(|s| s.set_nonblocking(true).is_ok());
        Ok(Self {
            updates,
            links: links()?,
            routes: routes()?,
            read_at: Instant::now(),
        })
    }

    fn refresh(&mut self) -> io::Result<()> {
        let mut dirty = self.read_at.elapsed() >= Duration::from_millis(250);
        if let Some(watch) = &self.updates {
            for i in 0..64 {
                let mut message = [0u8; 256];
                let n = unsafe {
                    libc::recv(
                        watch.as_raw_fd(),
                        message.as_mut_ptr().cast(),
                        message.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                if n <= 0 || i == 63 {
                    self.updates = None;
                    break;
                }
                dirty = true;
            }
        }
        if dirty || self.updates.is_none() {
            // 刷新失败也不能回落到旧结果。
            self.routes.clear();
            self.links.clear();
            self.links = links()?;
            self.routes = routes()?;
            self.read_at = Instant::now();
        }
        Ok(())
    }
}

pub fn interfaces() -> Result<Vec<Interface>, String> {
    let network = Network::read().map_err(|_| {
        crate::text!(
            "无法读取 Mac 的网卡和路由。请检查网络权限后刷新。",
            "Cannot read Mac adapters and routes. Check network access and refresh."
        )
        .to_owned()
    })?;
    let view = Arc::new(Mutex::new(network));
    let state = super::lock(&view);
    let mut out = Vec::new();
    for (&index, link) in &state.links {
        for &ip in &link.ips {
            let routes = state
                .routes
                .iter()
                .copied()
                .filter(|r| {
                    r.index == index
                        && r.network.is_ipv4() == ip.is_ipv4()
                        && r.local(link.virtual_adapter)
                })
                .collect();
            out.push(Interface {
                name: link.name.clone(),
                id: link.id,
                index,
                ip,
                routes,
                virtual_adapter: link.virtual_adapter,
                view: view.clone(),
            });
        }
    }
    out.sort_by_key(|n| (n.ip.is_ipv6(), n.virtual_adapter, n.index, n.ip));
    out.dedup();
    Ok(out)
}

impl Interface {
    fn exists(&self, state: &Network) -> bool {
        state.links.get(&self.index).is_some_and(|link| {
            link.id == self.id
                && link.name == self.name
                && link.virtual_adapter == self.virtual_adapter
                && link.ips.contains(&self.ip)
        })
    }

    pub(super) fn has_local_route(&self) -> bool {
        self.routes
            .iter()
            .any(|r| r.network != self.ip || r.prefix < if self.ip.is_ipv4() { 32 } else { 128 })
    }

    pub(crate) fn local_routes_present(&self) -> bool {
        let mut state = super::lock(&self.view);
        // 唤醒后可能先有本机地址，稍晚才装回 VPN 路由。不能在两者之间
        // 复用旧入口或默认路由，也不允许刚加入的其他网段替代原范围。
        if state.refresh().is_err() || !self.exists(&state) {
            return false;
        }
        self.routes.iter().any(|r| {
            (r.network != self.ip || r.prefix < if self.ip.is_ipv4() { 32 } else { 128 })
                && state.routes.contains(r)
                && !state.routes.iter().any(|other| {
                    other.index == self.index
                        && other.blocked
                        && other.network == r.network
                        && other.prefix == r.prefix
                })
        })
    }

    pub(crate) fn present(&self) -> bool {
        let mut state = super::lock(&self.view);
        state.refresh().is_ok() && self.exists(&state)
    }

    pub(super) fn route(&self, addr: SocketAddr, local: bool) -> Option<(Route, u32)> {
        if !valid_endpoint(addr)
            || addr.is_ipv4() != self.ip.is_ipv4()
            || addr.ip() == self.ip
            || (local && (!local_address(addr.ip()) || !local_address(self.ip)))
            || self.routes.iter().any(|r| r.broadcast(addr.ip()))
        {
            return None;
        }
        let mut state = super::lock(&self.view);
        state.refresh().ok()?;
        if !self.exists(&state) {
            return None;
        }
        // 只在绑定的接口内查最长匹配，拒绝已经撤回/替换或新增的局域网范围。
        let route = state
            .routes
            .iter()
            .copied()
            .filter(|r| r.index == self.index && r.contains(addr.ip()))
            .max_by_key(|r| (r.prefix, r.blocked, r.scoped))?;
        if route.blocked || (local && !self.routes.contains(&route)) {
            return None;
        }
        let metric = if route.scoped { 1_000_000 } else { 0 };
        Some((route, metric + self.index))
    }

    pub(crate) fn permits_local(&self, addr: SocketAddr) -> bool {
        self.route(addr, true).is_some()
    }

    pub(super) fn kind(&self, addr: SocketAddr, route: Route, external: bool) -> RouteKind {
        if local_address(self.ip) && local_address(addr.ip()) && self.routes.contains(&route) {
            if self.virtual_adapter {
                RouteKind::VirtualLan
            } else {
                RouteKind::Lan
            }
        } else if external || matches!(addr.ip(), IpAddr::V6(a) if a.octets()[0] & 0xe0 == 0x20) {
            RouteKind::Internet
        } else {
            RouteKind::Direct
        }
    }

    pub(crate) fn bind_udp(&self, port: u16) -> io::Result<UdpSocket> {
        if !self.present() {
            return Err(io::ErrorKind::AddrNotAvailable.into());
        }
        let v4 = self.ip.is_ipv4();
        let socket = Socket::new(
            if v4 { Domain::IPV4 } else { Domain::IPV6 },
            Type::DGRAM,
            Some(Protocol::UDP),
        )?;
        if !v4 {
            socket.set_only_v6(true)?;
        }
        let (level, bound, incoming) = if v4 {
            (libc::IPPROTO_IP, libc::IP_BOUND_IF, libc::IP_PKTINFO)
        } else {
            (
                libc::IPPROTO_IPV6,
                libc::IPV6_BOUND_IF,
                libc::IPV6_RECVPKTINFO,
            )
        };
        for (option, value) in [(bound, self.index), (incoming, 1)] {
            if unsafe {
                libc::setsockopt(
                    socket.as_raw_fd(),
                    level,
                    option,
                    ptr::from_ref(&value).cast(),
                    size_of::<u32>() as _,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        socket.set_nonblocking(true)?;
        socket.bind(&SocketAddr::new(self.ip, port).into())?;
        Ok(socket.into())
    }

    pub(crate) fn quic_socket(&self, socket: UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        Ok(Arc::new(BoundQuic {
            nic: self.clone(),
            io: Arc::new(AsyncSocket::from_std(socket)?),
        }))
    }

    pub(super) fn poll_recv_from(
        &self,
        socket: &AsyncSocket,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<SocketAddr>> {
        for _ in 0..8 {
            ready!(socket.poll_recv_ready(cx))?;
            match socket.try_io(Interest::READABLE, || {
                self.receive(socket, buf.initialize_unfilled())
            }) {
                Ok(Some((addr, n))) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(addr));
                }
                Ok(None) => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    fn receive(
        &self,
        socket: &AsyncSocket,
        buf: &mut [u8],
    ) -> io::Result<Option<(SocketAddr, usize)>> {
        let mut remote = [0u64; 16];
        let mut control = [0u64; 32];
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        let mut msg: libc::msghdr = unsafe { zeroed() };
        msg.msg_name = remote.as_mut_ptr().cast();
        msg.msg_namelen = size_of_val(&remote) as _;
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = size_of_val(&control) as _;
        // 仅核对 recvmsg 此次填入的内核控制信息；缺省、截断或跨接口均不上交。
        unsafe {
            let n = libc::recvmsg(socket.as_raw_fd(), &mut msg, libc::MSG_DONTWAIT);
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            if n == 0
                || msg.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0
                || msg.msg_namelen as usize > size_of_val(&remote)
                || msg.msg_controllen as usize > size_of_val(&control)
            {
                return Ok(None);
            }
            let peer = endpoint(slice::from_raw_parts(
                remote.as_ptr().cast(),
                msg.msg_namelen as usize,
            ));
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                let head = c.read_unaligned();
                let data = libc::CMSG_DATA(c);
                let valid = match (head.cmsg_level, head.cmsg_type) {
                    (libc::IPPROTO_IP, libc::IP_PKTINFO)
                        if head.cmsg_len >= libc::CMSG_LEN(size_of::<libc::in_pktinfo>() as _) =>
                    {
                        let pkt = data.cast::<libc::in_pktinfo>().read_unaligned();
                        pkt.ipi_ifindex == self.index
                            && IpAddr::V4(Ipv4Addr::from(pkt.ipi_addr.s_addr.to_ne_bytes()))
                                == self.ip
                    }
                    (libc::IPPROTO_IPV6, libc::IPV6_PKTINFO)
                        if head.cmsg_len >= libc::CMSG_LEN(size_of::<libc::in6_pktinfo>() as _) =>
                    {
                        let pkt = data.cast::<libc::in6_pktinfo>().read_unaligned();
                        pkt.ipi6_ifindex == self.index
                            && IpAddr::V6(Ipv6Addr::from(pkt.ipi6_addr.s6_addr)) == self.ip
                    }
                    _ => false,
                };
                if valid {
                    return Ok(peer.map(|p| (p, n as usize)));
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        Ok(None)
    }
}

#[derive(Debug)]
struct BoundQuic {
    nic: Interface,
    io: Arc<AsyncSocket>,
}

type Waiting = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;
struct Poller(Arc<AsyncSocket>, Mutex<Option<Waiting>>);

impl fmt::Debug for Poller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Mac UDP poller")
    }
}
impl UdpPoller for Poller {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut wait = super::lock(&self.1);
        let pending = wait.get_or_insert_with(|| {
            let socket = self.0.clone();
            Box::pin(async move { socket.writable().await })
        });
        let result = pending.as_mut().poll(cx);
        if result.is_ready() {
            *wait = None;
        }
        result
    }
}
impl AsyncUdpSocket for BoundQuic {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(Poller(self.io.clone(), Mutex::new(None)))
    }
    fn try_send(&self, tx: &Transmit<'_>) -> io::Result<()> {
        if tx.segment_size.is_some() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let n = self.io.try_send_to(tx.contents, tx.destination)?;
        if n != tx.contents.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    }
    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut buf = ReadBuf::new(&mut bufs[0]);
        let addr = ready!(self.nic.poll_recv_from(&self.io, cx, &mut buf))?;
        let len = buf.filled().len();
        meta[0] = RecvMeta {
            addr,
            len,
            stride: len,
            dst_ip: Some(self.nic.ip),
            ecn: None,
        };
        Poll::Ready(Ok(1))
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.io.local_addr()
    }
}
