//! webrtc-ice 的常规 STUN 分支另绑通配地址，而 Mux 分支不采集外部候选。
//! 因此在同一批受控 UDP socket 上先做短时 STUN，再把这些 socket 交给 ICE。
use super::{lock, net::Route, valid_endpoint, Attempt, Interface, Stage};
use crate::RouteKind;
use async_trait::async_trait;
use std::{
    any::Any,
    future::poll_fn,
    io,
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    task::Poll,
    time::Duration,
};
use tokio::{
    io::ReadBuf,
    net::UdpSocket,
    time::{timeout_at, Instant},
};
use webrtc::{
    stun::{
        message::{Getter, Message, BINDING_REQUEST, BINDING_SUCCESS},
        xoraddr::XorMappedAddress,
    },
    util::{Conn, Result as IceResult},
};

const HOSTS_PER_FAMILY: usize = 6;
const DISCOVERY: Duration = Duration::from_millis(450);

struct Bound {
    nic: Interface,
    socket: UdpSocket,
    local: SocketAddr,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Path {
    index: usize,
    remote: SocketAddr,
    route: Route,
}

#[derive(Default)]
struct Permission {
    hosts: Vec<SocketAddr>,
    reflexive: Vec<SocketAddr>,
    selected: Option<Path>,
}

pub(super) struct Bundle {
    attempt: Arc<Attempt>,
    sockets: Vec<Bound>,
    permission: Mutex<Permission>,
    offset: AtomicUsize,
}

impl Bundle {
    pub fn bind(
        attempt: Arc<Attempt>,
        nics: Vec<Interface>,
        v4: bool,
        adapter: Option<u16>,
    ) -> Result<Arc<Self>, ()> {
        let mut sockets: Vec<Bound> = Vec::new();
        let mut port = 0;
        for (index, nic) in nics.into_iter().filter(|i| i.ip.is_ipv4() == v4).enumerate() {
            if !attempt.live() {
                return Err(());
            }
            if sockets.len() == HOSTS_PER_FAMILY {
                break;
            }
            if adapter.is_some_and(|i| index != usize::from(i)) || sockets.iter().any(|s| s.nic.ip == nic.ip)
            {
                continue;
            }
            let Ok(socket) = attempt
                .commit(Stage::Negotiating, |_| nic.bind_udp(port))
                .and_then(UdpSocket::from_std)
            else {
                continue;
            };
            let Ok(local) = socket.local_addr() else { continue };
            port = local.port();
            sockets.push(Bound { nic, socket, local });
        }
        if sockets.is_empty() {
            return Err(());
        }
        Ok(Arc::new(Self {
            attempt,
            sockets,
            permission: Mutex::default(),
            offset: AtomicUsize::new(0),
        }))
    }

    pub fn hosts(&self) -> Vec<SocketAddr> {
        self.sockets
            .iter()
            .filter(|s| s.nic.present())
            .map(|s| s.local)
            .collect()
    }

    pub fn has_ip(&self, ip: IpAddr) -> bool {
        self.sockets.iter().any(|s| s.nic.ip == ip && s.nic.present())
    }

    fn route(&self, remote: SocketAddr) -> Option<Path> {
        let local = self.attempt.lease.shared.scope.local;
        self.sockets
            .iter()
            .enumerate()
            .filter_map(|(index, socket)| {
                let (route, metric) = socket.nic.route(remote, local)?;
                Some((route.rank(metric), Path { index, remote, route }))
            })
            .min_by_key(|x| x.0)
            .map(|x| x.1)
    }

    pub fn authorize(&self, hosts: &mut Vec<SocketAddr>, reflexive: &mut Vec<SocketAddr>) -> Result<(), ()> {
        let local = self.attempt.lease.shared.scope.local;
        if hosts.len() > HOSTS_PER_FAMILY
            || reflexive.len() > 8
            || (local && (hosts.len() != 1 || !reflexive.is_empty()))
        {
            return Err(());
        }
        hosts.retain(|a| self.route(*a).is_some());
        reflexive.retain(|a| self.route(*a).is_some());
        if hosts.is_empty() && reflexive.is_empty() {
            return Err(());
        }
        self.attempt
            .commit(Stage::Negotiating, |_| {
                let mut permission = lock(&self.permission);
                if permission.selected.is_some() {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                permission.hosts.clone_from(hosts);
                permission.reflexive.clone_from(reflexive);
                Ok(())
            })
            .map_err(|_| ())
    }

    // 只在 Attempt::commit 内访问 permission。选定后不允许协商其他地址，
    // 也不允许在相同对端地址下悄悄改用别的路由或套接字。
    fn path_locked(&self, permission: &Permission, remote: SocketAddr, discovery: bool) -> Option<Path> {
        let scope = &self.attempt.lease.shared.scope;
        if discovery {
            if permission.selected.is_some() || scope.local || !scope.stun.contains(&remote) {
                return None;
            }
            return self.route(remote);
        }
        if let Some(path) = permission.selected {
            if remote != path.remote {
                return None;
            }
            let nic = &self.sockets[path.index].nic;
            let valid = nic
                .route(remote, self.attempt.lease.shared.scope.local)
                .is_some_and(|(r, _)| r == path.route);
            if !valid {
                // 已持有通信门，不能通过 end 再次取锁。
                self.attempt.ended.store(true, Ordering::Release);
            }
            return valid.then_some(path);
        }
        // 局域网不接受未知地址/端口。公网打洞允许同一已协商 IP 上 NAT 分配另一个
        // 端口，由 ICE 验证其凭据；绝不让动态发现突破许可网卡和对端 IP 范围。
        let local = scope.local;
        if self.attempt.lease.frozen()
            || !permission
                .hosts
                .iter()
                .chain(&permission.reflexive)
                .any(|a| *a == remote || (!local && a.ip() == remote.ip()))
        {
            return None;
        }
        self.route(remote)
    }

    fn allowed(&self, remote: SocketAddr) -> Option<Path> {
        self.attempt
            .commit(Stage::Datagram, |_| {
                Ok(self.path_locked(&lock(&self.permission), remote, false))
            })
            .ok()
            .flatten()
    }

    pub fn select(
        &self,
        remote: SocketAddr,
        publish: impl FnOnce(RouteKind) -> Result<(), ()>,
    ) -> Result<(), ()> {
        self.attempt
            .commit(Stage::Negotiating, |grant| {
                let mut permission = lock(&self.permission);
                let path = self
                    .path_locked(&permission, remote, false)
                    .ok_or(io::ErrorKind::PermissionDenied)?;
                if permission.selected.is_some() || !grant.live() {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                let external = permission.reflexive.iter().any(|a| a.ip() == remote.ip());
                let kind = self.sockets[path.index].nic.kind(remote, path.route, external);
                permission.selected = Some(path);
                publish(kind).map_err(|_| io::ErrorKind::WouldBlock.into())
            })
            .map_err(|_| ())
    }

    pub fn still_selected(&self, addr: SocketAddr) -> bool {
        self.attempt
            .commit(Stage::Established, |_| {
                let permission = lock(&self.permission);
                Ok(permission.selected.is_some()
                    && self.path_locked(&permission, addr, false) == permission.selected)
            })
            .unwrap_or(false)
    }

    async fn read(&self, buf: &mut [u8], discovery: bool) -> io::Result<(usize, SocketAddr, usize)> {
        let stage = if discovery {
            Stage::Negotiating
        } else {
            Stage::Datagram
        };
        poll_fn(|cx| {
            self.attempt
                .commit(stage, |grant| {
                    let permission = lock(&self.permission);
                    let count = self.sockets.len();
                    let first = self.offset.fetch_add(1, Ordering::Relaxed) % count;
                    for i in 0..count {
                        let idx = (first + i) % count;
                        if permission.selected.is_some_and(|path| path.index != idx) {
                            continue;
                        }
                        let mut incoming = ReadBuf::new(buf);
                        let bound = &self.sockets[idx];
                        #[cfg(target_os = "macos")]
                        let received = bound.nic.poll_recv_from(&bound.socket, cx, &mut incoming);
                        #[cfg(windows)]
                        let received = bound.socket.poll_recv_from(cx, &mut incoming);
                        match received {
                            Poll::Ready(Ok(src)) => {
                                if self
                                    .path_locked(&permission, src, discovery)
                                    .is_some_and(|p| p.index == idx)
                                    && grant.live()
                                {
                                    return Ok(Poll::Ready(Ok((incoming.filled().len(), src, idx))));
                                }
                                if self.attempt.ended.load(Ordering::Acquire) || !grant.live() {
                                    return Err(io::ErrorKind::PermissionDenied.into());
                                }
                                cx.waker().wake_by_ref();
                            }
                            // Windows 上其他候选的 ICMP 不可达不代表当前关联的所有候选都已失效。
                            Poll::Ready(Err(e))
                                if matches!(
                                    e.kind(),
                                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
                                ) || e.raw_os_error() == Some(10040) =>
                            {
                                cx.waker().wake_by_ref()
                            }
                            Poll::Ready(Err(e)) => return Err(e),
                            Poll::Pending => {}
                        }
                    }
                    Ok(Poll::Pending)
                })
                .unwrap_or_else(|e| Poll::Ready(Err(e)))
        })
        .await
    }

    async fn write(&self, data: &[u8], path: Path, discovery: bool) -> io::Result<usize> {
        let socket = &self.sockets[path.index].socket;
        loop {
            socket.writable().await?;
            let stage = if discovery {
                Stage::Negotiating
            } else {
                Stage::Datagram
            };
            // writable 期间可能已完成 ICE 提名、换路或离线。早先的 Path 仅是等待
            // 可写的提示；最终核验与 try_send_to 在同一通信门内，不持锁等待网络。
            match self.attempt.commit(stage, |grant| {
                let permission = lock(&self.permission);
                if self.path_locked(&permission, path.remote, discovery) != Some(path) || !grant.live() {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                let n = socket.try_send_to(data, path.remote)?;
                // 与实际提交处于同一关停屏障内，退役后抽取尾样本不遗漏这次写出。
                self.attempt.lease.shared.metrics.written(n);
                Ok(n)
            }) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                result => return result,
            }
        }
    }

    pub async fn discover(&self) -> Vec<SocketAddr> {
        let scope = &self.attempt.lease.shared.scope;
        if scope.local || scope.stun.is_empty() {
            return vec![];
        }
        let mut requests = Vec::new();
        for &server in scope.stun.iter().take(8) {
            let Some(path) = self.route(server) else { continue };
            let mut message = Message::new();
            message.typ = BINDING_REQUEST;
            if message.new_transaction_id().is_err() {
                continue;
            }
            message.write_header();
            requests.push((path, message));
        }
        let mut response = [0u8; 1500];
        let mut found = Vec::new();
        for _ in 0..2 {
            let until = Instant::now() + DISCOVERY;
            for (path, req) in &requests {
                if !self.attempt.live() {
                    return vec![];
                }
                let _ = timeout_at(until, self.write(&req.raw, *path, true)).await;
            }
            while !requests.is_empty() && Instant::now() < until {
                let Ok(Ok((size, src, idx))) = timeout_at(until, self.read(&mut response, true)).await else {
                    break;
                };
                if !requests.iter().any(|(p, _)| p.index == idx && p.remote == src) {
                    continue;
                }
                let mut result = Message::new();
                if result.unmarshal_binary(&response[..size]).is_err() || result.typ != BINDING_SUCCESS {
                    continue;
                }
                let Some(pos) = requests.iter().position(|(p, r)| {
                    p.index == idx
                        && p.remote == src
                        && r.transaction_id == result.transaction_id
                        && self.route(src) == Some(*p)
                }) else {
                    continue;
                };
                let mut mapped = XorMappedAddress::default();
                if mapped.get_from(&result).is_err() {
                    continue;
                }
                let address = SocketAddr::new(mapped.ip, mapped.port);
                if !valid_endpoint(address) || address.is_ipv4() != src.is_ipv4() {
                    continue;
                }
                requests.swap_remove(pos);
                if !found.contains(&address) {
                    found.push(address);
                }
            }
            if requests.is_empty() {
                break;
            }
        }
        found
    }
}

// 库中的 Mux/候选任务即使清理较慢也不能延长 UDP 资源寿命。
pub(super) struct Controlled(pub std::sync::Weak<Bundle>);

impl Controlled {
    fn bundle(&self) -> io::Result<Arc<Bundle>> {
        self.0.upgrade().ok_or_else(|| io::ErrorKind::NotConnected.into())
    }
}

#[async_trait]
impl Conn for Controlled {
    async fn connect(&self, _: SocketAddr) -> IceResult<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported).into())
    }
    async fn recv(&self, _: &mut [u8]) -> IceResult<usize> {
        Err(io::Error::from(io::ErrorKind::Unsupported).into())
    }
    async fn send(&self, _: &[u8]) -> IceResult<usize> {
        Err(io::Error::from(io::ErrorKind::Unsupported).into())
    }
    async fn recv_from(&self, buf: &mut [u8]) -> IceResult<(usize, SocketAddr)> {
        let bundle = self.bundle()?;
        let (n, src, _) = bundle.read(buf, false).await?;
        Ok((n, src))
    }
    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> IceResult<usize> {
        let bundle = self.bundle()?;
        let path = bundle
            .allowed(target)
            .ok_or_else(|| io::Error::from(io::ErrorKind::PermissionDenied))?;
        Ok(bundle.write(buf, path, false).await?)
    }
    fn local_addr(&self) -> IceResult<SocketAddr> {
        Ok(self.bundle()?.sockets[0].local)
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }
    async fn close(&self) -> IceResult<()> {
        if let Some(bundle) = self.0.upgrade() {
            bundle.attempt.end();
        }
        Ok(())
    }
    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}
