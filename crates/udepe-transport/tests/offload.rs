//! Segmentation offload, receive coalescing and socket buffer sizes.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use udepe_transport::{Reactor, RecvBatch};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const DEADLINE: Duration = Duration::from_secs(5);

/// Sends a burst between two sockets of `reactor` and returns the received
/// buffers as (datagrams in the buffer, datagrams).
fn round_trip(reactor: &mut Reactor) -> Result<Vec<(usize, Vec<Vec<u8>>)>> {
    let sender = reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    let receiver = reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    let dest = reactor.local_addr(receiver)?;
    let from: SocketAddr = reactor.local_addr(sender)?;

    // Four datagrams in one call: three full segments and a short one.
    reactor.send(sender, dest, b"aaabbbcccd", 3)?;
    reactor.send(sender, dest, b"", 0)?;

    let start = Instant::now();
    let mut batch = RecvBatch::new();
    let mut buffers = Vec::new();
    while buffers.iter().map(|(n, _)| n).sum::<usize>() < 5 {
        assert!(start.elapsed() < DEADLINE, "timed out with {buffers:?}");
        reactor.poll(Some(Duration::from_millis(100)))?;
        while let Some(ready) = reactor.next_ready() {
            assert_eq!(ready, receiver);
            while reactor.recv(ready, &mut batch)? {
                for received in batch.iter() {
                    assert_eq!(received.from, from);
                    let datagrams: Vec<_> = received.datagrams().map(<[u8]>::to_vec).collect();
                    buffers.push((datagrams.len(), datagrams));
                }
            }
        }
    }
    let all: Vec<_> = buffers.iter().flat_map(|(_, d)| d.clone()).collect();
    assert_eq!(all, [&b"aaa"[..], b"bbb", b"ccc", b"d", b""]);
    Ok(buffers)
}

#[test]
fn a_burst_round_trips_with_offload() -> Result {
    let mut reactor = Reactor::new()?;
    round_trip(&mut reactor)?;
    Ok(())
}

#[test]
fn a_burst_round_trips_without_offload() -> Result {
    let mut reactor = Reactor::without_offload()?;
    let buffers = round_trip(&mut reactor)?;
    // Loopback hands sent datagrams over as they are, so one datagram per
    // send call arrives as one datagram per buffer.
    if cfg!(target_os = "linux") {
        assert!(buffers.iter().all(|&(n, _)| n == 1), "{buffers:?}");
    }
    Ok(())
}

#[test]
fn offload_reports_one_datagram_per_send_without_offload() -> Result {
    let mut plain = Reactor::without_offload()?;
    let id = plain.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    let without = plain.offload(id)?;
    assert_eq!(without.send_segments, 1);

    let mut reactor = Reactor::new()?;
    let id = reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    let with = reactor.offload(id)?;
    assert!(with.send_segments >= 1);
    // Receive coalescing cannot be switched off.
    assert!(with.recv_segments >= 1);
    assert_eq!(without.recv_segments, with.recv_segments);

    reactor.close(id);
    assert!(reactor.offload(id).is_err());
    Ok(())
}

#[test]
fn buffer_sizes_report_what_the_kernel_granted() -> Result {
    let mut reactor = Reactor::new()?;
    let id = reactor.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    let request = 64 * 1024;
    for granted in [
        reactor.set_recv_buffer(id, request)?,
        reactor.set_send_buffer(id, request)?,
    ] {
        // Linux doubles the request and may cap it; others grant it as is.
        assert!((4096..=2 * request).contains(&granted), "{granted}");
    }
    // A smaller request grants a smaller buffer.
    let small = reactor.set_recv_buffer(id, request / 4)?;
    assert!(small < reactor.set_recv_buffer(id, request)?);
    Ok(())
}
