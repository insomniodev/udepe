//! The local address of received datagrams, and replies sent from it, on
//! sockets bound to wildcard addresses.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use udepe_transport::{Reactor, RecvBatch, SocketId, canonical};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const DEADLINE: Duration = Duration::from_secs(5);

/// A second loopback address; Linux answers on all of 127.0.0.0/8.
const LOOPBACK_2: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

/// Sends a datagram from `client` to `to`, checks that `id` reports `to`'s
/// address as its local address, answers from that address and checks that
/// the answer reaches `client` from `to`.
fn exchange(reactor: &mut Reactor, id: SocketId, client: &UdpSocket, to: SocketAddr) -> Result {
    client.send_to(b"ping", to)?;

    let start = Instant::now();
    let mut batch = RecvBatch::new();
    let (from, local) = 'received: loop {
        assert!(start.elapsed() < DEADLINE, "nothing arrived for {to}");
        reactor.poll(Some(Duration::from_millis(100)))?;
        while let Some(ready) = reactor.next_ready() {
            if reactor.recv(ready, &mut batch)?
                && let Some(received) = batch.iter().next()
            {
                assert_eq!(received.data, b"ping");
                break 'received (received.from, received.local);
            }
        }
    };
    assert_eq!(canonical(from), client.local_addr()?);
    assert_eq!(local, Some(to.ip()), "sent to {to}");

    reactor.send_from(id, to.ip(), from, b"pong", 4)?;
    let mut buf = [0; 16];
    let (n, reply_from) = client.recv_from(&mut buf)?;
    assert_eq!(&buf[..n], b"pong");
    assert_eq!(
        reply_from, to,
        "the reply comes from where the request went"
    );
    Ok(())
}

fn client(ip: IpAddr) -> Result<UdpSocket> {
    let client = UdpSocket::bind((ip, 0))?;
    client.set_read_timeout(Some(DEADLINE))?;
    Ok(client)
}

#[test]
fn a_wildcard_ipv4_socket_answers_from_the_address_used() -> Result {
    let mut reactor = Reactor::new()?;
    let id = reactor.bind((Ipv4Addr::UNSPECIFIED, 0).into())?;
    let port = reactor.local_addr(id)?.port();
    let client = client(Ipv4Addr::LOCALHOST.into())?;

    for ip in [Ipv4Addr::LOCALHOST, LOOPBACK_2] {
        exchange(&mut reactor, id, &client, (ip, port).into())?;
    }
    Ok(())
}

#[test]
fn a_dual_stack_socket_answers_from_the_address_used() -> Result {
    let mut reactor = Reactor::new()?;
    let id = reactor.bind((Ipv6Addr::UNSPECIFIED, 0).into())?;
    let port = reactor.local_addr(id)?.port();

    // IPv4 destinations are reported, and answered from, as plain IPv4.
    let v4 = client(Ipv4Addr::LOCALHOST.into())?;
    for ip in [Ipv4Addr::LOCALHOST, LOOPBACK_2] {
        exchange(&mut reactor, id, &v4, (ip, port).into())?;
    }
    let v6 = client(Ipv6Addr::LOCALHOST.into())?;
    exchange(&mut reactor, id, &v6, (Ipv6Addr::LOCALHOST, port).into())?;
    Ok(())
}
