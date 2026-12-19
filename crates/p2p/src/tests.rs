use super::*;
use std::{
    io::Read,
    net::{TcpStream as Tcp, UdpSocket as Udp},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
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
