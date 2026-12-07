//! The relay's log lines, captured through the `log` facade. A test binary of
//! its own, because the logger is process-wide; tests that run side by side
//! tell their lines apart by client address.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use log::{Level, LevelFilter, Log, Metadata, Record};
use udepe_relay::{Config, Prefix, Relay, Snapshot};
use udepe_transport::Received;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const DEADLINE: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(10);

struct Capture(Mutex<Vec<(Level, String)>>);

impl Log for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        if record.target().starts_with("udepe_relay")
            && let Ok(mut lines) = self.0.lock()
        {
            lines.push((record.level(), record.args().to_string()));
        }
    }

    fn flush(&self) {}
}

static CAPTURE: Capture = Capture(Mutex::new(Vec::new()));

#[expect(clippy::unnecessary_wraps, reason = "the signature of an observer")]
fn ignore(_: Received<'_>) -> io::Result<()> {
    Ok(())
}

fn localhost() -> io::Result<UdpSocket> {
    let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    sock.set_nonblocking(true)?;
    Ok(sock)
}

/// Installs the capturing logger, once per process.
fn capture() {
    let _ = log::set_logger(&CAPTURE);
    log::set_max_level(LevelFilter::Trace);
}

/// The captured lines about `client`.
fn lines_about(client: SocketAddr) -> Result<Vec<(Level, String)>> {
    let (spaced, colon) = (format!(" {client} "), format!(" {client}:"));
    let lines = CAPTURE.0.lock().map_err(|_| "poisoned")?;
    Ok(lines
        .iter()
        .filter(|(_, line)| line.contains(&spaced) || line.contains(&colon))
        .cloned()
        .collect())
}

fn relay_to(upstream: &UdpSocket, idle_timeout: Duration) -> Result<Relay> {
    let mut config = Config::new(upstream.local_addr()?);
    config.limits.idle_timeout = idle_timeout;
    Ok(Relay::bind((Ipv4Addr::LOCALHOST, 0).into(), config)?)
}

/// Turns the relay until `done` holds for its counters.
fn wait_for(relay: &mut Relay, done: impl Fn(&Snapshot) -> bool) -> Result {
    let start = Instant::now();
    while !done(&relay.snapshot()) {
        assert!(start.elapsed() < DEADLINE, "the relay never got there");
        relay.turn(Some(TICK), &mut ignore)?;
    }
    Ok(())
}

/// Turns the relay until `sock` has a datagram, then returns its sender.
fn sender_via(relay: &mut Relay, sock: &UdpSocket) -> Result<SocketAddr> {
    let start = Instant::now();
    loop {
        match sock.recv_from(&mut [0; 16]) {
            Ok((_, from)) => return Ok(from),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(err.into()),
        }
        assert!(start.elapsed() < DEADLINE, "no datagram arrived");
        relay.turn(Some(TICK), &mut ignore)?;
    }
}

#[test]
fn session_events_are_logged() -> Result {
    capture();
    let upstream = localhost()?;
    let mut relay = relay_to(&upstream, Duration::from_millis(50))?;
    let front = relay.local_addr()?;
    let client = localhost()?;

    client.send_to(b"one", front)?;
    let session = sender_via(&mut relay, &upstream)?;
    // The next forward draws an ICMP refusal; then the session idles out.
    drop(upstream);
    client.send_to(b"two", front)?;
    wait_for(&mut relay, |counters| counters.sessions_expired == 1)?;

    let client = client.local_addr()?;
    assert_eq!(
        lines_about(client)?,
        [
            (
                Level::Debug,
                format!("session {client} opened via {session}")
            ),
            (
                Level::Warn,
                format!("session {client}: upstream unreachable")
            ),
            (Level::Debug, format!("session {client} closed")),
        ]
    );
    Ok(())
}

#[test]
fn repeated_warnings_are_logged_once_per_second() -> Result {
    capture();
    let upstream = localhost()?;
    let mut relay = relay_to(&upstream, Duration::from_secs(5))?;
    let front = relay.local_addr()?;
    let client = localhost()?;

    client.send_to(b"one", front)?;
    sender_via(&mut relay, &upstream)?;
    drop(upstream);

    // Three refusals in quick succession: the first is logged, the others
    // only counted.
    let start = Instant::now();
    for refusals in 1..=3 {
        client.send_to(b"again", front)?;
        wait_for(&mut relay, |counters| {
            counters.upstream_refusals == refusals
        })?;
    }
    let warnings = |client| -> Result<Vec<String>> {
        let lines = lines_about(client)?.into_iter();
        Ok(lines
            .filter(|(level, _)| *level == Level::Warn)
            .map(|(_, line)| line)
            .collect())
    };
    let unreachable = format!("session {}: upstream unreachable", client.local_addr()?);
    assert_eq!(
        warnings(client.local_addr()?)?,
        std::slice::from_ref(&unreachable)
    );

    // The next one, a second later, says how many were held back.
    while start.elapsed() < Duration::from_millis(1100) {
        relay.turn(Some(TICK), &mut ignore)?;
    }
    client.send_to(b"later", front)?;
    wait_for(&mut relay, |counters| counters.upstream_refusals == 4)?;
    assert_eq!(
        warnings(client.local_addr()?)?,
        [
            unreachable.clone(),
            format!("{unreachable} (2 more suppressed)")
        ]
    );
    Ok(())
}

#[test]
fn denied_sources_are_not_logged() -> Result {
    capture();
    let upstream = localhost()?;
    let mut config = Config::new(upstream.local_addr()?);
    config.allow = vec!["127.0.0.2".parse::<Prefix>()?];
    let mut relay = Relay::bind((Ipv4Addr::LOCALHOST, 0).into(), config)?;
    let front = relay.local_addr()?;
    let client = localhost()?;

    for _ in 0..3 {
        client.send_to(b"let me in", front)?;
    }
    wait_for(&mut relay, |counters| counters.denied_datagrams == 3)?;
    assert_eq!(lines_about(client.local_addr()?)?, []);
    Ok(())
}

#[test]
fn source_limits_are_logged_naming_the_client_and_the_limit() -> Result {
    capture();
    let upstream = localhost()?;
    let mut config = Config::new(upstream.local_addr()?);
    config.limits.source_sessions = Some(2);
    config.limits.source_open_rate = Some(1);
    let mut relay = Relay::bind((Ipv4Addr::LOCALHOST, 0).into(), config)?;
    let front = relay.local_addr()?;
    let clients = [localhost()?, localhost()?, localhost()?];

    clients[0].send_to(b"one", front)?;
    sender_via(&mut relay, &upstream)?;
    clients[1].send_to(b"too fast", front)?;
    wait_for(&mut relay, |counters| counters.sessions_limited == 1)?;
    let client = clients[1].local_addr()?;
    assert_eq!(
        lines_about(client)?,
        [(
            Level::Warn,
            format!("session for {client} refused: its source opens sessions too fast")
        )]
    );

    // A second later the bucket has a token again; the third client then
    // meets the cap, inside the same second as the refusal above or not.
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(1100) {
        relay.turn(Some(TICK), &mut ignore)?;
    }
    clients[1].send_to(b"two", front)?;
    sender_via(&mut relay, &upstream)?;
    clients[2].send_to(b"over", front)?;
    wait_for(&mut relay, |counters| counters.sessions_limited == 2)?;
    let client = clients[2].local_addr()?;
    assert_eq!(
        lines_about(client)?,
        [(
            Level::Warn,
            format!("session for {client} refused: its source holds as many sessions as it may")
        )]
    );
    Ok(())
}
