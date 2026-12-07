//! Stopping and waking a relay through its handle, from other threads.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use udepe_relay::{Config, Error, Handle, Relay};
use udepe_transport::Received;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// How long a test waits for the relay's thread before failing; a broken
/// stop fails the test instead of hanging it.
const DEADLINE: Duration = Duration::from_secs(5);

/// Long enough for a thread to be waiting in its turn.
const SETTLE: Duration = Duration::from_millis(50);

const TICK: Duration = Duration::from_millis(10);

fn localhost() -> io::Result<UdpSocket> {
    let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    sock.set_nonblocking(true)?;
    Ok(sock)
}

#[expect(clippy::unnecessary_wraps, reason = "the signature of an observer")]
fn ignore(_: Received<'_>) -> io::Result<()> {
    Ok(())
}

fn relay_to(upstream: &UdpSocket) -> Result<(Relay, SocketAddr, Handle)> {
    let relay = Relay::bind(
        (Ipv4Addr::LOCALHOST, 0).into(),
        Config::new(upstream.local_addr()?),
    )?;
    let front = relay.local_addr()?;
    let handle = relay.handle();
    Ok((relay, front, handle))
}

/// Runs `relay` on a thread of its own; the receiver gets the relay back
/// with what `run` returned.
fn run_on_thread(mut relay: Relay) -> mpsc::Receiver<(Relay, std::result::Result<(), Error>)> {
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        let result = relay.run(&mut ignore);
        let _ = done.send((relay, result));
    });
    finished
}

/// Turns the relay until `sock` has a datagram, then returns it.
fn recv_via(relay: &mut Relay, sock: &UdpSocket) -> Result<Vec<u8>> {
    let start = Instant::now();
    let mut buf = [0; 64];
    loop {
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => return Ok(buf[..n].to_vec()),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(err.into()),
        }
        assert!(start.elapsed() < DEADLINE, "no datagram arrived");
        relay.turn(Some(TICK), &mut ignore)?;
    }
}

#[test]
fn stop_ends_run_on_another_thread() -> Result {
    let upstream = localhost()?;
    let (relay, _, handle) = relay_to(&upstream)?;
    let finished = run_on_thread(relay);

    thread::sleep(SETTLE);
    handle.stop();
    let (relay, result) = finished.recv_timeout(DEADLINE)?;
    result?;
    assert!(relay.stopped());
    Ok(())
}

#[test]
fn stop_ends_run_during_a_flood() -> Result {
    let upstream = localhost()?;
    let (relay, front, handle) = relay_to(&upstream)?;
    let flooding = Arc::new(AtomicBool::new(true));
    let flood = {
        let flooding = Arc::clone(&flooding);
        let flooder = localhost()?;
        thread::spawn(move || {
            while flooding.load(Ordering::Relaxed) {
                // A full buffer only means the relay is behind.
                let _ = flooder.send_to(&[0; 8], front);
            }
        })
    };
    let finished = run_on_thread(relay);

    thread::sleep(SETTLE);
    handle.stop();
    let outcome = finished.recv_timeout(DEADLINE);
    flooding.store(false, Ordering::Relaxed);
    flood.join().map_err(|_| "the flood panicked")?;
    let (mut relay, result) = outcome?;
    result?;
    assert!(
        relay.snapshot().client_datagrams > 0,
        "the flood reached the relay"
    );
    Ok(())
}

#[test]
fn a_relay_stopped_before_its_first_turn_does_nothing() -> Result {
    let upstream = localhost()?;
    let (mut relay, front, handle) = relay_to(&upstream)?;
    handle.stop();
    handle.stop();
    assert!(relay.stopped());

    // Neither waits, nor reads what arrives.
    let client = localhost()?;
    client.send_to(b"after the stop", front)?;
    let start = Instant::now();
    relay.turn(None, &mut ignore)?;
    relay.run(&mut ignore)?;
    assert!(start.elapsed() < DEADLINE, "a stopped relay waited");
    assert!(
        upstream.recv_from(&mut [0; 64]).is_err(),
        "a stopped relay forwarded"
    );
    assert_eq!(relay.snapshot().client_datagrams, 0);
    Ok(())
}

#[test]
fn wake_ends_a_waiting_turn_without_stopping() -> Result {
    let upstream = localhost()?;
    let (mut relay, front, handle) = relay_to(&upstream)?;
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        let result = relay.turn(None, &mut ignore);
        let _ = done.send((relay, result));
    });

    thread::sleep(SETTLE);
    handle.wake();
    handle.wake();
    let (mut relay, result) = finished.recv_timeout(DEADLINE)?;
    result?;
    assert!(!relay.stopped());

    let client = localhost()?;
    client.send_to(b"still relaying", front)?;
    assert_eq!(recv_via(&mut relay, &upstream)?, b"still relaying");
    Ok(())
}

#[test]
fn handles_go_to_any_thread() {
    fn send_and_sync<T: Send + Sync>() {}
    send_and_sync::<Handle>();
}
