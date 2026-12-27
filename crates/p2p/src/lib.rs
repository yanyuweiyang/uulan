//! Synchronous handles for the desktop client's authenticated QUIC bridges.
use anyhow::{ensure, Context, Result};
use iroh::{
    endpoint::{
        presets, BindOpts, Connection, IdleTimeout, MtuDiscoveryConfig, QuicTransportConfig,
        RecvStream, SendStream,
    },
    Endpoint, EndpointId, RelayMode, SecretKey, TransportAddr,
};
use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    runtime::Runtime,
};
use uulan_core::{proto::*, target::ConnPath};
pub mod doctor;
mod host;
mod rate_limit;
pub mod relay;
mod viewer;
pub use doctor::{run_doctor, run_doctor_with_fallback, DoctorReport, RelayProbeResult};
pub use host::P2pHostBridge;
pub use relay::{
    build_relay_map, default_relay_urls, normalize_relay_url, probe_relays, RelayProbeSummary,
    RelayRank,
};
pub use viewer::P2pViewerTunnel;
const ALPN: &[u8] = b"uulan/p2p/1";
const HANDSHAKE: Duration = Duration::from_secs(12);
const QUIC_MTU_UPPER_BOUND: u16 = 1380;
const QUIC_KEEP_ALIVE: Duration = Duration::from_secs(5);
const QUIC_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

/// QUIC stream priorities: control always preempts video; keyframes beat P-frames; files sit last.
pub(crate) const PRIO_CONTROL: i32 = 10;
pub(crate) const PRIO_VIDEO_KEY: i32 = 2;
pub(crate) const PRIO_VIDEO_DELTA: i32 = 0;
pub(crate) const PRIO_FILES: i32 = -10;

fn local(port: u16) -> SocketAddr {
    (Ipv4Addr::LOCALHOST, port).into()
}

fn video_payload_size(flags: u8) -> usize {
    if flags & VIDEO_F_TINY != 0 {
        TINY_PAYLOAD
    } else if flags & VIDEO_F_SMALL != 0 {
        SMALL_PAYLOAD
    } else {
        MAX_PAYLOAD
    }
}

pub fn generate_secret_key() -> String {
    hex::encode(SecretKey::generate().to_bytes())
}
fn key(s: &str) -> Result<SecretKey> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(s, &mut bytes).context("invalid P2P secret key encoding")?;
    Ok(SecretKey::from_bytes(&bytes))
}
pub fn endpoint_id(s: &str) -> Result<String> {
    Ok(key(s)?.public().to_string())
}
struct Worker(Option<Runtime>);
impl Worker {
    fn new() -> Result<Self> {
        Ok(Self(Some(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?,
        )))
    }
    fn rt(&self) -> &Runtime {
        self.0.as_ref().unwrap()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_timeout(Duration::from_millis(800));
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct AdapterInfo {
    pub(crate) name: String,
    pub(crate) description: String,
    /// `(ip, is_physical_ethernet_or_wifi)` where `if_type` priority is `0` wired, `1` Wi-Fi, `2` overlay.
    pub(crate) ipv4: Vec<(Ipv4Addr, u8)>,
    /// Preferred (non-DAD-failed, non-link-local, non-loopback) IPv6 unicast addresses.
    pub(crate) ipv6: Vec<Ipv6Addr>,
}

/// Returns true for Clash/Mihomo/Sing-box Fake-IP space (`198.18.0.0/15`).
pub(crate) fn is_fake_ip_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 198 && (o[1] & 0xfe) == 18
}

/// Returns true for virtual overlay VPN adapters that provide real peer-to-peer connectivity.
pub(crate) fn is_allowed_overlay_adapter(name: &str, description: &str) -> bool {
    let hay = format!("{name} {description}").to_ascii_lowercase();
    ["easytier", "tailscale", "zerotier", "wireguard"]
        .iter()
        .any(|needle| hay.contains(needle))
}

/// Returns true for proxy TUN adapters that hijack default routes and break hole punching.
pub(crate) fn is_proxy_tun_adapter(name: &str, description: &str) -> bool {
    if is_allowed_overlay_adapter(name, description) {
        return false;
    }
    let hay = format!("{name} {description}").to_ascii_lowercase();
    ["clash", "mihomo", "sing-box", "singbox", "v2ray", "xray", "nekobox", "shadowsocks", "wintun", "meta tunnel", "utun"]
        .iter()
        .any(|needle| hay.contains(needle))
}

pub(crate) fn is_usable_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() && !ip.is_multicast() && !is_fake_ip_v4(ip)
}

pub(crate) fn is_usable_ipv6(ip: Ipv6Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_unicast_link_local()
}

#[cfg(windows)]
pub(crate) fn adapter_scan() -> Vec<AdapterInfo> {
    use windows::Win32::NetworkManagement::IpHelper::*;
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{
        IpDadStatePreferred, AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
    };
    unsafe fn pwstr_to_string(p: windows::core::PWSTR) -> String {
        if p.is_null() {
            return String::new();
        }
        p.to_string().unwrap_or_default()
    }
    let mut out = Vec::new();
    unsafe {
        let mut size = 64 * 1024u32;
        let mut buf = vec![0u8; size as usize];
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut r = GetAdaptersAddresses(
            AF_UNSPEC.0 as u32,
            flags,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            &mut size,
        );
        if r == 111 {
            buf = vec![0u8; size as usize];
            r = GetAdaptersAddresses(
                AF_UNSPEC.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut _),
                &mut size,
            );
        }
        if r != 0 {
            return out;
        }
        let mut a = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !a.is_null() {
            if (*a).OperStatus == IfOperStatusUp {
                let name = pwstr_to_string((*a).FriendlyName);
                let description = pwstr_to_string((*a).Description);
                let mut info = AdapterInfo {
                    name,
                    description,
                    ipv4: Vec::new(),
                    ipv6: Vec::new(),
                };
                // 6 = Ethernet, 71 = Wi-Fi, 131 = Tunnel, 23 = PPP
                let kind_rank = match (*a).IfType {
                    6 => 0u8,
                    71 => 1u8,
                    _ => 2u8,
                };
                let mut u = (*a).FirstUnicastAddress;
                while !u.is_null() {
                    let sa = (*u).Address.lpSockaddr;
                    if !sa.is_null() {
                        if (*sa).sa_family == AF_INET {
                            let sin = &*(sa as *const SOCKADDR_IN);
                            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr));
                            info.ipv4.push((ip, kind_rank));
                        } else if (*sa).sa_family == AF_INET6 && (*u).DadState == IpDadStatePreferred {
                            let sin6 = &*(sa as *const SOCKADDR_IN6);
                            let ip = Ipv6Addr::from(sin6.sin6_addr.u.Byte);
                            if is_usable_ipv6(ip) {
                                info.ipv6.push(ip);
                            }
                        }
                    }
                    u = (*u).Next;
                }
                out.push(info);
            }
            a = (*a).Next;
        }
    }
    out
}

#[cfg(not(windows))]
pub(crate) fn adapter_scan() -> Vec<AdapterInfo> {
    let mut out = Vec::new();
    for (ip, kind) in uulan_core::discovery::local_links() {
        let rank = match kind {
            1 => 0u8,
            2 => 1u8,
            _ => 2u8,
        };
        out.push(AdapterInfo {
            ipv4: vec![(ip, rank)],
            ..Default::default()
        });
    }
    out
}

/// Picks a clean physical/overlay bind pair when a proxy TUN captures the default route.
pub(crate) fn select_bind_addrs_from(
    adapters: &[AdapterInfo],
    default_route_ip: Option<Ipv4Addr>,
) -> Option<(Ipv4Addr, Option<Ipv6Addr>)> {
    let mut candidates_v4: Vec<(Ipv4Addr, u8)> = Vec::new();
    let mut candidates_v6: Vec<Ipv6Addr> = Vec::new();
    for a in adapters {
        let is_proxy = is_proxy_tun_adapter(&a.name, &a.description)
            || a.ipv4.iter().any(|(ip, _)| is_fake_ip_v4(*ip));
        if is_proxy {
            continue;
        }
        let is_overlay = is_allowed_overlay_adapter(&a.name, &a.description);
        for &(ip, rank) in &a.ipv4 {
            if is_usable_ipv4(ip) {
                let effective_rank = if is_overlay { 2 } else { rank };
                if effective_rank <= 1 || is_overlay {
                    candidates_v4.push((ip, effective_rank));
                }
            }
        }
        for &ip6 in &a.ipv6 {
            if is_usable_ipv6(ip6) {
                candidates_v6.push(ip6);
            }
        }
    }
    if candidates_v4.is_empty() {
        return None;
    }
    // If default route already goes through a clean physical or whitelisted overlay interface, keep OS default bind.
    if let Some(def) = default_route_ip {
        if candidates_v4.iter().any(|(ip, _)| *ip == def) {
            return None;
        }
    }
    let best_v4 = candidates_v4
        .into_iter()
        .min_by_key(|(ip, rank)| (*rank, if ip.is_private() { 0u8 } else { 1u8 }))
        .map(|(ip, _)| ip)?;
    // Prefer globally routable IPv6 (2000::/3) over ULA (fc00::/7).
    let best_v6 = candidates_v6.into_iter().min_by_key(|ip6| {
        if (ip6.segments()[0] & 0xe000) == 0x2000 {
            0u8
        } else {
            1u8
        }
    });
    Some((best_v4, best_v6))
}

fn select_bind_addrs() -> Option<(Ipv4Addr, Option<Ipv6Addr>)> {
    let adapters = adapter_scan();
    let default_ip = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .ok()
        .and_then(|sock| {
            sock.connect("223.5.5.5:53").ok()?;
            match sock.local_addr().ok()? {
                SocketAddr::V4(a) => Some(*a.ip()),
                SocketAddr::V6(_) => None,
            }
        });
    select_bind_addrs_from(&adapters, default_ip)
}

fn quic_transport_config() -> QuicTransportConfig {
    let mut mtu = MtuDiscoveryConfig::default();
    mtu.upper_bound(QUIC_MTU_UPPER_BOUND);
    let mut builder = QuicTransportConfig::builder()
        .datagram_send_buffer_size(256 * 1024)
        .datagram_receive_buffer_size(Some(512 * 1024))
        .initial_rtt(Duration::from_millis(50))
        .keep_alive_interval(QUIC_KEEP_ALIVE)
        .mtu_discovery_config(Some(mtu))
        .congestion_controller_factory(Arc::new(noq_proto::congestion::Bbr3Config::default()));
    if let Ok(idle) = IdleTimeout::try_from(QUIC_IDLE_TIMEOUT) {
        builder = builder.max_idle_timeout(Some(idle));
    }
    builder.build()
}

/// Returns the first usable IPv4 address assigned to an active EasyTier adapter, if present.
pub fn easytier_ipv4() -> Option<Ipv4Addr> {
    for a in adapter_scan() {
        let hay = format!("{} {}", a.name, a.description).to_ascii_lowercase();
        if hay.contains("easytier") {
            if let Some((ip, _)) = a.ipv4.iter().find(|(ip, _)| is_usable_ipv4(*ip)) {
                return Some(*ip);
            }
        }
    }
    None
}

fn base_builder(
    secret: Option<SecretKey>,
    urls: &[String],
    include_defaults: bool,
) -> Result<iroh::endpoint::Builder> {
    let mut builder = Endpoint::builder(presets::N0)
        .alpns(vec![ALPN.to_vec()])
        .transport_config(quic_transport_config());
    if let Some(key) = secret {
        builder = builder.secret_key(key);
    }
    let ordered = relay::apply_cached_order(urls, include_defaults);
    if let Some(map) = relay::build_relay_map(&ordered, include_defaults)? {
        builder = builder.relay_mode(RelayMode::Custom(map));
    }
    Ok(builder)
}

async fn bind_with_fallback(
    secret: Option<SecretKey>,
    urls: &[String],
    include_defaults: bool,
) -> Result<Endpoint> {
    if let Some((lan_ip, opt_v6)) = select_bind_addrs() {
        let mut builder = base_builder(secret.clone(), urls, include_defaults)?
            .clear_ip_transports()
            .bind_addr(SocketAddr::from((lan_ip, 0)))?;
        let v6_target = opt_v6.unwrap_or(Ipv6Addr::UNSPECIFIED);
        builder = builder.bind_addr_with_opts(
            SocketAddr::from((v6_target, 0)),
            BindOpts::default().set_is_required(false),
        )?;
        if let Ok(ep) = builder.bind().await {
            return Ok(ep);
        }
    }
    Ok(base_builder(secret, urls, include_defaults)?.bind().await?)
}

fn path(conn: &Connection) -> Option<ConnPath> {
    let paths = conn.paths();
    let selected = paths
        .iter()
        .find(|p| p.is_selected())
        .or_else(|| paths.iter().find(|p| p.is_ip()))
        .or_else(|| paths.iter().next())?;
    match selected.remote_addr() {
        TransportAddr::Ip(addr) => Some(ConnPath::Direct(addr.to_string())),
        TransportAddr::Relay(url) => Some(ConnPath::Relay(url.to_string())),
        _ => None,
    }
}
// Frames include the message type at index zero. Bound allocation before reading the body.
async fn read_frame(r: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let len = r.read_u32_le().await? as usize;
    ensure!((1..=1 << 20).contains(&len), "invalid frame length");
    let mut frame = vec![0; len];
    r.read_exact(&mut frame).await?;
    Ok(frame)
}
async fn write_frame(w: &mut (impl AsyncWrite + Unpin), f: &[u8]) -> Result<()> {
    w.write_u32_le(f.len() as u32).await?;
    w.write_all(f).await?;
    Ok(())
}
async fn ack(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
) -> Result<Vec<u8>> {
    loop {
        let f = read_frame(r).await?;
        match f[0] {
            T_CURSOR_SHAPE | T_CURSOR_SET => write_frame(w, &f).await?,
            T_HELLO_ACK if f.len() >= 2 => return Ok(f),
            _ => anyhow::bail!("expected HELLO_ACK"),
        }
    }
}
async fn pump(mut tcp: TcpStream, mut send: SendStream, mut recv: RecvStream) -> Result<()> {
    let (mut rd, mut wr) = tcp.split();
    tokio::try_join!(
        async {
            tokio::io::copy(&mut rd, &mut send).await?;
            AsyncWriteExt::shutdown(&mut send).await
        },
        async {
            tokio::io::copy(&mut recv, &mut wr).await?;
            wr.shutdown().await
        }
    )?;
    Ok(())
}
#[cfg(test)]
mod tests;
