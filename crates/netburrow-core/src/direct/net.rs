//! Windows 实际出口。枚举出的地址只是线索；建连、接收、发出都要核对本次许可与路由。
use crate::RouteKind;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    os::windows::io::AsRawSocket,
    ptr, slice,
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc,
    },
};
use windows_sys::Win32::{
    NetworkManagement::{
        IpHelper::*,
        Ndis::{IfOperStatusUp, NET_LUID_LH},
    },
    Networking::WinSock::*,
};

// 本地房和 RTC 持有同一次选择的克隆。网卡短暂断开后，只有房间工作线程在旧
// 端点及授权都已关闭时，才可把该选择重新锁定到相同 LUID 上的原地址分配。
struct Assignment {
    initial: i64,
    accepted: AtomicI64,
}
impl PartialEq for Assignment {
    fn eq(&self, other: &Self) -> bool {
        self.initial == other.initial
    }
}
impl Eq for Assignment {}

#[derive(Clone, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub id: u64,
    pub index: u32,
    pub ip: IpAddr,
    creation: Arc<Assignment>,
    metric: u32,
    virtual_adapter: bool,
    routes: Vec<Route>,
}

// 即使请求在调试输出中出现，也不带网卡名、地址或本机标识。
impl fmt::Debug for Interface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Interface(…)")
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Route {
    network: IpAddr,
    prefix: u8,
    next_hop: IpAddr,
}
impl Route {
    fn from_row(row: &MIB_IPFORWARD_ROW2) -> Option<Self> {
        if row.Loopback || row.ValidLifetime == 0 {
            return None;
        }
        let prefix = row.DestinationPrefix.PrefixLength;
        let network = ip_of(&row.DestinationPrefix.Prefix)?;
        // IP Helper 对 on-link 路由既可能给同族未指定地址，也可能给全零 SOCKADDR_INET。
        let next_hop = match ip_of(&row.NextHop) {
            Some(ip) if ip.is_ipv4() == network.is_ipv4() => ip,
            None if unsafe {
                row.NextHop.si_family == AF_UNSPEC && row.NextHop.Ipv6.sin6_addr.u.Byte == [0; 16]
            } =>
            {
                if network.is_ipv4() {
                    Ipv4Addr::UNSPECIFIED.into()
                } else {
                    Ipv6Addr::UNSPECIFIED.into()
                }
            }
            _ => return None,
        };
        Some(Self {
            network,
            prefix,
            next_hop,
        })
    }

    fn local_scope(&self, virtual_adapter: bool) -> bool {
        // 接口和路由快照是必要条件，不能证明 VPN 的 /32 公网路由属于本地房。
        // 路由本身也必须完全落在允许的本地单播空间，避免分拆默认路由获得授权。
        if !super::local_address(self.network) {
            return false;
        }
        let prefix_ok = match self.network {
            IpAddr::V4(ip) => {
                let min = match ip.octets()[0] {
                    10 => 8,
                    100 => 10,
                    172 => 12,
                    _ => 16,
                };
                (min..=32).contains(&self.prefix)
            }
            IpAddr::V6(_) => (7..=128).contains(&self.prefix),
        };
        prefix_ok && (self.next_hop.is_unspecified() || virtual_adapter)
    }

    pub(super) fn rank(self, metric: u32) -> (u8, u32) {
        (128 - self.prefix, metric)
    }
}

pub(super) fn unicast(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_loopback() && (1..224).contains(&v4.octets()[0]),
        IpAddr::V6(v6) => {
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && !v6.is_unicast_link_local()
                && v6.to_ipv4().is_none()
        }
    }
}

pub(crate) fn valid_endpoint(addr: SocketAddr) -> bool {
    addr.port() != 0
        && unicast(addr.ip())
        && !matches!(addr, SocketAddr::V6(v) if v.scope_id() != 0 || v.flowinfo() != 0)
}

fn sockaddr(ip: IpAddr) -> SOCKADDR_INET {
    match ip {
        IpAddr::V4(ip) => {
            let mut a = SOCKADDR_IN {
                sin_family: AF_INET,
                ..Default::default()
            };
            a.sin_addr.S_un.S_addr = u32::from_ne_bytes(ip.octets());
            SOCKADDR_INET { Ipv4: a }
        }
        IpAddr::V6(ip) => {
            let mut a = SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                ..Default::default()
            };
            a.sin6_addr.u.Byte = ip.octets();
            SOCKADDR_INET { Ipv6: a }
        }
    }
}

fn ip_of(a: &SOCKADDR_INET) -> Option<IpAddr> {
    // 由 IP Helper 填充；按地址族判别联合体。
    unsafe {
        match a.si_family {
            AF_INET => Some(Ipv4Addr::from(a.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()).into()),
            AF_INET6 => Some(Ipv6Addr::from(a.Ipv6.sin6_addr.u.Byte).into()),
            _ => None,
        }
    }
}

pub fn interfaces() -> Result<Vec<Interface>, String> {
    read_interfaces().map_err(|_| {
        crate::text!(
            "无法读取本机网卡与路由。请检查物理或虚拟网卡后刷新。",
            "Cannot read network adapters and routes. Check your physical or virtual adapter and refresh."
        )
        .into()
    })
}

fn read_interfaces() -> io::Result<Vec<Interface>> {
    let mut entries: *mut MIB_UNICASTIPADDRESS_TABLE = ptr::null_mut();
    let mut routes: *mut MIB_IPFORWARD_TABLE2 = ptr::null_mut();
    let mut out = Vec::new();
    // 两个变长表都由 IP Helper 分配；只在生存期内按系统给出的记录数读取。
    unsafe {
        let rc = GetUnicastIpAddressTable(AF_UNSPEC, &mut entries);
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        let rc = GetIpForwardTable2(AF_UNSPEC, &mut routes);
        if rc != 0 {
            FreeMibTable(entries.cast());
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        let table = slice::from_raw_parts(
            ptr::addr_of!((*routes).Table).cast::<MIB_IPFORWARD_ROW2>(),
            (*routes).NumEntries as usize,
        );
        for row in slice::from_raw_parts(
            ptr::addr_of!((*entries).Table).cast::<MIB_UNICASTIPADDRESS_ROW>(),
            (*entries).NumEntries as usize,
        ) {
            let Some(ip) = ip_of(&row.Address).filter(|&ip| unicast(ip)) else {
                continue;
            };
            if row.DadState != IpDadStatePreferred || row.SkipAsSource || row.InterfaceIndex == 0 {
                continue;
            }
            let mut iface = MIB_IF_ROW2 {
                InterfaceLuid: row.InterfaceLuid,
                ..Default::default()
            };
            if GetIfEntry2(&mut iface) != 0
                || iface.OperStatus != IfOperStatusUp
                || iface.Type == IF_TYPE_SOFTWARE_LOOPBACK
                || iface.InterfaceIndex != row.InterfaceIndex
            {
                continue;
            }
            let mut info = MIB_IPINTERFACE_ROW {
                Family: row.Address.si_family,
                InterfaceLuid: row.InterfaceLuid,
                ..Default::default()
            };
            if GetIpInterfaceEntry(&mut info) != 0 || !info.Connected {
                continue;
            }
            let id = row.InterfaceLuid.Value;
            // MIB_IF_ROW2.InterfaceAndOperStatusFlags 的首位为 HardwareInterface。
            let virtual_adapter = iface.InterfaceAndOperStatusFlags._bitfield & 1 == 0
                || matches!(iface.Type, IF_TYPE_TUNNEL | IF_TYPE_PPP);
            let mut allowed = table
                .iter()
                .filter(|r| {
                    r.InterfaceLuid.Value == id
                        && r.DestinationPrefix.Prefix.si_family == row.Address.si_family
                })
                .filter_map(Route::from_row)
                .filter(|route| route.local_scope(virtual_adapter))
                .collect::<Vec<_>>();
            allowed.sort_unstable();
            allowed.dedup();
            let name = String::from_utf16_lossy(
                &iface.Alias[..iface
                    .Alias
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(iface.Alias.len())],
            );
            out.push(Interface {
                name,
                ip,
                index: row.InterfaceIndex,
                id,
                creation: Arc::new(Assignment {
                    initial: row.CreationTimeStamp,
                    accepted: AtomicI64::new(row.CreationTimeStamp),
                }),
                metric: info.Metric,
                virtual_adapter,
                routes: allowed,
            });
        }
        FreeMibTable(routes.cast());
        FreeMibTable(entries.cast());
    }
    out.sort_by_key(|v| (v.ip.is_ipv6(), v.metric, v.index, v.ip));
    Ok(out)
}

impl Interface {
    pub(super) fn has_local_route(&self) -> bool {
        self.routes
            .iter()
            .any(|r| r.network != self.ip || r.prefix < if self.ip.is_ipv4() { 32 } else { 128 })
    }

    fn current_local_assignment(&self) -> Option<i64> {
        let current = read_interfaces().ok()?.into_iter().find(|nic| {
            nic.id == self.id
                && nic.index == self.index
                && nic.ip == self.ip
                && nic.virtual_adapter == self.virtual_adapter
        })?;
        // 只验证原来允许的网络仍存在；不把新获的路由并入旧许可。
        self.routes
            .iter()
            .any(|r| {
                (r.network != self.ip || r.prefix < if self.ip.is_ipv4() { 32 } else { 128 })
                    && current.routes.contains(r)
            })
            .then_some(current.creation.initial)
    }

    pub(crate) fn local_routes_present(&self) -> bool {
        self.current_local_assignment() == Some(self.creation.accepted.load(Ordering::Acquire))
    }

    pub(crate) fn reclaim_local(&self) -> bool {
        let Some(timestamp) = self.current_local_assignment() else {
            return false;
        };
        self.creation.accepted.store(timestamp, Ordering::Release);
        self.present()
    }

    pub(crate) fn present(&self) -> bool {
        let mut row = MIB_UNICASTIPADDRESS_ROW {
            InterfaceLuid: NET_LUID_LH { Value: self.id },
            Address: sockaddr(self.ip),
            ..Default::default()
        };
        // 同一 IP 失效后被重新分配，也不是启动时选定的那次接口绑定。
        unsafe {
            GetUnicastIpAddressEntry(&mut row) == 0
                && row.InterfaceIndex == self.index
                && row.DadState == IpDadStatePreferred
                && !row.SkipAsSource
                && row.CreationTimeStamp == self.creation.accepted.load(Ordering::Acquire)
        }
    }

    pub(super) fn route(&self, addr: SocketAddr, local: bool) -> Option<(Route, u32)> {
        if !valid_endpoint(addr)
            || addr.is_ipv4() != self.ip.is_ipv4()
            || addr.ip() == self.ip
            || (local && (!super::local_address(self.ip) || !super::local_address(addr.ip())))
            || !self.present()
        {
            return None;
        }
        let mut row = MIB_IPFORWARD_ROW2::default();
        let mut source = SOCKADDR_INET::default();
        let luid = NET_LUID_LH { Value: self.id };
        unsafe {
            if GetBestRoute2(
                &luid,
                self.index,
                &sockaddr(self.ip),
                &sockaddr(addr.ip()),
                0,
                &mut row,
                &mut source,
            ) != 0
                || row.InterfaceIndex != self.index
                || row.InterfaceLuid.Value != self.id
                || ip_of(&source)? != self.ip
            {
                return None;
            }
        }
        let route = Route::from_row(&row)?;
        if local && !self.routes.contains(&route) {
            return None;
        }
        // 接口自己的定向广播地址在路由表中也可能有一条 /32，不能当成普通单播入口。
        if let IpAddr::V4(dest) = addr.ip() {
            if self.routes.iter().any(|r| {
                let IpAddr::V4(net) = r.network else { return false };
                r.next_hop.is_unspecified()
                    && r.prefix < 31
                    && (u32::from(net) | (u32::MAX >> r.prefix)) == u32::from(dest)
            }) {
                return None;
            }
        }
        Some((route, self.metric.saturating_add(row.Metric)))
    }

    pub(crate) fn permits_local(&self, addr: SocketAddr) -> bool {
        self.route(addr, true).is_some()
    }

    pub(super) fn kind(&self, addr: SocketAddr, route: Route, external: bool) -> RouteKind {
        if self.routes.contains(&route) {
            if self.virtual_adapter {
                RouteKind::VirtualLan
            } else {
                RouteKind::Lan
            }
        } else if external || matches!(addr.ip(), IpAddr::V6(ip) if ip.octets()[0] & 0xe0 == 0x20) {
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
        // UNICAST_IF 只控制发送。IFLIST 在内核中独立限制入站；IPv4 出口索引是网络序。
        let set = |option: i32, value: u32| -> io::Result<()> {
            let level = if v4 { IPPROTO_IP } else { IPPROTO_IPV6 };
            unsafe {
                if setsockopt(
                    socket.as_raw_socket() as SOCKET,
                    level,
                    option,
                    ptr::from_ref(&value).cast(),
                    4,
                ) != 0
                {
                    return Err(io::Error::from_raw_os_error(WSAGetLastError()));
                }
            }
            Ok(())
        };
        if v4 {
            set(IP_UNICAST_IF, self.index.to_be())?;
            set(IP_IFLIST, 1)?;
            set(IP_ADD_IFLIST, self.index)?;
        } else {
            set(IPV6_UNICAST_IF, self.index)?;
            set(IPV6_IFLIST, 1)?;
            set(IPV6_ADD_IFLIST, self.index)?;
        }
        socket.set_nonblocking(true)?;
        socket.bind(&SocketAddr::new(self.ip, port).into())?;
        Ok(socket.into())
    }
}
