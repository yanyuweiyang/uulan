use super::*;
use bytes::Bytes;
use iroh::{endpoint::Connection, EndpointAddr};
use std::sync::{Arc, Mutex};
use tokio::{
    net::{TcpListener, UdpSocket},
    sync::{watch, Semaphore},
    time::timeout,
};

const MAX_RX_UNI_STREAMS: usize = 64;
const MAX_RX_UNI_FRAME_BYTES: usize = 8 * 1024 * 1024;

struct Link {
    endpoint: Endpoint,
    remote: EndpointAddr,
    current: watch::Sender<Connection>,
    dialing: tokio::sync::Mutex<()>,
}
impl Link {
    async fn connection(&self) -> Result<Connection> {
        let _guard = self.dialing.lock().await;
        let old = self.current.borrow().clone();
        if old.close_reason().is_none() {
            return Ok(old);
        }
        let new = timeout(HANDSHAKE, self.endpoint.connect(self.remote.clone(), ALPN))
            .await
            .map_err(|_| anyhow::anyhow!("P2P reconnect handshake timed out"))?
            .map_err(|e| anyhow::anyhow!("P2P reconnect handshake failed: {e}"))?;
        self.current.send_replace(new.clone());
        Ok(new)
    }
}
#[derive(Default)]
struct ReturnRoute {
    token: Option<u32>,
    addr: Option<SocketAddr>,
}
pub struct P2pViewerTunnel {
    _worker: Worker,
    tcp: SocketAddr,
    link: Arc<Link>,
}
impl P2pViewerTunnel {
    pub fn connect(endpoint_id: &str, relay_urls: &[String]) -> Result<Self> {
        let id = endpoint_id.parse::<EndpointId>()?;
        let worker = Worker::new()?;
        let endpoint = worker.rt().block_on(bind(None, relay_urls))?;
        Self::start(worker, endpoint, id.into())
    }
    pub(super) fn start(worker: Worker, endpoint: Endpoint, remote: EndpointAddr) -> Result<Self> {
        let (tcp, link) = worker.rt().block_on(async {
            let conn = timeout(HANDSHAKE, endpoint.connect(remote.clone(), ALPN))
                .await
                .map_err(|_| anyhow::anyhow!("P2P initial handshake timed out"))?
                .map_err(|e| anyhow::anyhow!("P2P initial handshake failed: {e}"))?;
            let (current, changes) = watch::channel(conn);
            let link = Arc::new(Link {
                endpoint,
                remote,
                current,
                dialing: Default::default(),
            });
            let listener = TcpListener::bind(local(0)).await?;
            let tcp = listener.local_addr()?;
            let udp = Arc::new(UdpSocket::bind(local(0)).await?);
            let port = udp.local_addr()?.port();
            let route = Arc::new(Mutex::new(ReturnRoute::default()));
            tokio::spawn(datagrams(udp, changes, route.clone()));
            let dial = link.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(forward(stream, dial.clone(), port, route.clone()));
                }
            });
            Ok::<_, anyhow::Error>((tcp, link))
        })?;
        Ok(Self {
            _worker: worker,
            tcp,
            link,
        })
    }
    pub fn tcp_addr(&self) -> SocketAddr {
        self.tcp
    }
    pub fn dial_addr(&self) -> SocketAddr {
        self.tcp
    }
    /// Only a selected IP path qualifies for direct-path bandwidth probing.
    pub fn is_direct(&self) -> bool {
        let c = self.link.current.borrow().clone();
        c.close_reason().is_none() && c.paths().iter().any(|p| p.is_selected() && p.is_ip())
    }

    pub fn path(&self) -> Option<ConnPath> {
        let conn = self.link.current.borrow().clone();
        if conn.close_reason().is_some() {
            return None;
        }
        path(&conn)
    }

    #[cfg(test)]
    pub(super) fn close_connection_for_test(&self) {
        self.link
            .current
            .borrow()
            .close(0u32.into(), b"test disconnect");
    }
}
async fn forward(
    mut tcp: TcpStream,
    link: Arc<Link>,
    port: u16,
    route: Arc<Mutex<ReturnRoute>>,
) -> Result<()> {
    let (tx, rx) = timeout(HANDSHAKE, async {
        let first = read_frame(&mut tcp).await?;
        ensure!(
            matches!(first[0], T_HELLO | FILE_HELLO),
            "unexpected local stream"
        );
        let c = link.connection().await?;
        let (mut tx, mut rx) = c.open_bi().await?;
        write_frame(&mut tx, &first).await?;
        if first[0] == T_HELLO {
            let mut f = ack(&mut rx, &mut tcp).await?;
            if f[1] == 0 && f.len() >= 8 {
                f[6..8].copy_from_slice(&port.to_le_bytes());
                let token = u32::from_le_bytes(f[2..6].try_into()?);
                *route.lock().unwrap() = ReturnRoute {
                    token: Some(token),
                    addr: None,
                };
            }
            write_frame(&mut tcp, &f).await?;
            if f[1] != 0 {
                anyhow::bail!("host refused HELLO")
            }
        }
        Ok::<_, anyhow::Error>((tx, rx))
    })
    .await??;
    pump(tcp, tx, rx).await
}

async fn receive_uni_frame(
    mut rx: RecvStream,
    udp: Arc<UdpSocket>,
    route: Arc<Mutex<ReturnRoute>>,
) {
    let mut hdr = [0u8; super::host::UNI_FRAME_HEADER_LEN];
    if rx.read_exact(&mut hdr).await.is_err() {
        return;
    }
    if hdr[0..2] != MAGIC.to_le_bytes() || hdr[2] != U_VIDEO {
        return;
    }
    let flags = hdr[3];
    let token = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
    let frame_id = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
    let capture_us = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
    let len = u32::from_le_bytes(hdr[20..24].try_into().unwrap()) as usize;
    if len == 0 || len > MAX_RX_UNI_FRAME_BYTES {
        return;
    }
    let authorized = {
        let r = route.lock().unwrap();
        r.token == Some(token)
    };
    if !authorized {
        return;
    }
    let mut payload = vec![0u8; len];
    if rx.read_exact(&mut payload).await.is_err() {
        return;
    }
    let addr = {
        let r = route.lock().unwrap();
        if r.token == Some(token) { r.addr } else { None }
    };
    let Some(addr) = addr else { return };
    // Re-fragment into local loopback U_VIDEO datagrams for `UdpRx`.
    let unit = video_payload_size(flags);
    let count = len.div_ceil(unit);
    if count > u16::MAX as usize {
        return;
    }
    let count_u16 = count as u16;
    let mut pkt = Vec::with_capacity(24 + unit);
    for (idx, chunk) in payload.chunks(unit).enumerate() {
        pkt.clear();
        pkt.extend_from_slice(&MAGIC.to_le_bytes());
        pkt.push(U_VIDEO);
        pkt.push(flags);
        pkt.extend_from_slice(&token.to_le_bytes());
        pkt.extend_from_slice(&frame_id.to_le_bytes());
        pkt.extend_from_slice(&(idx as u16).to_le_bytes());
        pkt.extend_from_slice(&count_u16.to_le_bytes());
        pkt.extend_from_slice(&capture_us.to_le_bytes());
        pkt.extend_from_slice(chunk);
        let _ = udp.send_to(&pkt, addr).await;
    }
}

async fn datagrams(
    udp: Arc<UdpSocket>,
    mut changes: watch::Receiver<Connection>,
    route: Arc<Mutex<ReturnRoute>>,
) -> Result<()> {
    let mut buf = vec![0; 65535];
    let uni_slots = Arc::new(Semaphore::new(MAX_RX_UNI_STREAMS));
    loop {
        let c = changes.borrow_and_update().clone();
        loop {
            tokio::select! {
                changed=changes.changed()=>{changed?;break;}
                received=udp.recv_from(&mut buf)=>{
                    let (n,addr)=match received {
                        Ok(v) => v,
                        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                        Err(e) => return Err(e.into()),
                    };
                    let data=&buf[..n];
                    let mut route=route.lock().unwrap();
                    if super::host::authorized_packet(data,route.token){
                        // InputSender uses a different, write-only UDP socket.
                        if data[2]==U_HELLO {route.addr=Some(addr);}
                        let _=c.send_datagram(Bytes::copy_from_slice(data));
                    }
                }
                received=c.read_datagram()=>{
                    let Ok(data)=received else{changes.changed().await?;break};
                    let addr={
                        let route=route.lock().unwrap();
                        if super::host::authorized_packet(&data,route.token){route.addr}else{None}
                    };
                    if let Some(addr)=addr{let _=udp.send_to(&data,addr).await;}
                }
                uni=c.accept_uni()=>{
                    let Ok(rx) = uni else { changes.changed().await?; break };
                    let Ok(permit) = uni_slots.clone().try_acquire_owned() else { continue };
                    let udp = udp.clone();
                    let route = route.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        receive_uni_frame(rx, udp, route).await;
                    });
                }
            }
        }
    }
}
