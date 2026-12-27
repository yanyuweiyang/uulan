use super::*;
use std::{
    io::Read,
    net::{TcpStream as Tcp, UdpSocket as Udp},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Barrier,
    },
    thread,
};
use tokio::net::{TcpListener, UdpSocket};
use uulan_core::net::{read_msg, write_msg};

const TOKEN: u32 = 0x87123456;
fn packet(ty: u8) -> Vec<u8> {
    let mut w = Writer::with_capacity(12);
    w.udp_header(ty, 0, TOKEN).u32(1);
    w.0
}

struct Fixture {
    viewer: P2pViewerTunnel,
    attempts: Arc<AtomicUsize>,
    _server: Worker,
}
impl Fixture {
    fn new() -> Self {
        let server = Worker::new().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let remote = server.rt().block_on(async move {
            let listener = TcpListener::bind(local(0)).await.unwrap();
            let tcp = listener.local_addr().unwrap().port();
            let udp = UdpSocket::bind(local(0)).await.unwrap();
            let port = udp.local_addr().unwrap().port();
            tokio::spawn(async move {
                let mut buf = [0; 128];
                loop {
                    let (n, addr) = udp.recv_from(&mut buf).await.unwrap();
                    udp.send_to(&buf[..n], addr).await.unwrap();
                }
            });
            tokio::spawn(async move {
                loop {
                    let (mut s, _) = listener.accept().await.unwrap();
                    let count = count.clone();
                    tokio::spawn(async move {
                        let first = read_frame(&mut s).await.unwrap();
                        if first[0] == FILE_HELLO {
                            assert_eq!(first[1..], TOKEN.to_le_bytes());
                            write_frame(&mut s, &[FILE_HELLO, 0]).await.unwrap();
                        } else {
                            count.fetch_add(1, Ordering::SeqCst);
                            if first[1] != 42 {
                                write_frame(&mut s, &[T_HELLO_ACK, 1]).await.unwrap();
                                return;
                            }
                            write_frame(&mut s, &[T_CURSOR_SET, 1]).await.unwrap();
                            let mut reply = vec![T_HELLO_ACK, 0];
                            reply.extend_from_slice(&TOKEN.to_le_bytes());
                            reply.extend_from_slice(&port.to_le_bytes());
                            write_frame(&mut s, &reply).await.unwrap();
                        }
                        let mut b = [0];
                        let _ = s.read(&mut b).await;
                    });
                }
            });
            let endpoint = Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .alpns(vec![ALPN.to_vec()])
                .bind()
                .await
                .unwrap();
            let addr = endpoint.addr();
            tokio::spawn(host::accept(endpoint, Default::default(), tcp, port));
            addr
        });
        let worker = Worker::new().unwrap();
        let endpoint = worker
            .rt()
            .block_on(
                Endpoint::builder(presets::Minimal)
                    .relay_mode(RelayMode::Disabled)
                    .bind(),
            )
            .unwrap();
        let viewer = P2pViewerTunnel::start(worker, endpoint, remote).unwrap();
        Self {
            viewer,
            attempts,
            _server: server,
        }
    }
    fn stream(&self) -> Tcp {
        let s = Tcp::connect(self.viewer.tcp_addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        s
    }
}
#[test]
fn handshake_file_stream_and_dual_udp_return_route() {
    let f = Fixture::new();
    let mut denied = f.stream();
    write_msg(&mut denied, FILE_HELLO, &TOKEN.to_le_bytes()).unwrap();
    let mut b = [0];
    assert!(!matches!(denied.read(&mut b), Ok(1)));
    let mut control = f.stream();
    write_msg(&mut control, T_HELLO, &[42]).unwrap();
    assert_eq!(read_msg(&mut control).unwrap().0, T_CURSOR_SET);
    let (ty, body) = read_msg(&mut control).unwrap();
    assert_eq!((ty, body[0]), (T_HELLO_ACK, 0));
    let proxy = local(u16::from_le_bytes(body[5..7].try_into().unwrap()));
    let mut files = f.stream();
    write_msg(&mut files, FILE_HELLO, &TOKEN.to_le_bytes()).unwrap();
    assert_eq!(read_msg(&mut files).unwrap(), (FILE_HELLO, vec![0]));
    let receiver = Udp::bind(local(0)).unwrap();
    let input = Udp::bind(local(0)).unwrap();
    receiver
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut buf = [0; 128];
    for (s, ty) in [
        (&receiver, U_HELLO),
        (&input, U_MOUSE_MOVE),
        (&input, U_MOUSE_REL),
    ] {
        let payload = packet(ty);
        s.send_to(&payload, proxy).unwrap();
        let (n, _) = receiver.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], payload);
    }
}
#[test]
fn one_identity_cannot_evade_backoff_with_new_streams() {
    let f = Fixture::new();
    for n in 0..6 {
        let mut s = f.stream();
        write_msg(&mut s, T_HELLO, &[0]).unwrap();
        let (ty, body) = read_msg(&mut s).unwrap();
        assert_eq!(ty, T_HELLO_ACK);
        assert_eq!(body[0], if n == 5 { 3 } else { 1 });
    }
    assert_eq!(f.attempts.load(Ordering::SeqCst), 5);
}
#[test]
fn reconnect_after_closing_old_udp_keeps_forwarding() {
    let f = Fixture::new();
    let mut control1 = f.stream();
    write_msg(&mut control1, T_HELLO, &[42]).unwrap();
    assert_eq!(read_msg(&mut control1).unwrap().0, T_CURSOR_SET);
    let (ty, body) = read_msg(&mut control1).unwrap();
    assert_eq!((ty, body[0]), (T_HELLO_ACK, 0));
    let proxy = local(u16::from_le_bytes(body[5..7].try_into().unwrap()));

    let receiver1 = Udp::bind(local(0)).unwrap();
    receiver1.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let payload1 = packet(U_HELLO);
    receiver1.send_to(&payload1, proxy).unwrap();
    let mut buf = [0; 128];
    let (n, _) = receiver1.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], payload1);

    // Close the first local UDP socket while sending another packet through the tunnel so
    // Windows emits WSAECONNRESET (ICMP Port Unreachable) on the tunnel's loopback socket.
    drop(receiver1);
    let trigger = Udp::bind(local(0)).unwrap();
    let _ = trigger.send_to(&packet(U_MOUSE_MOVE), proxy);
    std::thread::sleep(Duration::from_millis(50));
    let _ = trigger.send_to(&packet(U_MOUSE_MOVE), proxy);
    std::thread::sleep(Duration::from_millis(50));

    // Reconnect a second session on the same tunnel and verify UDP forwarding is still alive.
    let mut control2 = f.stream();
    write_msg(&mut control2, T_HELLO, &[42]).unwrap();
    assert_eq!(read_msg(&mut control2).unwrap().0, T_CURSOR_SET);
    let (ty, body) = read_msg(&mut control2).unwrap();
    assert_eq!((ty, body[0]), (T_HELLO_ACK, 0));
    let proxy2 = local(u16::from_le_bytes(body[5..7].try_into().unwrap()));
    let receiver2 = Udp::bind(local(0)).unwrap();
    receiver2.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let payload2 = packet(U_HELLO);
    receiver2.send_to(&payload2, proxy2).unwrap();
    let (n, _) = receiver2.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], payload2);
}

#[test]
fn viewer_reconnects_after_the_quic_connection_is_closed() {
    let f = Fixture::new();
    assert!(f.viewer.path().is_some());

    f.viewer.close_connection_for_test();
    assert!(f.viewer.path().is_none());

    let mut control = f.stream();
    write_msg(&mut control, T_HELLO, &[42]).unwrap();
    assert_eq!(read_msg(&mut control).unwrap().0, T_CURSOR_SET);
    let (ty, body) = read_msg(&mut control).unwrap();
    assert_eq!((ty, body[0]), (T_HELLO_ACK, 0));
    assert!(f.viewer.path().is_some());
}

#[test]
fn viewer_reconnects_concurrent_streams_after_the_quic_connection_is_closed() {
    const CLIENTS: usize = 8;
    let f = Fixture::new();
    f.viewer.close_connection_for_test();

    let ready = Arc::new(Barrier::new(CLIENTS));
    thread::scope(|scope| {
        let mut clients = Vec::with_capacity(CLIENTS);
        for _ in 0..CLIENTS {
            let f = &f;
            let ready = ready.clone();
            clients.push(scope.spawn(move || {
                ready.wait();
                let mut control = f.stream();
                write_msg(&mut control, T_HELLO, &[42]).unwrap();
                assert_eq!(read_msg(&mut control).unwrap().0, T_CURSOR_SET);
                let (ty, body) = read_msg(&mut control).unwrap();
                assert_eq!((ty, body[0]), (T_HELLO_ACK, 0));
            }));
        }
        for client in clients {
            client.join().unwrap();
        }
    });

    assert!(f.viewer.path().is_some());
    assert_eq!(f.attempts.load(Ordering::SeqCst), CLIENTS);
}

#[test]
fn hello_ext_flags_detects_p2p_frame_streams() {
    let mut w = Writer::with_capacity(64);
    w.u8(T_HELLO)
        .u16(VERSION)
        .u16(1920)
        .u16(1080)
        .u16(60)
        .u32(20_000)
        .u8(CODEC_HEVC)
        .u8(0)
        .u32(0)
        .u16(2)
        .bytes(b"pw")
        .u16(0)
        .u16(0)
        .u16(0)
        .u16(0)
        .u16(0)
        .u32(0)
        .u32(EXT_CAPS_VIEWER);
    assert!(host::hello_wants_frame_streams(&w.0));
    assert!(!host::hello_wants_frame_streams(&[T_HELLO, 42]));
}

#[test]
fn p2p_video_uses_per_frame_uni_streams_and_reassembles_fragments() {
    let server = Worker::new().unwrap();
    let remote = server.rt().block_on(async move {
        let listener = TcpListener::bind(local(0)).await.unwrap();
        let tcp = listener.local_addr().unwrap().port();
        let udp = UdpSocket::bind(local(0)).await.unwrap();
        let port = udp.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let (_, addr) = udp.recv_from(&mut buf).await.unwrap(); // U_HELLO
            // Send a 3-fragment U_VIDEO keyframe (2500 bytes at TINY_PAYLOAD = 1024).
            let payload: Vec<u8> = (0..2500usize).map(|i| (i * 31 + 7) as u8).collect();
            let count = payload.len().div_ceil(TINY_PAYLOAD) as u16;
            for (idx, chunk) in payload.chunks(TINY_PAYLOAD).enumerate() {
                let mut pkt = Vec::with_capacity(24 + chunk.len());
                pkt.extend_from_slice(&MAGIC.to_le_bytes());
                pkt.push(U_VIDEO);
                pkt.push(VIDEO_F_KEY | VIDEO_F_TINY);
                pkt.extend_from_slice(&TOKEN.to_le_bytes());
                pkt.extend_from_slice(&1u32.to_le_bytes());
                pkt.extend_from_slice(&(idx as u16).to_le_bytes());
                pkt.extend_from_slice(&count.to_le_bytes());
                pkt.extend_from_slice(&123456u64.to_le_bytes());
                pkt.extend_from_slice(chunk);
                udp.send_to(&pkt, addr).await.unwrap();
            }
        });
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let first = read_frame(&mut s).await.unwrap();
            assert_eq!(first[0], T_HELLO);
            let mut reply = vec![T_HELLO_ACK, 0];
            reply.extend_from_slice(&TOKEN.to_le_bytes());
            reply.extend_from_slice(&port.to_le_bytes());
            write_frame(&mut s, &reply).await.unwrap();
            let mut b = [0];
            let _ = s.read(&mut b).await;
        });
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let addr = endpoint.addr();
        tokio::spawn(host::accept(endpoint, Default::default(), tcp, port));
        addr
    });
    let worker = Worker::new().unwrap();
    let endpoint = worker
        .rt()
        .block_on(
            Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .bind(),
        )
        .unwrap();
    let viewer = P2pViewerTunnel::start(worker, endpoint, remote).unwrap();

    let mut control = Tcp::connect(viewer.tcp_addr()).unwrap();
    control.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    let mut hello = Writer::with_capacity(64);
    hello
        .u16(VERSION)
        .u16(1920)
        .u16(1080)
        .u16(60)
        .u32(20_000)
        .u8(CODEC_HEVC)
        .u8(0)
        .u32(0)
        .u16(2)
        .bytes(b"pw")
        .u16(0)
        .u16(0)
        .u16(0)
        .u16(0)
        .u16(0)
        .u32(0)
        .u32(EXT_CAPS_VIEWER);
    write_msg(&mut control, T_HELLO, &hello.0).unwrap();
    let (ty, body) = read_msg(&mut control).unwrap();
    assert_eq!((ty, body[0]), (T_HELLO_ACK, 0));
    let proxy = local(u16::from_le_bytes(body[5..7].try_into().unwrap()));

    let receiver = Udp::bind(local(0)).unwrap();
    receiver.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    receiver.send_to(&packet(U_HELLO), proxy).unwrap();

    let mut chunks: Vec<Option<Vec<u8>>> = vec![None; 3];
    let mut buf = [0u8; 2048];
    for _ in 0..3 {
        let (n, _) = receiver.recv_from(&mut buf).unwrap();
        assert_eq!(buf[2], U_VIDEO);
        assert_eq!(buf[3], VIDEO_F_KEY | VIDEO_F_TINY);
        let fid = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        let idx = u16::from_le_bytes(buf[12..14].try_into().unwrap()) as usize;
        let cnt = u16::from_le_bytes(buf[14..16].try_into().unwrap());
        assert_eq!((fid, cnt), (1, 3));
        chunks[idx] = Some(buf[24..n].to_vec());
    }
    let got: Vec<u8> = chunks.into_iter().flat_map(|c| c.unwrap()).collect();
    let expected: Vec<u8> = (0..2500usize).map(|i| (i * 31 + 7) as u8).collect();
    assert_eq!(got, expected);
}

#[test]
fn candidate_filter_skips_proxy_tun_and_fake_ip_but_keeps_overlay() {
    assert!(is_fake_ip_v4(Ipv4Addr::new(198, 18, 0, 1)));
    assert!(is_fake_ip_v4(Ipv4Addr::new(198, 19, 255, 254)));
    assert!(!is_fake_ip_v4(Ipv4Addr::new(192, 168, 1, 10)));
    assert!(is_proxy_tun_adapter("Clash", "Wintun Userspace Tunnel"));
    assert!(is_proxy_tun_adapter("Meta", "mihomo tunnel"));
    assert!(!is_proxy_tun_adapter("EasyTier", "Wintun Userspace Tunnel"));
    assert!(!is_proxy_tun_adapter("Tailscale", "Tailscale Tunnel"));
    assert!(is_allowed_overlay_adapter("ZeroTier One", "ZeroTier Virtual Port"));

    let adapters = vec![
        AdapterInfo {
            name: "Clash".into(),
            description: "Meta Tunnel".into(),
            ipv4: vec![(Ipv4Addr::new(198, 18, 0, 1), 2)],
            ipv6: Vec::new(),
        },
        AdapterInfo {
            name: "EasyTier".into(),
            description: "Wintun".into(),
            ipv4: vec![(Ipv4Addr::new(10, 144, 144, 5), 2)],
            ipv6: Vec::new(),
        },
        AdapterInfo {
            name: "WLAN".into(),
            description: "Wi-Fi 6".into(),
            ipv4: vec![(Ipv4Addr::new(192, 168, 1, 50), 1)],
            ipv6: vec!["2409:8a00::1".parse().unwrap()],
        },
    ];
    // Proxy TUN hijacks default route -> select clean Wi-Fi IPv4 + global IPv6.
    let picked = select_bind_addrs_from(&adapters, Some(Ipv4Addr::new(198, 18, 0, 1))).unwrap();
    assert_eq!(picked.0, Ipv4Addr::new(192, 168, 1, 50));
    assert_eq!(picked.1, Some("2409:8a00::1".parse().unwrap()));
    // Clean default route -> defer to OS default bind.
    assert!(select_bind_addrs_from(&adapters, Some(Ipv4Addr::new(192, 168, 1, 50))).is_none());
    // Whitelisted overlay default route -> also allowed.
    assert!(select_bind_addrs_from(&adapters, Some(Ipv4Addr::new(10, 144, 144, 5))).is_none());
}

#[test]
fn quic_transport_config_builds_with_bbr3_and_mtu_cap() {
    let _ = quic_transport_config();
}

#[test]
fn p2p_popout_multiplexes_over_single_quic_connection() {
    const TOK_MAIN: u32 = 0x1001;
    const TOK_AUX: u32 = 0x2002;
    let server = Worker::new().unwrap();
    let remote = server.rt().block_on(async move {
        let listener = TcpListener::bind(local(0)).await.unwrap();
        let tcp = listener.local_addr().unwrap().port();
        let udp = Arc::new(UdpSocket::bind(local(0)).await.unwrap());
        let port = udp.local_addr().unwrap().port();
        let udp_rx = udp.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                let Ok((n, addr)) = udp_rx.recv_from(&mut buf).await else { break };
                if n >= 8 && buf[2] == U_HELLO {
                    let tok = u32::from_le_bytes(buf[4..8].try_into().unwrap());
                    let tag = if tok == TOK_MAIN { 0xAAu8 } else { 0xBBu8 };
                    let payload = vec![tag; 1200];
                    let mut pkt = Vec::with_capacity(24 + payload.len());
                    pkt.extend_from_slice(&MAGIC.to_le_bytes());
                    pkt.push(U_VIDEO);
                    pkt.push(VIDEO_F_KEY | VIDEO_F_TINY);
                    pkt.extend_from_slice(&tok.to_le_bytes());
                    pkt.extend_from_slice(&1u32.to_le_bytes());
                    pkt.extend_from_slice(&0u16.to_le_bytes());
                    pkt.extend_from_slice(&1u16.to_le_bytes());
                    pkt.extend_from_slice(&42u64.to_le_bytes());
                    // Send as single fragment for quick verification.
                    let single_len = TINY_PAYLOAD;
                    pkt.extend_from_slice(&payload[..single_len]);
                    udp_rx.send_to(&pkt, addr).await.unwrap();
                }
            }
        });
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let first = read_frame(&mut s).await.unwrap();
                    let tok = if first[0] == T_HELLO { TOK_MAIN } else { TOK_AUX };
                    let mut reply = vec![T_HELLO_ACK, 0];
                    reply.extend_from_slice(&tok.to_le_bytes());
                    reply.extend_from_slice(&port.to_le_bytes());
                    write_frame(&mut s, &reply).await.unwrap();
                    let mut b = [0];
                    let _ = s.read(&mut b).await;
                });
            }
        });
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let addr = endpoint.addr();
        tokio::spawn(host::accept(endpoint, Default::default(), tcp, port));
        addr
    });
    let worker = Worker::new().unwrap();
    let endpoint = worker
        .rt()
        .block_on(
            Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .bind(),
        )
        .unwrap();
    let viewer = P2pViewerTunnel::start(worker, endpoint, remote).unwrap();

    let mk_hello = |pw: &[u8]| {
        let mut w = Writer::with_capacity(64);
        w.u16(VERSION)
            .u16(1920)
            .u16(1080)
            .u16(60)
            .u32(20_000)
            .u8(CODEC_HEVC)
            .u8(0)
            .u32(0)
            .u16(pw.len() as u16)
            .bytes(pw)
            .u16(0)
            .u16(0)
            .u16(0)
            .u16(0)
            .u16(0)
            .u32(0)
            .u32(EXT_CAPS_VIEWER);
        w.0
    };

    // Primary control stream.
    let mut main_ctl = Tcp::connect(viewer.tcp_addr()).unwrap();
    main_ctl.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    write_msg(&mut main_ctl, T_HELLO, &mk_hello(b"pw")).unwrap();
    let (ty, body) = read_msg(&mut main_ctl).unwrap();
    assert_eq!((ty, body[0]), (T_HELLO_ACK, 0));
    let proxy = local(u16::from_le_bytes(body[5..7].try_into().unwrap()));

    // Popout with wrong parent token must fail at the bridge.
    let mut bad_ctl = Tcp::connect(viewer.tcp_addr()).unwrap();
    bad_ctl.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    let mut bad_body = Vec::new();
    bad_body.extend_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
    bad_body.extend_from_slice(&mk_hello(b""));
    write_msg(&mut bad_ctl, T_POPOUT_HELLO, &bad_body).unwrap();
    assert!(read_msg(&mut bad_ctl).is_err());

    // Valid popout over the exact same tunnel.
    let mut aux_ctl = Tcp::connect(viewer.tcp_addr()).unwrap();
    aux_ctl.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    let mut aux_body = Vec::new();
    aux_body.extend_from_slice(&TOK_MAIN.to_le_bytes());
    aux_body.extend_from_slice(&mk_hello(b""));
    write_msg(&mut aux_ctl, T_POPOUT_HELLO, &aux_body).unwrap();
    let (ty, body) = read_msg(&mut aux_ctl).unwrap();
    assert_eq!((ty, body[0]), (T_HELLO_ACK, 0));
    let aux_tok = u32::from_le_bytes(body[1..5].try_into().unwrap());
    assert_eq!(aux_tok, TOK_AUX);

    let r_main = Udp::bind(local(0)).unwrap();
    let r_aux = Udp::bind(local(0)).unwrap();
    r_main.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    r_aux.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut hm = Writer::with_capacity(12);
    hm.udp_header(U_HELLO, 0, TOK_MAIN).u32(0);
    let mut ha = Writer::with_capacity(12);
    ha.udp_header(U_HELLO, 0, TOK_AUX).u32(0);
    r_main.send_to(&hm.0, proxy).unwrap();
    r_aux.send_to(&ha.0, proxy).unwrap();

    let mut b1 = [0u8; 2048];
    let mut b2 = [0u8; 2048];
    let (n1, _) = r_main.recv_from(&mut b1).unwrap();
    let (n2, _) = r_aux.recv_from(&mut b2).unwrap();
    assert_eq!(u32::from_le_bytes(b1[4..8].try_into().unwrap()), TOK_MAIN);
    assert_eq!(u32::from_le_bytes(b2[4..8].try_into().unwrap()), TOK_AUX);
    assert_eq!(b1[24..n1][0], 0xAA);
    assert_eq!(b2[24..n2][0], 0xBB);
}
