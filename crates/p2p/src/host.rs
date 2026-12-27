use super::*;
use crate::rate_limit::RateLimit;
use bytes::Bytes;
use iroh::endpoint::Connection;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::{net::UdpSocket, sync::oneshot, task::JoinSet, time::timeout};
use uulan_core::target::{P2pState, P2pStatus};

const MAX_INFLIGHT_UNI: usize = 16;
const MAX_LOCAL_ASSEMBLIES: usize = 8;
const MAX_LOCAL_ASM_BYTES: usize = 12 * 1024 * 1024;
const MAX_UNI_FRAME_BYTES: usize = 8 * 1024 * 1024;
const STALE_ASM_MS: u64 = 500;
const STALE_UNI_MS: u64 = 300;
pub(super) const UNI_FRAME_HEADER_LEN: usize = 24;

#[derive(Clone)]
struct ActiveSession {
    conn_id: usize,
    peer: EndpointId,
    primary_token: u32,
    conn: Connection,
    primary_frame_streams: bool,
    aux_tokens: HashMap<u32, bool>,
}

#[derive(Default)]
pub(super) struct Active(Mutex<Option<ActiveSession>>);
impl Active {
    fn primary_token(&self, connection: usize) -> Option<u32> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .filter(|s| s.conn_id == connection)
            .map(|s| s.primary_token)
    }

    fn session_for_packet(&self, connection: usize, token: u32) -> Option<bool> {
        let g = self.0.lock().unwrap();
        let s = g.as_ref().filter(|s| s.conn_id == connection)?;
        if token == s.primary_token {
            Some(s.primary_frame_streams)
        } else {
            s.aux_tokens.get(&token).copied()
        }
    }

    fn token_alive(&self, connection: usize, token: u32) -> bool {
        self.session_for_packet(connection, token).is_some()
    }
}

struct SessionGuard(Arc<Active>, usize, u32);
impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut active = self.0 .0.lock().unwrap();
        if active
            .as_ref()
            .is_some_and(|s| s.conn_id == self.1 && s.primary_token == self.2)
        {
            *active = None;
        }
    }
}

struct AuxGuard(Arc<Active>, usize, u32);
impl Drop for AuxGuard {
    fn drop(&mut self) {
        let mut active = self.0 .0.lock().unwrap();
        if let Some(s) = active.as_mut().filter(|s| s.conn_id == self.1) {
            s.aux_tokens.remove(&self.2);
        }
    }
}

struct LocalFrameAsm {
    count: u16,
    got: u16,
    unit: usize,
    flags: u8,
    cap: u64,
    last_len: usize,
    created: Instant,
    have: Vec<bool>,
    data: Vec<u8>,
}

struct InflightUni {
    key: bool,
    started: Instant,
    cancel: Option<oneshot::Sender<()>>,
}

struct FrameStreamSender {
    assemblies: HashMap<u32, LocalFrameAsm>,
    asm_bytes: usize,
    inflight: VecDeque<InflightUni>,
    last_sent_id: Option<u32>,
}

impl FrameStreamSender {
    fn new() -> Self {
        Self {
            assemblies: HashMap::new(),
            asm_bytes: 0,
            inflight: VecDeque::with_capacity(MAX_INFLIGHT_UNI),
            last_sent_id: None,
        }
    }

    fn reset_all(&mut self) {
        self.assemblies.clear();
        self.asm_bytes = 0;
        for mut u in self.inflight.drain(..) {
            if let Some(tx) = u.cancel.take() {
                let _ = tx.send(());
            }
        }
    }

    fn remove_asm(&mut self, id: u32) -> Option<LocalFrameAsm> {
        let asm = self.assemblies.remove(&id)?;
        self.asm_bytes = self.asm_bytes.saturating_sub(asm.data.len());
        Some(asm)
    }

    fn prune_stale_asms(&mut self, now: Instant) {
        let stale_ids: Vec<u32> = self
            .assemblies
            .iter()
            .filter(|(_, a)| now.duration_since(a.created) >= Duration::from_millis(STALE_ASM_MS))
            .map(|(&id, _)| id)
            .collect();
        for id in stale_ids {
            self.remove_asm(id);
        }
    }

    fn evict_oldest_asm(&mut self) -> bool {
        let oldest = self
            .assemblies
            .iter()
            .min_by_key(|(_, a)| a.created)
            .map(|(&id, _)| id);
        match oldest {
            Some(id) => {
                self.remove_asm(id);
                true
            }
            None => false,
        }
    }

    fn push_fragment(&mut self, pkt: &[u8]) -> Option<(u32, u8, u64, Bytes)> {
        if pkt.len() < 24 {
            return None;
        }
        let now = Instant::now();
        self.prune_stale_asms(now);
        let flags = pkt[3];
        let frame_id = u32::from_le_bytes(pkt[8..12].try_into().ok()?);
        let idx = u16::from_le_bytes(pkt[12..14].try_into().ok()?);
        let count = u16::from_le_bytes(pkt[14..16].try_into().ok()?);
        let cap = u64::from_le_bytes(pkt[16..24].try_into().ok()?);
        let payload = &pkt[24..];
        let unit = video_payload_size(flags);
        if count == 0 || idx >= count || payload.len() > unit {
            return None;
        }
        if let Some(last) = self.last_sent_id {
            if (frame_id.wrapping_sub(last) as i32) <= 0 {
                return None;
            }
        }
        if count == 1 {
            self.last_sent_id = Some(frame_id);
            self.remove_asm(frame_id);
            return Some((frame_id, flags, cap, Bytes::copy_from_slice(payload)));
        }
        let total_cap = (count as usize).checked_mul(unit)?;
        if total_cap > MAX_UNI_FRAME_BYTES {
            return None;
        }
        if !self.assemblies.contains_key(&frame_id) {
            while self.assemblies.len() >= MAX_LOCAL_ASSEMBLIES
                || self.asm_bytes.saturating_add(total_cap) > MAX_LOCAL_ASM_BYTES
            {
                if !self.evict_oldest_asm() {
                    break;
                }
            }
            if self.asm_bytes.saturating_add(total_cap) > MAX_LOCAL_ASM_BYTES {
                return None;
            }
            self.asm_bytes += total_cap;
            self.assemblies.insert(
                frame_id,
                LocalFrameAsm {
                    count,
                    got: 0,
                    unit,
                    flags,
                    cap,
                    last_len: 0,
                    created: now,
                    have: vec![false; count as usize],
                    data: vec![0; total_cap],
                },
            );
        }
        let asm = self.assemblies.get_mut(&frame_id)?;
        let i = idx as usize;
        if asm.count != count || asm.unit != unit || asm.have[i] {
            return None;
        }
        let off = i * unit;
        asm.data[off..off + payload.len()].copy_from_slice(payload);
        asm.have[i] = true;
        asm.got += 1;
        if idx == count - 1 {
            asm.last_len = payload.len();
        }
        if asm.got < asm.count {
            return None;
        }
        let mut done = self.remove_asm(frame_id)?;
        let len = (done.count as usize - 1) * done.unit + done.last_len;
        done.data.truncate(len);
        self.last_sent_id = Some(frame_id);
        let older: Vec<u32> = self
            .assemblies
            .keys()
            .copied()
            .filter(|&id| (id.wrapping_sub(frame_id) as i32) <= 0)
            .collect();
        for id in older {
            self.remove_asm(id);
        }
        Some((frame_id, done.flags, done.cap, Bytes::from(done.data)))
    }

    fn dispatch(
        &mut self,
        c: &Connection,
        tasks: &mut JoinSet<Result<()>>,
        token: u32,
        frame_id: u32,
        flags: u8,
        cap: u64,
        payload: Bytes,
    ) {
        let now = Instant::now();
        let is_key = flags & VIDEO_F_KEY != 0;
        self.inflight
            .retain(|u| u.cancel.as_ref().is_some_and(|tx| !tx.is_closed()));
        if is_key {
            for mut u in self.inflight.drain(..) {
                if let Some(tx) = u.cancel.take() {
                    let _ = tx.send(());
                }
            }
        } else {
            while let Some(front) = self.inflight.front() {
                let stale = !front.key && now.duration_since(front.started) >= Duration::from_millis(STALE_UNI_MS);
                let full = self.inflight.len() >= MAX_INFLIGHT_UNI;
                if stale || full {
                    if let Some(mut old) = self.inflight.pop_front() {
                        if let Some(tx) = old.cancel.take() {
                            let _ = tx.send(());
                        }
                    }
                } else {
                    break;
                }
            }
        }
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        self.inflight.push_back(InflightUni {
            key: is_key,
            started: now,
            cancel: Some(cancel_tx),
        });
        let conn = c.clone();
        tasks.spawn(async move {
            let mut hdr = [0u8; UNI_FRAME_HEADER_LEN];
            hdr[0..2].copy_from_slice(&MAGIC.to_le_bytes());
            hdr[2] = U_VIDEO;
            hdr[3] = flags;
            hdr[4..8].copy_from_slice(&token.to_le_bytes());
            hdr[8..12].copy_from_slice(&frame_id.to_le_bytes());
            hdr[12..20].copy_from_slice(&cap.to_le_bytes());
            hdr[20..24].copy_from_slice(&(payload.len() as u32).to_le_bytes());

            let Ok(mut tx) = tokio::select!(
                res = conn.open_uni() => res,
                _ = &mut cancel_rx => return Ok(()),
            ) else {
                return Ok(());
            };
            let _ = tx.set_priority(if is_key { PRIO_VIDEO_KEY } else { PRIO_VIDEO_DELTA });
            let send = async {
                tx.write_all(&hdr).await?;
                tx.write_all(&payload).await?;
                tx.finish()?;
                Ok::<(), anyhow::Error>(())
            };
            tokio::select! {
                res = send => {
                    if res.is_err() {
                        let _ = tx.reset(0u32.into());
                    }
                }
                _ = &mut cancel_rx => {
                    let _ = tx.reset(0u32.into());
                }
            }
            Ok(())
        });
    }
}

pub(super) fn hello_wants_frame_streams(frame: &[u8]) -> bool {
    if frame.first().copied() != Some(T_HELLO) {
        return false;
    }
    let mut r = Reader::new(&frame[1..]);
    let (Some(_ver), Some(_w), Some(_h), Some(_fps), Some(_kbps), Some(_codec), Some(_flags), Some(_did), Some(pw_len)) =
        (r.u16(), r.u16(), r.u16(), r.u16(), r.u32(), r.u8(), r.u8(), r.u32(), r.u16())
    else {
        return false;
    };
    if r.bytes(pw_len as usize).is_none() {
        return false;
    }
    let (Some(_), Some(_), Some(_), Some(ext)) = (r.bytes(4), r.bytes(6), r.u32(), r.u32()) else {
        return false;
    };
    ext & CAP_P2P_FRAME_STREAMS != 0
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
        Self::start_with_fallback(tcp_port, udp_port, secret_key, relay_urls, true)
    }
    pub fn start_with_fallback(
        tcp_port: u16,
        udp_port: u16,
        secret_key: &str,
        relay_urls: &[String],
        relay_fallback: bool,
    ) -> Result<Self> {
        let worker = Worker::new()?;
        let endpoint = worker
            .rt()
            .block_on(bind_with_fallback(Some(key(secret_key)?), relay_urls, relay_fallback))?;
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
    /// Returns `(endpoint_id, local_iroh_ipv4_udp_port)` for LAN discovery hints.
    pub fn local_hint(&self) -> Option<(String, u16)> {
        let port = self
            .endpoint
            .bound_sockets()
            .into_iter()
            .find(|a| a.is_ipv4() && a.port() > 0)?
            .port();
        Some((self.endpoint.id().to_string(), port))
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
            remote_id: active.as_ref().map(|s| s.peer.fmt_short().to_string()),
            path: active.as_ref().and_then(|s| path(&s.conn)),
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
                    .and_then(|s| Some((s.peer.fmt_short().to_string(), path(&s.conn)?)));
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
    let mut frame_senders: HashMap<u32, FrameStreamSender> = HashMap::new();
    loop {
        tokio::select! {
            pair=c.accept_bi()=>{
                let (tx,rx)=pair?;
                tasks.spawn(stream(c.clone(),active.clone(),limits.clone(),tcp,tx,rx));
            }
            data=c.read_datagram()=>{
                let data=data?;
                if let Some(tok) = packet_token(&data) {
                    if active.token_alive(c.stable_id(), tok) {
                        let _ = sock.send(&data).await;
                    }
                }
            }
            n=sock.recv(&mut buf)=>{
                let n=match n {
                    Ok(v) => v,
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                    Err(e) => return Err(e.into()),
                };
                let pkt = &buf[..n];
                let Some(tok) = packet_token(pkt) else { continue };
                let Some(frame_streams) = active.session_for_packet(c.stable_id(), tok) else { continue };
                frame_senders.retain(|&t, sender| {
                    if active.token_alive(c.stable_id(), t) {
                        true
                    } else {
                        sender.reset_all();
                        false
                    }
                });
                if frame_streams {
                    match pkt[2] {
                        U_VIDEO_FEC | U_VIDEO_FEC_RS => continue,
                        U_VIDEO => {
                            let sender = frame_senders.entry(tok).or_insert_with(FrameStreamSender::new);
                            if let Some((fid, flags, cap, payload)) = sender.push_fragment(pkt) {
                                sender.dispatch(&c, &mut tasks, tok, fid, flags, cap, payload);
                            }
                            continue;
                        }
                        _ => {}
                    }
                }
                let _ = c.send_datagram(Bytes::copy_from_slice(pkt));
            }
            Some(_)=tasks.join_next()=>{}
        }
    }
}

pub(super) fn packet_token(data: &[u8]) -> Option<u32> {
    if data.len() >= 8 && data[..2] == MAGIC.to_le_bytes() {
        Some(u32::from_le_bytes(data[4..8].try_into().ok()?))
    } else {
        None
    }
}

#[allow(dead_code)]
enum GuardKind {
    None,
    Primary(SessionGuard),
    Aux(AuxGuard),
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
    let (tcp, _guard) = timeout(HANDSHAKE, async {
        match first[0] {
            FILE_HELLO => {
                let _ = tx.set_priority(PRIO_FILES);
                ensure!(
                    first.len() == 5
                        && active
                            .primary_token(id)
                            .is_some_and(|t| first[1..] == t.to_le_bytes()),
                    "unauthenticated file stream"
                );
                let mut tcp = TcpStream::connect(local(port)).await?;
                write_frame(&mut tcp, &first).await?;
                Ok::<_, anyhow::Error>((tcp, GuardKind::None))
            }
            T_POPOUT_HELLO => {
                let _ = tx.set_priority(PRIO_CONTROL);
                ensure!(first.len() >= 5, "short popout hello");
                let parent = u32::from_le_bytes(first[1..5].try_into()?);
                ensure!(
                    active.primary_token(id) == Some(parent),
                    "popout parent token mismatch"
                );
                let mut inner = Vec::with_capacity(1 + first.len() - 5);
                inner.push(T_HELLO);
                inner.extend_from_slice(&first[5..]);
                let want_frame_streams = hello_wants_frame_streams(&inner);
                let mut tcp = TcpStream::connect(local(port)).await?;
                write_frame(&mut tcp, &first).await?;
                let f = ack(&mut tcp, &mut tx).await?;
                let guard = if f[1] == 0 {
                    ensure!(f.len() >= 8, "short success ACK");
                    let aux_token = u32::from_le_bytes(f[2..6].try_into()?);
                    let mut g = active.0.lock().unwrap();
                    let s = g.as_mut().filter(|s| s.conn_id == id && s.primary_token == parent);
                    if let Some(s) = s {
                        s.aux_tokens.insert(aux_token, want_frame_streams);
                        GuardKind::Aux(AuxGuard(active.clone(), id, aux_token))
                    } else {
                        anyhow::bail!("primary session closed during popout handshake");
                    }
                } else {
                    GuardKind::None
                };
                write_frame(&mut tx, &f).await?;
                ensure!(f[1] == 0, "host refused POPOUT_HELLO");
                Ok((tcp, guard))
            }
            T_HELLO => {
                let _ = tx.set_priority(PRIO_CONTROL);
                let attempts = limits.entry(peer);
                let mut attempts = attempts.lock().await;
                if attempts.locked() {
                    let mut f = vec![T_HELLO_ACK, 3];
                    f.extend_from_slice("密码尝试过多，请稍后重试".as_bytes());
                    write_frame(&mut tx, &f).await?;
                    tx.finish()?;
                    anyhow::bail!("peer temporarily locked")
                }
                let want_frame_streams = hello_wants_frame_streams(&first);
                let mut tcp = TcpStream::connect(local(port)).await?;
                write_frame(&mut tcp, &first).await?;
                let f = ack(&mut tcp, &mut tx).await?;
                attempts.record(f[1]);
                let guard = if f[1] == 0 {
                    ensure!(f.len() >= 8, "short success ACK");
                    let token = u32::from_le_bytes(f[2..6].try_into()?);
                    *active.0.lock().unwrap() = Some(ActiveSession {
                        conn_id: id,
                        peer,
                        primary_token: token,
                        conn: c.clone(),
                        primary_frame_streams: want_frame_streams,
                        aux_tokens: HashMap::new(),
                    });
                    GuardKind::Primary(SessionGuard(active, id, token))
                } else {
                    GuardKind::None
                };
                write_frame(&mut tx, &f).await?;
                ensure!(f[1] == 0, "host refused HELLO");
                Ok((tcp, guard))
            }
            _ => anyhow::bail!("unexpected P2P stream"),
        }
    })
    .await??;
    pump(tcp, tx, rx).await
}
