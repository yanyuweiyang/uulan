use super::*;
use crate::rate_limit::RateLimit;
use bytes::Bytes;
use iroh::endpoint::Connection;
use std::sync::{Arc, Mutex};
use tokio::{net::UdpSocket, task::JoinSet, time::timeout};
use uulan_core::target::{P2pState, P2pStatus};

#[derive(Default)]
pub(super) struct Active(Mutex<Option<(usize, EndpointId, u32, Connection)>>);
impl Active {
    fn token(&self, connection: usize) -> Option<u32> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(id, _, _, _)| *id == connection)
            .map(|(_, _, t, _)| *t)
    }
}
struct SessionGuard(Arc<Active>, usize, u32);
impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut active = self.0 .0.lock().unwrap();
        if active
            .as_ref()
            .is_some_and(|(id, _, token, _)| *id == self.1 && *token == self.2)
        {
            *active = None;
        }
    }
}
pub struct P2pHostBridge {
    worker: Worker,
    endpoint: Endpoint,
    active: Arc<Active>,
}
impl P2pHostBridge {
    pub fn start(
        tcp_port: u16,
        udp_port: u16,
        secret_key: &str,
        relay_urls: &[String],
    ) -> Result<Self> {
        let worker = Worker::new()?;
        let endpoint = worker
            .rt()
            .block_on(bind(Some(key(secret_key)?), relay_urls))?;
        let active = Arc::new(Active::default());
        worker
            .rt()
            .spawn(accept(endpoint.clone(), active.clone(), tcp_port, udp_port));
        Ok(Self {
            worker,
            endpoint,
            active,
        })
    }
    pub fn status(&self) -> P2pStatus {
        let relay = self
            .endpoint
            .addr()
            .relay_urls()
            .next()
            .map(ToString::to_string);
        let active = self.active.0.lock().unwrap().clone();
        P2pStatus {
            state: if relay.is_some() || active.is_some() {
                P2pState::Online
            } else {
                P2pState::Connecting
            },
            endpoint_id: Some(self.endpoint.id().to_string()),
            relay_url: relay,
            remote_id: active.as_ref().map(|(_, id, _, _)| id.fmt_short().to_string()),
            path: active.as_ref().and_then(|(_, _, _, c)| path(c)),
        }
    }
    pub fn peer(&self) -> Option<(String, ConnPath)> {
        let s = self.status();
        Some((s.remote_id?, s.path?))
    }
    pub fn on_peer_changed(&self, callback: impl Fn(Option<(String, ConnPath)>) + Send + 'static) {
        let active = self.active.clone();
        self.worker.rt().spawn(async move {
            let mut last = None;
            loop {
                let peer = active
                    .0
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|(_, id, _, c)| Some((id.fmt_short().to_string(), path(c)?)));
                if last != peer {
                    last = peer.clone();
                    callback(peer);
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        });
    }
}
pub(super) async fn accept(ep: Endpoint, active: Arc<Active>, tcp: u16, udp: u16) {
    let limits = Arc::new(RateLimit::default());
    while let Some(incoming) = ep.accept().await {
        let limits = limits.clone();
        let active = active.clone();
        tokio::spawn(async move {
            let c = incoming.await?;
            serve(c, active, limits, tcp, udp).await
        });
    }
}
async fn serve(
    c: Connection,
    active: Arc<Active>,
    limits: Arc<RateLimit>,
    tcp: u16,
    udp: u16,
) -> Result<()> {
    let sock = UdpSocket::bind(local(0)).await?;
    sock.connect(local(udp)).await?;
    let mut buf = vec![0; 65535];
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            pair=c.accept_bi()=>{
                let (tx,rx)=pair?;
                tasks.spawn(stream(c.clone(),active.clone(),limits.clone(),tcp,tx,rx));
            }
            data=c.read_datagram()=>{
                let data=data?;
                if authorized_packet(&data,active.token(c.stable_id())){let _=sock.send(&data).await;}
            }
            n=sock.recv(&mut buf)=>{
                let n=match n {
                    Ok(v) => v,
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                    Err(e) => return Err(e.into()),
                };
                if authorized_packet(&buf[..n],active.token(c.stable_id())){
                    let _=c.send_datagram(Bytes::copy_from_slice(&buf[..n]));
                }
            }
            Some(_)=tasks.join_next()=>{}
        }
    }
}
pub(super) fn authorized_packet(data: &[u8], token: Option<u32>) -> bool {
    data.len() >= 8
        && data[..2] == MAGIC.to_le_bytes()
        && token.is_some_and(|t| data[4..8] == t.to_le_bytes())
}
async fn stream(
    c: Connection,
    active: Arc<Active>,
    limits: Arc<RateLimit>,
    port: u16,
    mut tx: SendStream,
    mut rx: RecvStream,
) -> Result<()> {
    let first = timeout(HANDSHAKE, read_frame(&mut rx)).await??;
    let id = c.stable_id();
    let peer = c.remote_id();
    let (tcp, _session) = timeout(HANDSHAKE, async {
        match first[0] {
            FILE_HELLO => {
                ensure!(
                    first.len() == 5
                        && active
                            .token(id)
                            .is_some_and(|t| first[1..] == t.to_le_bytes()),
                    "unauthenticated file stream"
                );
                let mut tcp = TcpStream::connect(local(port)).await?;
                write_frame(&mut tcp, &first).await?;
                Ok::<_, anyhow::Error>((tcp, None))
            }
            T_HELLO => {
                let attempts = limits.entry(peer);
                let mut attempts = attempts.lock().await;
                if attempts.locked() {
                    let mut f = vec![T_HELLO_ACK, 3];
                    f.extend_from_slice("密码尝试过多，请稍后重试".as_bytes());
                    write_frame(&mut tx, &f).await?;
                    tx.finish()?;
                    anyhow::bail!("peer temporarily locked")
                }
                let mut tcp = TcpStream::connect(local(port)).await?;
                write_frame(&mut tcp, &first).await?;
                let f = ack(&mut tcp, &mut tx).await?;
                attempts.record(f[1]);
                let guard = if f[1] == 0 {
                    ensure!(f.len() >= 8, "short success ACK");
                    let token = u32::from_le_bytes(f[2..6].try_into()?);
                    *active.0.lock().unwrap() = Some((id, peer, token, c.clone()));
                    Some(SessionGuard(active, id, token))
                } else {
                    None
                };
                write_frame(&mut tx, &f).await?;
                if guard.is_none() {
                    tx.finish()?;
                    anyhow::bail!("host refused HELLO")
                }
                Ok((tcp, guard))
            }
            _ => anyhow::bail!("unexpected initial message"),
        }
    })
    .await??;
    pump(tcp, tx, rx).await
}
