//! Synchronous handles for the desktop client's authenticated QUIC bridges.
use anyhow::{ensure, Context, Result};
use iroh::{
    endpoint::{presets, BindOpts, Connection, QuicTransportConfig, RecvStream, SendStream},
    Endpoint, EndpointId, RelayMap, RelayMode, RelayUrl, SecretKey, TransportAddr,
};
use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    runtime::Runtime,
};
use uulan_core::{proto::*, target::ConnPath};
mod host;
mod rate_limit;
mod viewer;
pub use host::P2pHostBridge;
pub use viewer::P2pViewerTunnel;
const ALPN: &[u8] = b"uulan/p2p/1";
const HANDSHAKE: Duration = Duration::from_secs(12);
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
fn physical_lan_ipv4_if_tun_active() -> Option<Ipv4Addr> {
    let physical: Vec<(Ipv4Addr, u8)> = uulan_core::discovery::local_links()
        .into_iter()
        .filter(|(ip, kind)| {
            let o = ip.octets();
            matches!(*kind, 1 | 2)
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !(o[0] == 198 && (o[1] & 0xfe) == 18)
        })
        .collect();
    if physical.is_empty() {
        return None;
    }
    if let Ok(sock) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
        if sock.connect("223.5.5.5:53").is_ok() {
            if let Ok(SocketAddr::V4(addr)) = sock.local_addr() {
                if physical.iter().any(|(ip, _)| *ip == *addr.ip()) {
                    return None;
                }
            }
        }
    }
    physical
        .into_iter()
        .min_by_key(|(ip, kind)| (if *kind == 1 { 0u8 } else { 1u8 }, if ip.is_private() { 0u8 } else { 1u8 }))
        .map(|(ip, _)| ip)
}

fn base_builder(secret: Option<SecretKey>, urls: &[String]) -> Result<iroh::endpoint::Builder> {
    let transport = QuicTransportConfig::builder()
        .datagram_send_buffer_size(192 * 1024)
        .datagram_receive_buffer_size(Some(384 * 1024))
        .initial_rtt(Duration::from_millis(50))
        .build();
    let mut builder = Endpoint::builder(presets::N0)
        .alpns(vec![ALPN.to_vec()])
        .transport_config(transport);
    if let Some(key) = secret {
        builder = builder.secret_key(key);
    }
    if !urls.is_empty() {
        let urls = urls
            .iter()
            .map(|u| u.parse::<RelayUrl>())
            .collect::<Result<Vec<_>, _>>()?;
        builder = builder.relay_mode(RelayMode::Custom(RelayMap::from_iter(urls)));
    }
    Ok(builder)
}

async fn bind(secret: Option<SecretKey>, urls: &[String]) -> Result<Endpoint> {
    if let Some(lan_ip) = physical_lan_ipv4_if_tun_active() {
        let builder = base_builder(secret.clone(), urls)?
            .clear_ip_transports()
            .bind_addr(SocketAddr::from((lan_ip, 0)))?
            .bind_addr_with_opts(
                SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
                BindOpts::default().set_is_required(false),
            )?;
        if let Ok(ep) = builder.bind().await {
            return Ok(ep);
        }
    }
    Ok(base_builder(secret, urls)?.bind().await?)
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
