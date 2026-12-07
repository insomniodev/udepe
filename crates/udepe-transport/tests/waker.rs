//! Waking a reactor's poll from another thread.

use std::net::{Ipv4Addr, UdpSocket};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use udepe_transport::{Reactor, Waker};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const DEADLINE: Duration = Duration::from_secs(5);

#[test]
fn a_waker_can_be_sent_and_shared() {
    fn send_and_sync<T: Send + Sync>() {}
    send_and_sync::<Waker>();
}

#[test]
fn another_thread_wakes_a_poll_without_timeout() -> Result {
    let mut reactor = Reactor::new()?;
    reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    let waker = reactor.waker();

    // Poll on a thread of its own, so a missing wake fails the test instead
    // of hanging it.
    let (done, woken) = mpsc::channel();
    thread::spawn(move || {
        let polled = reactor.poll(None).map(|()| reactor.next_ready());
        let _ = done.send(polled.map_err(|err| err.to_string()));
    });
    thread::sleep(Duration::from_millis(50));
    waker.wake();
    let ready = woken
        .recv_timeout(DEADLINE)
        .expect("the poll was not woken")?;
    assert_eq!(ready, None, "a wake makes no socket ready");
    Ok(())
}

#[test]
fn a_wake_before_the_poll_makes_it_return() -> Result {
    let mut reactor = Reactor::new()?;
    reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    reactor.waker().wake();

    let start = Instant::now();
    reactor.poll(Some(DEADLINE))?;
    assert!(start.elapsed() < DEADLINE / 2, "the poll waited");
    assert_eq!(reactor.next_ready(), None);

    // The wake is used up: the next poll waits again.
    let wait = Duration::from_millis(50);
    let start = Instant::now();
    reactor.poll(Some(wait))?;
    assert!(start.elapsed() >= wait / 2, "the wake was reported twice");
    Ok(())
}

#[test]
fn readable_sockets_are_reported_alongside_a_wake() -> Result {
    let mut reactor = Reactor::new()?;
    let id = reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?.send_to(b"hi", reactor.local_addr(id)?)?;
    reactor.waker().wake();

    reactor.poll(Some(DEADLINE))?;
    assert_eq!(reactor.next_ready(), Some(id));
    assert_eq!(reactor.next_ready(), None);
    Ok(())
}
