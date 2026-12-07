//! Work per socket per poll is bounded, and what is left unread is reported
//! again without new traffic.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use udepe_transport::{RECV_BUDGET, Reactor, RecvBatch, SocketId};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const DEADLINE: Duration = Duration::from_secs(5);

/// More single datagrams than one poll's budget takes (32 per receive call
/// on Linux), and few enough that a default receive buffer holds them all.
const FLOOD: usize = 160;

/// Sends `FLOOD` numbered datagrams to `dest`.
fn flood(dest: SocketAddr) -> Result<UdpSocket> {
    let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    for n in 0..FLOOD {
        sender.send_to(&u16::try_from(n)?.to_be_bytes(), dest)?;
    }
    Ok(sender)
}

fn bind(reactor: &mut Reactor) -> Result<(SocketId, SocketAddr)> {
    let id = reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    Ok((id, reactor.local_addr(id)?))
}

/// Reads `id` until `recv` says to stop; returns the number of successful
/// calls and of datagrams.
fn drain(reactor: &Reactor, id: SocketId, batch: &mut RecvBatch) -> Result<(usize, usize)> {
    let (mut calls, mut datagrams) = (0, 0);
    while reactor.recv(id, batch)? {
        calls += 1;
        datagrams += batch.iter().map(|r| r.datagrams().count()).sum::<usize>();
    }
    Ok((calls, datagrams))
}

#[test]
fn a_burst_larger_than_the_budget_drains_over_successive_polls() -> Result {
    let mut reactor = Reactor::new()?;
    let (id, addr) = bind(&mut reactor)?;
    let _sender = flood(addr)?;

    let start = Instant::now();
    let mut batch = RecvBatch::new();
    let (mut got, mut polls) = (0, 0);
    while got < FLOOD {
        assert!(start.elapsed() < DEADLINE, "stalled after {got}");
        // Never waits: the socket stays ready until its queue is empty.
        reactor.poll(Some(DEADLINE))?;
        polls += 1;
        while let Some(ready) = reactor.next_ready() {
            assert_eq!(ready, id);
            let (calls, datagrams) = drain(&reactor, ready, &mut batch)?;
            assert!(calls <= RECV_BUDGET, "{calls} calls in one poll");
            got += datagrams;
        }
    }
    assert_eq!(got, FLOOD);
    assert!(polls > 1, "one poll took the whole burst");
    Ok(())
}

#[test]
fn a_flooded_socket_does_not_delay_another() -> Result {
    let mut reactor = Reactor::new()?;
    let (busy, busy_addr) = bind(&mut reactor)?;
    let (quiet, quiet_addr) = bind(&mut reactor)?;
    let _sender = flood(busy_addr)?;

    let mut batch = RecvBatch::new();
    reactor.poll(Some(DEADLINE))?;
    assert_eq!(reactor.next_ready(), Some(busy));
    assert_eq!(drain(&reactor, busy, &mut batch)?.0, RECV_BUDGET);
    assert_eq!(reactor.next_ready(), None);

    UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?.send_to(b"hi", quiet_addr)?;
    reactor.poll(Some(DEADLINE))?;
    let mut ready = Vec::new();
    let mut quiet_got = 0;
    while let Some(id) = reactor.next_ready() {
        ready.push(id);
        let (_, datagrams) = drain(&reactor, id, &mut batch)?;
        if id == quiet {
            quiet_got += datagrams;
        }
    }
    assert_eq!(quiet_got, 1);
    assert!(ready.contains(&busy), "{ready:?}");
    Ok(())
}

#[test]
fn the_first_ready_socket_rotates() -> Result {
    let mut reactor = Reactor::new()?;
    let (a, a_addr) = bind(&mut reactor)?;
    let (b, b_addr) = bind(&mut reactor)?;
    let _senders = (flood(a_addr)?, flood(b_addr)?);

    let mut batch = RecvBatch::new();
    let mut firsts = Vec::new();
    for _ in 0..2 {
        reactor.poll(Some(DEADLINE))?;
        let mut ready = Vec::new();
        while let Some(id) = reactor.next_ready() {
            ready.push(id);
            drain(&reactor, id, &mut batch)?;
        }
        firsts.push(ready[0]);
        ready.sort_by_key(|&id| id != a);
        assert_eq!(ready, [a, b], "both are still readable");
    }
    assert_ne!(firsts[0], firsts[1]);
    Ok(())
}

#[test]
fn an_early_return_resumes_on_the_next_poll() -> Result {
    let mut reactor = Reactor::new()?;
    let (id, addr) = bind(&mut reactor)?;
    let _sender = flood(addr)?;

    let mut batch = RecvBatch::new();
    reactor.poll(Some(DEADLINE))?;
    assert_eq!(reactor.next_ready(), Some(id));
    assert!(reactor.recv(id, &mut batch)?);
    let mut got: usize = batch.iter().map(|r| r.datagrams().count()).sum();

    // Stop reading, as after an error, and poll again with no new traffic.
    let start = Instant::now();
    while got < FLOOD {
        assert!(start.elapsed() < DEADLINE, "stalled after {got}");
        reactor.poll(Some(DEADLINE))?;
        while let Some(ready) = reactor.next_ready() {
            got += drain(&reactor, ready, &mut batch)?.1;
        }
    }
    assert_eq!(got, FLOOD);
    assert!(start.elapsed() < DEADLINE / 2, "a poll waited");
    Ok(())
}

#[test]
fn closing_a_readable_socket_removes_it() -> Result {
    let mut reactor = Reactor::new()?;
    let (id, addr) = bind(&mut reactor)?;
    let _sender = flood(addr)?;

    let mut batch = RecvBatch::new();
    reactor.poll(Some(DEADLINE))?;
    assert_eq!(reactor.next_ready(), Some(id));
    assert!(reactor.recv(id, &mut batch)?);
    reactor.close(id);

    let wait = Duration::from_millis(50);
    let start = Instant::now();
    reactor.poll(Some(wait))?;
    assert_eq!(reactor.next_ready(), None);
    assert!(start.elapsed() >= wait / 2, "the poll did not wait");
    Ok(())
}
