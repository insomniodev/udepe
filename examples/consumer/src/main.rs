//! Uses the udepe libraries as an outside project would: three ephemeral
//! sockets on loopback, one of them a relay, and one exchange through it.

use std::error::Error;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use udepe_relay::{Config, Relay};
use udepe_transport::{Reactor, RecvBatch, SocketId};

const DEADLINE: Duration = Duration::from_secs(5);

fn main() -> Result<(), Box<dyn Error>> {
    let ephemeral = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut reactor = Reactor::new()?;
    let upstream = reactor.bind(ephemeral)?;
    let client = reactor.bind(ephemeral)?;
    let mut relay = Relay::bind(ephemeral, Config::new(reactor.local_addr(upstream)?))?;
    let front = relay.local_addr()?;
    let mut batch = RecvBatch::new();

    reactor.send(client, front, b"ping", 4)?;
    let session = receive(&mut relay, &mut reactor, &mut batch, upstream, b"ping")?;
    reactor.send(upstream, session, b"pong", 4)?;
    let from = receive(&mut relay, &mut reactor, &mut batch, client, b"pong")?;
    assert_eq!(from, front, "the reply comes from the relay's address");

    println!("exchanged ping and pong through {front} (session {session})");
    Ok(())
}

/// Turns the relay until `expected` arrives on `sock`, and returns its sender.
fn receive(
    relay: &mut Relay,
    reactor: &mut Reactor,
    batch: &mut RecvBatch,
    sock: SocketId,
    expected: &[u8],
) -> Result<SocketAddr, Box<dyn Error>> {
    let start = Instant::now();
    while start.elapsed() < DEADLINE {
        relay.turn(Some(Duration::from_millis(10)), &mut |_| Ok(()))?;
        reactor.poll(Some(Duration::from_millis(10)))?;
        while let Some(ready) = reactor.next_ready() {
            while reactor.recv(ready, batch)? {
                for received in batch.iter() {
                    if ready == sock && received.data == expected {
                        return Ok(received.from);
                    }
                }
            }
        }
    }
    Err("no datagram arrived".into())
}
