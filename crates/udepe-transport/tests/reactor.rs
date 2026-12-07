//! The transport through its public API, over loopback.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use udepe_transport::{ErrorKind, Reactor, RecvBatch, SocketId, canonical, send_to};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const DEADLINE: Duration = Duration::from_secs(5);

fn localhost() -> std::io::Result<UdpSocket> {
    UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
}

/// Polls until `want` datagrams arrived on `id`, reading every ready socket
/// until it is drained, and returns them with their senders.
fn receive(reactor: &mut Reactor, id: SocketId, want: usize) -> Result<Vec<(SocketAddr, Vec<u8>)>> {
    let start = Instant::now();
    let mut batch = RecvBatch::new();
    let mut got = Vec::new();
    while got.len() < want {
        assert!(start.elapsed() < DEADLINE, "timed out with {got:?}");
        reactor.poll(Some(Duration::from_millis(100)))?;
        while let Some(ready) = reactor.next_ready() {
            assert_eq!(ready, id, "only the receiver has traffic");
            while reactor.recv(ready, &mut batch)? {
                for received in batch.iter() {
                    got.extend(received.datagrams().map(|d| (received.from, d.to_vec())));
                }
            }
        }
    }
    Ok(got)
}

#[test]
fn canonical_formats_addresses() {
    let ipv4 = Ipv4Addr::new(10, 0, 0, 1);
    let mapped = SocketAddr::from((ipv4.to_ipv6_mapped(), 80));
    assert_eq!(canonical(mapped).to_string(), "10.0.0.1:80");
    let ipv6 = SocketAddr::from((Ipv6Addr::LOCALHOST, 9));
    assert_eq!(canonical(ipv6).to_string(), "[::1]:9");
    let plain = SocketAddr::from((ipv4, 80));
    assert_eq!(canonical(plain), plain);
    assert_eq!(canonical(plain).to_string(), "10.0.0.1:80");
}

#[test]
fn send_reaches_receiver() -> Result {
    let recv = localhost()?;
    assert_eq!(send_to(recv.local_addr()?, b"hello")?, 5);

    let mut buf = [0; 16];
    let (n, _) = recv.recv_from(&mut buf)?;
    assert_eq!(&buf[..n], b"hello");
    Ok(())
}

#[test]
fn send_to_refuses_an_oversized_datagram() {
    let err = send_to((Ipv4Addr::LOCALHOST, 9).into(), &vec![0; 70_000])
        .expect_err("larger than UDP allows");
    assert_eq!(err.kind(), ErrorKind::Oversized);
}

#[test]
fn dual_stack_bind_receives_ipv4_as_mapped() -> Result {
    let mut reactor = Reactor::new()?;
    let id = reactor.bind((Ipv6Addr::UNSPECIFIED, 0).into())?;
    let dest: SocketAddr = (Ipv4Addr::LOCALHOST, reactor.local_addr(id)?.port()).into();
    let sender = localhost()?;
    sender.send_to(b"hello", dest)?;

    let got = receive(&mut reactor, id, 1)?;
    let (from, data) = &got[0];
    assert_eq!(data, b"hello");
    assert!(from.is_ipv6());
    let from = canonical(*from);
    assert!(from.is_ipv4());
    assert_eq!(from.port(), sender.local_addr()?.port());
    Ok(())
}

#[test]
fn round_trips_a_burst() -> Result {
    let mut reactor = Reactor::new()?;
    let sender = reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    let receiver = reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    let dest = reactor.local_addr(receiver)?;

    // Four datagrams in one call: three full segments and a short one.
    reactor.send(sender, dest, b"aaabbbcccd", 3)?;
    reactor.send(sender, dest, b"", 0)?;

    let got = receive(&mut reactor, receiver, 5)?;
    let from = reactor.local_addr(sender)?;
    assert!(got.iter().all(|(addr, _)| *addr == from), "{got:?}");
    let data: Vec<_> = got.into_iter().map(|(_, data)| data).collect();
    assert_eq!(data, [&b"aaa"[..], b"bbb", b"ccc", b"d", b""]);
    Ok(())
}

#[test]
fn connected_socket_only_receives_from_its_peer() -> Result {
    let peer = localhost()?;
    let stranger = localhost()?;
    let mut reactor = Reactor::new()?;
    let id = reactor.connect(peer.local_addr()?)?;
    let local = reactor.local_addr(id)?;

    stranger.send_to(b"stranger", local)?;
    peer.send_to(b"peer", local)?;

    let got = receive(&mut reactor, id, 1)?;
    assert_eq!(got, [(peer.local_addr()?, b"peer".to_vec())]);
    assert!(!reactor.recv(id, &mut RecvBatch::new())?, "stray datagram");
    Ok(())
}

#[test]
fn closed_ids_address_nothing() -> Result {
    let mut reactor = Reactor::new()?;
    let sender = localhost()?;
    let old = reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    let witness = reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    // Loopback delivers before `send_to` returns, so one poll sees both.
    sender.send_to(b"old", reactor.local_addr(old)?)?;
    sender.send_to(b"witness", reactor.local_addr(witness)?)?;

    // Readable when polled, closed before it is handed out.
    reactor.poll(Some(DEADLINE))?;
    reactor.close(old);
    assert_eq!(reactor.next_ready(), Some(witness));
    assert_eq!(reactor.next_ready(), None);
    reactor.close(old);
    let mut batch = RecvBatch::new();
    while reactor.recv(witness, &mut batch)? {}

    // The new socket takes over the old one's storage (the only free one),
    // but not its id.
    let new = reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    assert_ne!(new, old);
    let new_addr = reactor.local_addr(new)?;
    sender.send_to(b"new", new_addr)?;

    assert!(!reactor.recv(old, &mut batch)?);
    let err = reactor
        .send(old, new_addr, b"x", 1)
        .expect_err("send on a closed id");
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert_eq!(err.sent(), 0);
    let err = reactor.local_addr(old).expect_err("address of a closed id");
    assert_eq!(err.kind(), ErrorKind::Fatal);

    let got = receive(&mut reactor, new, 1)?;
    assert_eq!(got, [(sender.local_addr()?, b"new".to_vec())]);
    Ok(())
}

#[test]
fn refusal_surfaces_on_a_later_recv() -> Result {
    let closed = localhost()?.local_addr()?;
    let mut reactor = Reactor::new()?;
    let id = reactor.connect(closed)?;
    reactor.send(id, closed, b"anyone?", 7)?;

    let start = Instant::now();
    let mut batch = RecvBatch::new();
    loop {
        assert!(start.elapsed() < DEADLINE, "no refusal arrived");
        reactor.poll(Some(Duration::from_millis(100)))?;
        if let Some(ready) = reactor.next_ready() {
            assert_eq!(ready, id);
            let err = reactor.recv(id, &mut batch).expect_err("a refusal");
            assert_eq!(err.kind(), ErrorKind::Refused);
            return Ok(());
        }
    }
}

#[test]
fn oversized_datagram_is_not_sent() -> Result {
    let receiver = localhost()?;
    let mut reactor = Reactor::new()?;
    let id = reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    let data = vec![0; 70_000];

    let err = reactor
        .send(id, receiver.local_addr()?, &data, data.len())
        .expect_err("larger than UDP allows");
    assert_eq!(err.kind(), ErrorKind::Oversized);
    assert_eq!(err.sent(), 0);
    Ok(())
}

#[test]
fn poll_times_out_with_nothing_ready() -> Result {
    let mut reactor = Reactor::new()?;
    reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    reactor.poll(Some(Duration::from_millis(10)))?;
    assert_eq!(reactor.next_ready(), None);
    Ok(())
}
