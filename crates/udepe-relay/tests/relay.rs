//! The relay through its public API, over loopback.

use std::cell::RefCell;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use udepe_relay::{Buffers, Config, Error, ErrorKind, Prefix, Relay, Snapshot};
use udepe_transport::{RECV_BUDGET, Received};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const DEADLINE: Duration = Duration::from_secs(5);

/// How long one turn of a test loop waits at most.
const TICK: Duration = Duration::from_millis(10);

/// Long enough that no session expires in a test that does not wait for it.
const NEVER: Duration = Duration::from_secs(600);

fn localhost() -> io::Result<UdpSocket> {
    let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    sock.set_nonblocking(true)?;
    Ok(sock)
}

fn config(upstream: &UdpSocket, idle_timeout: Duration) -> Result<Config> {
    let mut config = Config::new(upstream.local_addr()?);
    config.limits.idle_timeout = idle_timeout;
    Ok(config)
}

fn relay_to(upstream: &UdpSocket, idle_timeout: Duration) -> Result<(Relay, SocketAddr)> {
    let config = config(upstream, idle_timeout)?;
    let relay = Relay::bind((Ipv4Addr::LOCALHOST, 0).into(), config)?;
    let front = relay.local_addr()?;
    Ok((relay, front))
}

#[expect(clippy::unnecessary_wraps, reason = "the signature of an observer")]
fn ignore(_: Received<'_>) -> io::Result<()> {
    Ok(())
}

/// Turns the relay until `sock` has a datagram, then returns it with its sender.
fn recv_via(
    relay: &mut Relay,
    sock: &UdpSocket,
    observe: &mut dyn FnMut(Received<'_>) -> io::Result<()>,
) -> Result<(Vec<u8>, SocketAddr)> {
    let start = Instant::now();
    let mut buf = [0; 2048];
    loop {
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => return Ok((buf[..n].to_vec(), from)),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(err.into()),
        }
        assert!(start.elapsed() < DEADLINE, "no datagram arrived");
        relay.turn(Some(TICK), observe)?;
    }
}

/// Turns the relay until it has no sessions left.
fn wait_for_expiry(relay: &mut Relay) -> Result {
    let start = Instant::now();
    while relay.session_count() != 0 {
        assert!(start.elapsed() < DEADLINE, "sessions never expired");
        relay.turn(Some(TICK), &mut ignore)?;
    }
    Ok(())
}

/// Reads everything queued on `sock`, with the senders.
fn drain(sock: &UdpSocket) -> io::Result<Vec<(Vec<u8>, SocketAddr)>> {
    let mut got = Vec::new();
    let mut buf = [0; 2048];
    loop {
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => got.push((buf[..n].to_vec(), from)),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(got),
            Err(err) => return Err(err),
        }
    }
}

#[test]
fn replies_reach_the_original_client() -> Result {
    let upstream = localhost()?;
    // Replies do not keep a session open: the exchanges below must fit.
    let (mut relay, front) = relay_to(&upstream, Duration::from_millis(250))?;
    let mut observed = 0;
    let mut observe = |received: Received<'_>| {
        observed += received.datagrams().count();
        Ok(())
    };

    let clients = [localhost()?, localhost()?];
    let mut sessions = Vec::new();
    for (client, data) in clients.iter().zip([b"one", b"two"]) {
        client.send_to(data, front)?;
        let (got, session) = recv_via(&mut relay, &upstream, &mut observe)?;
        assert_eq!(got, data);
        sessions.push(session);
    }
    assert_ne!(sessions[0], sessions[1], "each client gets its own socket");
    assert_eq!(relay.session_count(), 2);

    // Answer in reverse order: routing must follow the session, not arrival.
    for (client, session) in clients.iter().zip(&sessions).rev() {
        upstream.send_to(b"reply", session)?;
        let (got, from) = recv_via(&mut relay, client, &mut observe)?;
        assert_eq!(got, b"reply");
        assert_eq!(from, front);
    }
    for client in &clients {
        assert!(client.recv_from(&mut [0; 16]).is_err(), "stray reply");
    }
    assert_eq!(observed, 2);

    wait_for_expiry(&mut relay)
}

#[test]
fn expired_sessions_are_reopened_on_new_traffic() -> Result {
    let upstream = localhost()?;
    // Long enough for the reply below to arrive within it.
    let (mut relay, front) = relay_to(&upstream, Duration::from_millis(200))?;
    let client = localhost()?;

    client.send_to(b"one", front)?;
    let (_, first) = recv_via(&mut relay, &upstream, &mut ignore)?;
    wait_for_expiry(&mut relay)?;

    // A reply to the closed session must go nowhere.
    upstream.send_to(b"late", first)?;
    client.send_to(b"two", front)?;
    let (got, second) = recv_via(&mut relay, &upstream, &mut ignore)?;
    assert_eq!(got, b"two");
    assert_eq!(relay.session_count(), 1);
    upstream.send_to(b"reply", second)?;
    let (got, _) = recv_via(&mut relay, &client, &mut ignore)?;
    assert_eq!(got, b"reply");
    Ok(())
}

#[test]
fn observer_sees_client_buffers_in_order_before_they_are_forwarded() -> Result {
    let upstream = localhost()?;
    let (mut relay, front) = relay_to(&upstream, NEVER)?;
    let client = localhost()?;
    let sent: [&[u8]; 4] = [b"1", b"22", b"3", b"4444"];

    let forwarded = RefCell::new(Vec::new());
    let mut observed = Vec::new();
    let mut observe = |received: Received<'_>| {
        // Loopback delivers before a send returns, so whatever the relay has
        // forwarded so far is already queued upstream.
        forwarded.borrow_mut().extend(drain(&upstream)?);
        for datagram in received.datagrams() {
            assert!(
                !forwarded.borrow().iter().any(|(data, _)| data == datagram),
                "{datagram:?} was forwarded before it was observed"
            );
            observed.push((received.from, datagram.to_vec()));
        }
        Ok(())
    };

    for data in sent {
        client.send_to(data, front)?;
    }
    let start = Instant::now();
    while forwarded.borrow().len() < sent.len() {
        assert!(start.elapsed() < DEADLINE, "not everything was forwarded");
        relay.turn(Some(TICK), &mut observe)?;
        forwarded.borrow_mut().extend(drain(&upstream)?);
    }
    let session = forwarded.borrow()[0].1;
    let data: Vec<Vec<u8>> = forwarded
        .borrow()
        .iter()
        .map(|(data, _)| data.clone())
        .collect();
    assert_eq!(data, sent);

    // Replies go back to the client without passing the observer.
    upstream.send_to(b"reply", session)?;
    let (got, _) = recv_via(&mut relay, &client, &mut observe)?;
    assert_eq!(got, b"reply");

    let client = client.local_addr()?;
    let expected: Vec<_> = sent.iter().map(|data| (client, data.to_vec())).collect();
    assert_eq!(observed, expected);
    Ok(())
}

#[test]
fn observer_errors_end_the_turn_but_not_the_relay() -> Result {
    let upstream = localhost()?;
    let (mut relay, front) = relay_to(&upstream, NEVER)?;
    let client = localhost()?;
    let mut observe = |received: Received<'_>| {
        if received.datagrams().any(|data| data == b"bad") {
            return Err(io::Error::other("observer failed"));
        }
        Ok(())
    };

    client.send_to(b"hello", front)?;
    let (_, session) = recv_via(&mut relay, &upstream, &mut observe)?;

    // A rejected datagram and a reply become readable in the same turn, in
    // that order, so the reply is left unread when the observer fails.
    client.send_to(b"bad", front)?;
    upstream.send_to(b"reply", session)?;
    let start = Instant::now();
    let err = loop {
        assert!(start.elapsed() < DEADLINE, "the observer never failed");
        if let Err(err) = relay.turn(Some(TICK), &mut observe) {
            break err;
        }
    };
    assert!(matches!(err, Error::Observer(_)), "{err:?}");
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert_eq!(err.to_string(), "observer failed");
    // The rejected datagram counts nowhere.
    let counters = relay.snapshot();
    assert_eq!(counters.client_datagrams, 1);
    assert_eq!(counters.forwarded_datagrams, 1);

    // Whatever the failed turn left unread is still relayed, by the next
    // turn and without waiting: the reactor reports the socket again.
    let start = Instant::now();
    relay.turn(Some(DEADLINE), &mut observe)?;
    assert!(start.elapsed() < DEADLINE / 2, "the next turn waited");
    let (got, from) = recv_via(&mut relay, &client, &mut observe)?;
    assert_eq!((got.as_slice(), from), (&b"reply"[..], front));
    client.send_to(b"good", front)?;
    let (got, from) = recv_via(&mut relay, &upstream, &mut observe)?;
    assert_eq!((got.as_slice(), from), (&b"good"[..], session));
    Ok(())
}

#[test]
fn refused_upstream_does_not_end_the_loop() -> Result {
    let upstream = localhost()?;
    let upstream_addr = upstream.local_addr()?;
    let (mut relay, front) = relay_to(&upstream, NEVER)?;
    let client = localhost()?;

    client.send_to(b"one", front)?;
    let (_, session) = recv_via(&mut relay, &upstream, &mut ignore)?;

    // Nobody listens upstream: the forward draws an ICMP refusal, which
    // surfaces on the session socket and is only logged.
    drop(upstream);
    client.send_to(b"two", front)?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(200) {
        relay.turn(Some(TICK), &mut ignore)?;
    }
    assert_eq!(relay.session_count(), 1);
    assert_eq!(relay.snapshot().upstream_refusals, 1);

    let upstream = UdpSocket::bind(upstream_addr)?;
    upstream.set_nonblocking(true)?;
    client.send_to(b"three", front)?;
    let (got, from) = recv_via(&mut relay, &upstream, &mut ignore)?;
    assert_eq!((got.as_slice(), from), (&b"three"[..], session));
    upstream.send_to(b"back", session)?;
    let (got, from) = recv_via(&mut relay, &client, &mut ignore)?;
    assert_eq!((got.as_slice(), from), (&b"back"[..], front));
    Ok(())
}

#[test]
fn idle_turns_return_promptly() -> Result {
    let upstream = localhost()?;
    let (mut relay, _) = relay_to(&upstream, NEVER)?;
    for timeout in [Duration::ZERO, Duration::from_millis(20)] {
        let start = Instant::now();
        relay.turn(Some(timeout), &mut ignore)?;
        assert!(start.elapsed() < Duration::from_secs(1), "{timeout:?}");
    }
    assert_eq!(relay.session_count(), 0);
    Ok(())
}

#[test]
fn binary_payloads_arrive_intact_both_ways() -> Result {
    let upstream = localhost()?;
    let (mut relay, front) = relay_to(&upstream, NEVER)?;
    let client = localhost()?;
    let payloads = [Vec::new(), (0..=255).cycle().take(1200).collect()];
    let mut observed = Vec::new();
    let mut observe = |received: Received<'_>| {
        observed.extend(received.datagrams().map(<[u8]>::to_vec));
        Ok(())
    };

    for payload in &payloads {
        client.send_to(payload, front)?;
        let (got, session) = recv_via(&mut relay, &upstream, &mut observe)?;
        assert_eq!(&got, payload, "upstream");
        upstream.send_to(payload, session)?;
        let (got, from) = recv_via(&mut relay, &client, &mut observe)?;
        assert_eq!(&got, payload, "client");
        assert_eq!(from, front);
    }
    assert_eq!(observed, payloads);
    Ok(())
}

/// Turns the relay until `done` holds for its counters, and returns them.
fn wait_for_counters(relay: &mut Relay, done: impl Fn(&Snapshot) -> bool) -> Result<Snapshot> {
    let start = Instant::now();
    loop {
        let counters = relay.snapshot();
        if done(&counters) {
            return Ok(counters);
        }
        assert!(start.elapsed() < DEADLINE, "counters stuck at {counters:?}");
        relay.turn(Some(TICK), &mut ignore)?;
    }
}

#[test]
fn an_exchange_moves_exactly_the_expected_counters() -> Result {
    let upstream = localhost()?;
    let (mut relay, front) = relay_to(&upstream, NEVER)?;
    let client = localhost()?;
    let mut fresh = relay.snapshot();
    assert!(fresh.send_segments >= 1, "{fresh:?}");
    fresh.send_segments = 0;
    assert_eq!(fresh, Snapshot::default());

    // A burst of equal datagrams, which the kernel may coalesce into one
    // buffer: counted one by one either way.
    for _ in 0..3 {
        client.send_to(&[7; 100], front)?;
    }
    client.send_to(b"", front)?;
    let mut session = None;
    for _ in 0..4 {
        session = Some(recv_via(&mut relay, &upstream, &mut ignore)?.1);
    }
    let session = session.ok_or("no session")?;
    upstream.send_to(b"re", session)?;
    upstream.send_to(&[1; 1000], session)?;
    for _ in 0..2 {
        recv_via(&mut relay, &client, &mut ignore)?;
    }

    let got = relay.snapshot();
    assert!(got.longest_turn > Duration::ZERO, "{got:?}");
    let mut expected = Snapshot::default();
    (expected.client_datagrams, expected.client_bytes) = (4, 300);
    (expected.forwarded_datagrams, expected.forwarded_bytes) = (4, 300);
    (expected.reply_datagrams, expected.reply_bytes) = (2, 1002);
    (expected.returned_datagrams, expected.returned_bytes) = (2, 1002);
    (expected.sessions, expected.sessions_peak) = (1, 1);
    expected.sessions_opened = 1;
    expected.longest_turn = got.longest_turn;
    expected.send_segments = got.send_segments;
    assert_eq!(got, expected);

    // Only the longest turn starts afresh.
    let mut again = relay.snapshot();
    assert_eq!(again.longest_turn, Duration::ZERO);
    again.longest_turn = got.longest_turn;
    assert_eq!(again, got);
    Ok(())
}

#[test]
fn session_counters_follow_churn() -> Result {
    let upstream = localhost()?;
    let (mut relay, front) = relay_to(&upstream, Duration::from_millis(50))?;
    let clients = [localhost()?, localhost()?, localhost()?];

    for client in &clients[..2] {
        client.send_to(b"hi", front)?;
        recv_via(&mut relay, &upstream, &mut ignore)?;
    }
    let counters = relay.snapshot();
    assert_eq!((counters.sessions, counters.sessions_peak), (2, 2));
    assert_eq!(counters.sessions_opened, 2);

    wait_for_expiry(&mut relay)?;
    let counters = relay.snapshot();
    assert_eq!((counters.sessions, counters.sessions_peak), (0, 2));
    assert_eq!(counters.sessions_expired, 2);

    clients[2].send_to(b"hi", front)?;
    recv_via(&mut relay, &upstream, &mut ignore)?;
    let counters = relay.snapshot();
    assert_eq!((counters.sessions, counters.sessions_peak), (1, 2));
    assert_eq!(
        (counters.sessions_opened, counters.sessions_expired),
        (3, 2)
    );
    Ok(())
}

#[test]
fn oversized_datagrams_count_as_oversized() -> Result {
    // An IPv6 client can send more than an IPv4 datagram can hold, and an
    // IPv4 upstream can send more than IPv6 loopback carries unfragmented:
    // one failure each way.
    let Ok(client) = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)) else {
        eprintln!("skipped: no IPv6 loopback");
        return Ok(());
    };
    client.set_nonblocking(true)?;
    let upstream = localhost()?;
    let mut relay = Relay::bind((Ipv6Addr::LOCALHOST, 0).into(), config(&upstream, NEVER)?)?;
    let front = relay.local_addr()?;

    client.send_to(b"hi", front)?;
    let (_, session) = recv_via(&mut relay, &upstream, &mut ignore)?;

    client.send_to(&vec![0; 65_527], front)?;
    let counters = wait_for_counters(&mut relay, |c| c.client_datagrams == 2)?;
    assert_eq!(counters.forwarded_datagrams, 1);
    assert_eq!(counters.forward_failures.oversized, 1);

    upstream.send_to(&vec![0; 65_507], session)?;
    let counters = wait_for_counters(&mut relay, |c| c.reply_datagrams == 1)?;
    assert_eq!(
        (counters.reply_bytes, counters.returned_datagrams),
        (65_507, 0)
    );
    assert_eq!(counters.return_failures.oversized, 1);
    assert!(client.recv_from(&mut [0; 16]).is_err(), "nothing arrives");
    Ok(())
}

#[test]
fn a_full_relay_refuses_new_clients_until_sessions_expire() -> Result {
    let upstream = localhost()?;
    let mut config = config(&upstream, Duration::from_millis(200))?;
    config.limits.max_sessions = 2;
    let mut relay = Relay::bind((Ipv4Addr::LOCALHOST, 0).into(), config)?;
    let front = relay.local_addr()?;
    let clients = [localhost()?, localhost()?, localhost()?];
    let mut observed = Vec::new();
    let mut observe = |received: Received<'_>| {
        observed.push(received.from);
        Ok(())
    };

    for client in &clients[..2] {
        client.send_to(b"hi", front)?;
        let (_, session) = recv_via(&mut relay, &upstream, &mut observe)?;
        upstream.send_to(b"reply", session)?;
        let (got, _) = recv_via(&mut relay, client, &mut observe)?;
        assert_eq!(got, b"reply");
    }

    clients[2].send_to(b"third", front)?;
    let start = Instant::now();
    while relay.snapshot().sessions_refused == 0 {
        assert!(
            start.elapsed() < DEADLINE,
            "the third client was never refused"
        );
        relay.turn(Some(TICK), &mut observe)?;
    }
    assert_eq!(drain(&upstream)?, [], "a refused datagram goes nowhere");
    assert!(clients[2].recv_from(&mut [0; 16]).is_err());
    assert_eq!(relay.session_count(), 2);
    assert_eq!(observed.last(), Some(&clients[2].local_addr()?));
    let counters = relay.snapshot();
    assert_eq!(
        (counters.sessions_refused, counters.client_datagrams),
        (1, 3)
    );
    assert_eq!(counters.forwarded_datagrams, 2);

    wait_for_expiry(&mut relay)?;
    clients[2].send_to(b"again", front)?;
    let (got, _) = recv_via(&mut relay, &upstream, &mut ignore)?;
    assert_eq!(got, b"again");
    assert_eq!(relay.session_count(), 1);
    Ok(())
}

#[test]
fn unanswered_sessions_close_before_answered_ones() -> Result {
    let upstream = localhost()?;
    let mut config = config(&upstream, Duration::from_secs(5))?;
    config.limits.unanswered_timeout = Duration::from_millis(100);
    let mut relay = Relay::bind((Ipv4Addr::LOCALHOST, 0).into(), config)?;
    let front = relay.local_addr()?;
    let (answered, unanswered) = (localhost()?, localhost()?);

    answered.send_to(b"hi", front)?;
    let (_, session) = recv_via(&mut relay, &upstream, &mut ignore)?;
    upstream.send_to(b"reply", session)?;
    recv_via(&mut relay, &answered, &mut ignore)?;
    unanswered.send_to(b"hello?", front)?;
    recv_via(&mut relay, &upstream, &mut ignore)?;
    assert_eq!(relay.session_count(), 2);

    let counters = wait_for_counters(&mut relay, |c| c.sessions_expired == 1)?;
    assert_eq!(counters.sessions, 1);
    // The answered session is the one still open.
    upstream.send_to(b"still there", session)?;
    let (got, _) = recv_via(&mut relay, &answered, &mut ignore)?;
    assert_eq!(got, b"still there");
    Ok(())
}

/// Datagrams one receive call takes at most on Linux, where the transport
/// receives in batches. Elsewhere it is fewer, which only makes a burst of
/// this size span more turns.
const BATCH: usize = 32;

#[test]
fn a_flood_from_one_client_does_not_hold_up_another_clients_replies() -> Result {
    let upstream = localhost()?;
    let (mut relay, front) = relay_to(&upstream, NEVER)?;
    let (flooder, other) = (localhost()?, localhost()?);
    other.send_to(b"hi", front)?;
    let (_, session) = recv_via(&mut relay, &upstream, &mut ignore)?;

    let flooding = AtomicBool::new(true);
    thread::scope(|scope| -> Result {
        let flood = scope.spawn(|| {
            while flooding.load(Ordering::Relaxed) {
                // A full buffer only means the relay is behind.
                let _ = flooder.send_to(&[0; 8], front);
            }
        });
        let started = wait_for_counters(&mut relay, |c| c.client_datagrams > 1000);
        upstream.send_to(b"reply", session)?;
        let mut turns = 0;
        let mut buf = [0; 16];
        let got = loop {
            if let Ok((n, _)) = other.recv_from(&mut buf) {
                break buf[..n].to_vec();
            }
            if turns == 3 {
                break Vec::new();
            }
            relay.turn(Some(TICK), &mut ignore)?;
            turns += 1;
        };
        flooding.store(false, Ordering::Relaxed);
        flood.join().map_err(|_| "the flood panicked")?;
        started?;
        assert_eq!(got, b"reply", "no reply within {turns} turns of the flood");
        Ok(())
    })
}

#[test]
fn a_burst_larger_than_one_receive_budget_is_relayed_without_more_traffic() -> Result {
    let upstream = localhost()?;
    let (mut relay, front) = relay_to(&upstream, NEVER)?;
    let client = localhost()?;
    client.send_to(b"hi", front)?;
    recv_via(&mut relay, &upstream, &mut ignore)?;

    // One turn reads at most RECV_BUDGET batches from a socket; the rest
    // must be read by later turns without new traffic to wake them.
    let burst = u32::try_from(RECV_BUDGET * BATCH + BATCH)?;
    for i in 0..burst {
        client.send_to(&i.to_be_bytes(), front)?;
    }
    let start = Instant::now();
    let (mut got, mut turns) = (Vec::new(), 0);
    while got.len() < burst as usize {
        relay.turn(Some(DEADLINE), &mut ignore)?;
        turns += 1;
        got.extend(drain(&upstream)?.into_iter().map(|(data, _)| data));
        assert!(start.elapsed() < DEADLINE / 2, "stuck after {}", got.len());
    }
    let sent: Vec<_> = (0..burst).map(|i| i.to_be_bytes().to_vec()).collect();
    assert_eq!(got, sent);
    assert!(turns > 1, "the burst fit one turn's budget");
    Ok(())
}

/// Sends `payload` from `client` to each of `to` and returns each session's
/// upstream address, in the same order.
fn open_sessions(
    relay: &mut Relay,
    upstream: &UdpSocket,
    client: &UdpSocket,
    to: &[SocketAddr],
) -> Result<Vec<SocketAddr>> {
    let mut sessions = Vec::new();
    for dest in to {
        client.send_to(dest.to_string().as_bytes(), dest)?;
        let (got, session) = recv_via(relay, upstream, &mut ignore)?;
        assert_eq!(got, dest.to_string().as_bytes());
        sessions.push(session);
    }
    Ok(sessions)
}

/// Answers each session in reverse order and checks that each reply reaches
/// `client` from the address it contacted, with the payload meant for it.
fn answer_in_reverse(
    relay: &mut Relay,
    upstream: &UdpSocket,
    client: &UdpSocket,
    to: &[SocketAddr],
    sessions: &[SocketAddr],
) -> Result {
    for (dest, session) in to.iter().zip(sessions).rev() {
        upstream.send_to(format!("re {dest}").as_bytes(), session)?;
        let (got, from) = recv_via(relay, client, &mut ignore)?;
        assert_eq!(got, format!("re {dest}").as_bytes());
        assert_eq!(from, *dest, "the reply comes from the address contacted");
    }
    Ok(())
}

#[test]
fn replies_come_from_the_address_each_client_contacted() -> Result {
    let upstream = localhost()?;
    let relay_config = config(&upstream, NEVER)?;
    let mut relay = Relay::bind((Ipv4Addr::UNSPECIFIED, 0).into(), relay_config)?;
    let port = relay.local_addr()?.port();
    let client = localhost()?;
    // Every address in 127.0.0.0/8 is local.
    let to: Vec<SocketAddr> = [Ipv4Addr::LOCALHOST, Ipv4Addr::new(127, 0, 0, 2)]
        .into_iter()
        .map(|ip| (ip, port).into())
        .collect();

    let sessions = open_sessions(&mut relay, &upstream, &client, &to)?;
    assert_ne!(
        sessions[0], sessions[1],
        "one session per address contacted"
    );
    assert_eq!(relay.session_count(), 2);
    answer_in_reverse(&mut relay, &upstream, &client, &to, &sessions)
}

#[test]
fn a_dual_stack_relay_replies_from_the_address_contacted() -> Result {
    let upstream = localhost()?;
    let relay_config = config(&upstream, NEVER)?;
    let Ok(mut relay) = Relay::bind((Ipv6Addr::UNSPECIFIED, 0).into(), relay_config) else {
        eprintln!("skipped: no IPv6");
        return Ok(());
    };
    let port = relay.local_addr()?.port();

    let v4 = localhost()?;
    let to: Vec<SocketAddr> = [Ipv4Addr::LOCALHOST, Ipv4Addr::new(127, 0, 0, 2)]
        .into_iter()
        .map(|ip| (ip, port).into())
        .collect();
    let sessions = open_sessions(&mut relay, &upstream, &v4, &to)?;
    answer_in_reverse(&mut relay, &upstream, &v4, &to, &sessions)?;

    let Ok(v6) = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)) else {
        eprintln!("skipped the IPv6 client: no IPv6 loopback");
        return Ok(());
    };
    v6.set_nonblocking(true)?;
    let to = [SocketAddr::from((Ipv6Addr::LOCALHOST, port))];
    let sessions = open_sessions(&mut relay, &upstream, &v6, &to)?;
    answer_in_reverse(&mut relay, &upstream, &v6, &to, &sessions)?;
    assert_eq!(relay.session_count(), 3);
    Ok(())
}

#[test]
fn a_relay_bound_to_one_address_replies_from_it() -> Result {
    let upstream = localhost()?;
    let relay_config = config(&upstream, NEVER)?;
    let mut relay = Relay::bind((Ipv4Addr::new(127, 0, 0, 2), 0).into(), relay_config)?;
    let to = [relay.local_addr()?];
    let client = localhost()?;
    let sessions = open_sessions(&mut relay, &upstream, &client, &to)?;
    answer_in_reverse(&mut relay, &upstream, &client, &to, &sessions)
}

#[test]
fn granted_buffer_sizes_are_reported() -> Result {
    let upstream = localhost()?;
    let (relay, _) = relay_to(&upstream, NEVER)?;
    assert_eq!(relay.buffers(), Buffers::default(), "nothing asked");

    let mut asked = config(&upstream, NEVER)?;
    (asked.recv_buffer, asked.send_buffer) = (Some(4096), Some(8192));
    let relay = Relay::bind((Ipv4Addr::LOCALHOST, 0).into(), asked)?;
    let buffers = relay.buffers();
    assert!(
        buffers.recv.is_some_and(|bytes| bytes >= 4096),
        "{buffers:?}"
    );
    assert!(
        buffers.send.is_some_and(|bytes| bytes >= 8192),
        "{buffers:?}"
    );

    let mut only_recv = config(&upstream, NEVER)?;
    only_recv.recv_buffer = Some(4096);
    let relay = Relay::bind((Ipv4Addr::LOCALHOST, 0).into(), only_recv)?;
    assert!(relay.buffers().recv.is_some());
    assert_eq!(relay.buffers().send, None);
    Ok(())
}

#[test]
fn a_relay_without_offload_sends_one_datagram_per_call() -> Result {
    let upstream = localhost()?;
    let mut plain = config(&upstream, NEVER)?;
    plain.offload = false;
    let mut relay = Relay::bind((Ipv4Addr::LOCALHOST, 0).into(), plain)?;
    let front = relay.local_addr()?;
    assert_eq!(relay.snapshot().send_segments, 1);

    // Bursts of equal datagrams both ways, which the kernel may coalesce on
    // receipt: the relay still sends them one by one.
    let client = localhost()?;
    let burst: Vec<[u8; 100]> = (0..20).map(|i| [i; 100]).collect();
    for data in &burst {
        client.send_to(data, front)?;
    }
    let mut session = None;
    for data in &burst {
        let (got, from) = recv_via(&mut relay, &upstream, &mut ignore)?;
        assert_eq!(got, data);
        session = Some(from);
    }
    let session = session.ok_or("no session")?;
    for data in &burst {
        upstream.send_to(data, session)?;
    }
    for data in &burst {
        let (got, from) = recv_via(&mut relay, &client, &mut ignore)?;
        assert_eq!((got.as_slice(), from), (&data[..], front));
    }
    assert_eq!(relay.snapshot().send_segments, 1);
    Ok(())
}

#[test]
fn sources_outside_the_allow_list_are_dropped_unseen() -> Result {
    let upstream = localhost()?;
    let mut allowing = config(&upstream, NEVER)?;
    allowing.allow = vec![Prefix::new(Ipv4Addr::new(127, 0, 0, 2).into(), 32)?];
    let mut relay = Relay::bind((Ipv4Addr::LOCALHOST, 0).into(), allowing)?;
    let front = relay.local_addr()?;
    let mut observed = Vec::new();
    let mut observe = |received: Received<'_>| {
        observed.push(received.from);
        Ok(())
    };

    let denied = localhost()?;
    let served = UdpSocket::bind((Ipv4Addr::new(127, 0, 0, 2), 0))?;
    served.set_nonblocking(true)?;

    for _ in 0..3 {
        denied.send_to(b"let me in", front)?;
    }
    served.send_to(b"hello", front)?;
    let (got, session) = recv_via(&mut relay, &upstream, &mut observe)?;
    assert_eq!(got, b"hello");
    let counters = wait_for_counters(&mut relay, |c| c.denied_datagrams == 3)?;
    upstream.send_to(b"reply", session)?;
    let (got, from) = recv_via(&mut relay, &served, &mut observe)?;
    assert_eq!((got.as_slice(), from), (&b"reply"[..], front));

    assert_eq!(drain(&upstream)?, [], "a denied datagram goes nowhere");
    assert!(denied.recv_from(&mut [0; 16]).is_err());
    assert_eq!(observed, [served.local_addr()?]);
    assert_eq!(relay.session_count(), 1);
    assert_eq!(
        (counters.client_datagrams, counters.forwarded_datagrams),
        (1, 1)
    );
    assert_eq!(counters.sessions_opened, 1);
    Ok(())
}

#[test]
fn a_source_at_its_cap_is_refused_while_others_are_served() -> Result {
    let upstream = localhost()?;
    let mut limited = config(&upstream, NEVER)?;
    limited.limits.source_sessions = Some(1);
    let mut relay = Relay::bind((Ipv4Addr::LOCALHOST, 0).into(), limited)?;
    let front = relay.local_addr()?;
    let mut observed = Vec::new();
    let mut observe = |received: Received<'_>| {
        observed.push(received.from);
        Ok(())
    };
    let (first, second) = (localhost()?, localhost()?);
    let elsewhere = UdpSocket::bind((Ipv4Addr::new(127, 0, 0, 2), 0))?;
    elsewhere.set_nonblocking(true)?;

    first.send_to(b"one", front)?;
    let (_, session) = recv_via(&mut relay, &upstream, &mut observe)?;
    second.send_to(b"over", front)?;
    let start = Instant::now();
    while relay.snapshot().sessions_limited == 0 {
        assert!(
            start.elapsed() < DEADLINE,
            "the second port was never refused"
        );
        relay.turn(Some(TICK), &mut observe)?;
    }
    let counters = relay.snapshot();
    assert_eq!(counters.sessions_limited, 1);
    assert_eq!(counters.client_datagrams, 2);
    assert_eq!(counters.forwarded_datagrams, 1);
    assert_eq!(drain(&upstream)?, [], "a refused datagram goes nowhere");

    // The first client keeps being served, both ways.
    first.send_to(b"two", front)?;
    let (got, from) = recv_via(&mut relay, &upstream, &mut observe)?;
    assert_eq!((got.as_slice(), from), (&b"two"[..], session));
    upstream.send_to(b"reply", session)?;
    let (got, _) = recv_via(&mut relay, &first, &mut observe)?;
    assert_eq!(got, b"reply");

    // Another source is admitted.
    elsewhere.send_to(b"three", front)?;
    let (got, _) = recv_via(&mut relay, &upstream, &mut observe)?;
    assert_eq!(got, b"three");

    assert!(second.recv_from(&mut [0; 16]).is_err());
    let second = second.local_addr()?;
    assert!(
        observed.contains(&second),
        "the observer sees a refused datagram"
    );
    assert_eq!(relay.session_count(), 2);
    let counters = relay.snapshot();
    assert_eq!(
        (counters.sessions_limited, counters.sessions_refused),
        (1, 0)
    );
    assert_eq!(counters.sessions_opened, 2);
    Ok(())
}
