//! The open-loop load generator. The calling thread sends on a fixed
//! schedule and never waits for replies; one receiver thread reads replies
//! from every client socket and classifies them. Nothing else runs, so the
//! generator uses at most two threads.
//!
//! Datagram `i` of the run is due `i / rate` seconds after the start and goes
//! to client `i % clients` as that client's sequence `i / clients`. A sender
//! that falls behind sends everything overdue at once and records how late
//! it was. Between sends it sleeps, so a low rate costs little CPU.
//!
//! Send and receive timestamps come from one [`Instant`] taken at the start,
//! so the latency of a reply is its receive time minus the send time in its
//! payload.

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use mio::{Events, Interest, Poll, Token, Waker};

use crate::args::Config;
use crate::histogram::Histogram;
use crate::window::{Arrival, Window};
use crate::{HEADER_LEN, Header};

/// How long replies are still awaited after the last send is due.
pub const GRACE: Duration = Duration::from_millis(500);

/// Token of the waker; client sockets use their index.
const WAKE: Token = Token(usize::MAX);

/// Readiness events handled per turn of the receiver.
const EVENT_CAPACITY: usize = 1024;

/// Large enough for any UDP payload, so a reply longer than what was sent
/// is seen at its real length rather than truncated to the expected one.
const RECV_BUF: usize = 1 << 16;

/// What one run measured. Its [`Display`](fmt::Display) form is the report
/// line other tools parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Requested datagrams per second.
    pub offered_pps: u64,
    /// Successful sends per second of measured duration, rounded.
    pub achieved_pps: u64,
    /// Time from the first scheduled send until sending ended, at least the
    /// requested duration.
    pub duration: Duration,
    /// Number of clients.
    pub clients: u32,
    /// Payload length.
    pub size: usize,
    /// Successful sends.
    pub sent: u64,
    /// Failed sends, for any reason.
    pub send_errors: u64,
    /// Valid replies, duplicates included.
    pub received: u64,
    /// Successful sends without a valid reply.
    pub lost: u64,
    /// Replies whose client and sequence had already been seen.
    pub duplicated: u64,
    /// Replies below the highest sequence seen on their client, not
    /// duplicates.
    pub reordered: u64,
    /// Well-formed replies that arrived on another client's socket.
    pub misrouted: u64,
    /// Replies that do not decode, have the wrong length or a send time in
    /// the future.
    pub corrupt: u64,
    /// Median latency in microseconds.
    pub p50_us: u64,
    /// 90th percentile latency in microseconds.
    pub p90_us: u64,
    /// 99th percentile latency in microseconds.
    pub p99_us: u64,
    /// Highest latency in microseconds.
    pub max_us: u64,
    /// Furthest any send fell behind its schedule, in microseconds.
    pub max_lag_us: u64,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "offered_pps={} achieved_pps={} duration_s={:.3} clients={} size={} sent={} \
             send_errors={} received={} lost={} duplicated={} reordered={} misrouted={} \
             corrupt={} p50_us={} p90_us={} p99_us={} max_us={} max_lag_us={}",
            self.offered_pps,
            self.achieved_pps,
            self.duration.as_secs_f64(),
            self.clients,
            self.size,
            self.sent,
            self.send_errors,
            self.received,
            self.lost,
            self.duplicated,
            self.reordered,
            self.misrouted,
            self.corrupt,
            self.p50_us,
            self.p90_us,
            self.p99_us,
            self.max_us,
            self.max_lag_us,
        )
    }
}

/// Classification of the replies seen so far, in memory bounded by the
/// number of clients.
#[derive(Debug, Clone)]
pub struct Tally {
    size: usize,
    windows: Vec<Window>,
    received: u64,
    distinct: u64,
    duplicated: u64,
    reordered: u64,
    misrouted: u64,
    corrupt: u64,
    /// Nanoseconds, over valid replies that are not duplicates.
    latency: Histogram,
}

impl Tally {
    /// Creates a tally for `clients` clients sending payloads of `size`
    /// bytes.
    #[must_use]
    pub fn new(clients: usize, size: usize) -> Self {
        Self {
            size,
            windows: (0..clients).map(|_| Window::new()).collect(),
            received: 0,
            distinct: 0,
            duplicated: 0,
            reordered: 0,
            misrouted: 0,
            corrupt: 0,
            latency: Histogram::new(),
        }
    }

    /// Classifies `payload`, which arrived on the socket of `client`
    /// `now_ns` nanoseconds after the generator started.
    pub fn reply(&mut self, client: usize, payload: &[u8], now_ns: u64) {
        let header = Header::decode(payload).filter(|h| h.sent_ns <= now_ns);
        let Some(header) = header.filter(|_| payload.len() == self.size) else {
            self.corrupt += 1;
            return;
        };
        if usize::try_from(header.client).ok() != Some(client) {
            self.misrouted += 1;
            return;
        }
        let Some(window) = self.windows.get_mut(client) else {
            self.misrouted += 1;
            return;
        };
        self.received += 1;
        match window.record(header.seq) {
            Arrival::Duplicate => {
                self.duplicated += 1;
                return;
            }
            Arrival::Reordered => self.reordered += 1,
            Arrival::InOrder => {}
        }
        self.distinct += 1;
        self.latency.record(now_ns - header.sent_ns);
    }
}

/// Counters kept by the sending side.
#[derive(Debug, Default, Clone, Copy)]
struct Sent {
    ok: u64,
    errors: u64,
    max_lag: Duration,
}

/// Sends to `target` as configured and returns what was measured. Returns
/// once the duration and, when replies are expected, the grace period are
/// over.
///
/// # Errors
///
/// Fails if the client sockets or the receiver cannot be set up, or the
/// receiver fails while running.
pub fn run(config: &Config, target: SocketAddr) -> io::Result<Report> {
    let clients = usize::try_from(config.clients).map_err(io::Error::other)?;
    let mut sockets = (0..clients)
        .map(|_| connect(target))
        .collect::<io::Result<Vec<_>>>()?;
    let clock = Instant::now();
    let mut receiver = if config.replies {
        Some(Receiver::spawn(&sockets, config.size, clock)?)
    } else {
        None
    };

    // The schedule starts once setup is done, so setup is not counted as lag.
    let start = Instant::now();
    let sent = send(
        config,
        target,
        &mut sockets,
        receiver.as_mut(),
        clock,
        start,
    );
    // The last send is due one interval before the end; it may be late.
    sleep_until(start + config.duration);
    let duration = start.elapsed();

    let tally = match receiver {
        Some(receiver) => {
            sleep_until(Instant::now() + GRACE);
            Some(receiver.finish()?)
        }
        None => None,
    };
    Ok(report(config, sent, duration, tally.as_ref()))
}

/// Runs the send schedule from `start`, replacing client sockets when
/// churning. Payload send times are taken from `clock`.
fn send(
    config: &Config,
    target: SocketAddr,
    sockets: &mut [UdpSocket],
    mut receiver: Option<&mut Receiver>,
    clock: Instant,
    start: Instant,
) -> Sent {
    let clients = u128::from(config.clients);
    let rate = u128::from(config.rate);
    let end = config.duration.as_nanos();
    // Rounded, so the schedule ends as close to the duration as it can.
    let total = (end * rate + 500_000_000) / 1_000_000_000;
    let due = |i: u128| Duration::from_nanos(nanos(i * 1_000_000_000 / rate));
    // Replacement `j` is of client `j % clients`, spread evenly so that each
    // client is replaced once per churn interval.
    let churn = config.churn.map(|every| every.as_nanos());
    let replace_due = |j: u128| churn.map(|every| (j + 1) * every / clients);

    let mut payload = vec![0; config.size];
    let mut out = Sent::default();
    let (mut next, mut next_replace) = (0u128, 0u128);
    loop {
        while let Some(at) = replace_due(next_replace)
            && at < end
            && Duration::from_nanos(nanos(at)) <= start.elapsed()
        {
            let client = usize::try_from(next_replace % clients).unwrap_or(0);
            match connect(target) {
                Ok(sock) => {
                    if let Some(receiver) = receiver.as_deref_mut() {
                        receiver.replace(client, &sock);
                    }
                    sockets[client] = sock;
                }
                Err(err) => eprintln!("client {client}: replacing socket failed: {err}"),
            }
            next_replace += 1;
        }

        while next < total {
            let instant = Instant::now();
            let now = instant.duration_since(start);
            let scheduled = due(next);
            if scheduled > now {
                break;
            }
            let client = next % clients;
            let header = Header {
                // Lossless: below `clients`, which is a u32.
                client: u32::try_from(client).unwrap_or(u32::MAX),
                seq: u64::try_from(next / clients).unwrap_or(u64::MAX),
                sent_ns: nanos(instant.duration_since(clock).as_nanos()),
            };
            payload[..HEADER_LEN].copy_from_slice(&header.encode());
            let sock = &sockets[usize::try_from(client).unwrap_or(0)];
            match sock.send(&payload) {
                Ok(_) => out.ok += 1,
                Err(_) => out.errors += 1,
            }
            out.max_lag = out.max_lag.max(now.saturating_sub(scheduled));
            next += 1;
        }
        if next == total {
            return out;
        }

        let mut wake = due(next);
        if let Some(at) = replace_due(next_replace).filter(|&at| at < end) {
            wake = wake.min(Duration::from_nanos(nanos(at)));
        }
        sleep_until(start + wake);
    }
}

/// Builds the report line's figures from what each side counted.
fn report(config: &Config, sent: Sent, duration: Duration, tally: Option<&Tally>) -> Report {
    let nanos_run = duration.as_nanos().max(1);
    let achieved = (u128::from(sent.ok) * 1_000_000_000 + nanos_run / 2) / nanos_run;
    let us = |ns: u64| ns.saturating_add(500) / 1000;
    let empty = Tally::new(0, 0);
    let tally = tally.unwrap_or(&empty);
    let lost = if config.replies {
        sent.ok.saturating_sub(tally.distinct)
    } else {
        0
    };
    Report {
        offered_pps: config.rate,
        achieved_pps: nanos(achieved),
        duration,
        clients: config.clients,
        size: config.size,
        sent: sent.ok,
        send_errors: sent.errors,
        received: tally.received,
        lost,
        duplicated: tally.duplicated,
        reordered: tally.reordered,
        misrouted: tally.misrouted,
        corrupt: tally.corrupt,
        p50_us: us(tally.latency.quantile(500)),
        p90_us: us(tally.latency.quantile(900)),
        p99_us: us(tally.latency.quantile(990)),
        max_us: us(tally.latency.max()),
        max_lag_us: nanos(sent.max_lag.as_nanos() / 1000),
    }
}

/// Messages from the sender to the receiver thread.
enum Message {
    /// The client's socket was replaced by this one.
    Replace(usize, UdpSocket),
    /// Sending and the grace period are over.
    Stop,
}

/// Handle on the receiver thread.
struct Receiver {
    messages: mpsc::Sender<Message>,
    waker: Waker,
    thread: thread::JoinHandle<io::Result<Tally>>,
}

impl Receiver {
    /// Starts receiving on clones of `sockets`.
    fn spawn(sockets: &[UdpSocket], size: usize, clock: Instant) -> io::Result<Self> {
        let poll = Poll::new()?;
        let waker = Waker::new(poll.registry(), WAKE)?;
        let mut clones = Vec::with_capacity(sockets.len());
        for (client, sock) in sockets.iter().enumerate() {
            let mut clone = mio::net::UdpSocket::from_std(sock.try_clone()?);
            poll.registry()
                .register(&mut clone, Token(client), Interest::READABLE)?;
            clones.push(clone);
        }
        let (messages, inbox) = mpsc::channel();
        let tally = Tally::new(sockets.len(), size);
        let thread = thread::Builder::new()
            .name("receiver".into())
            .spawn(move || receive(poll, &inbox, clones, tally, clock))?;
        Ok(Self {
            messages,
            waker,
            thread,
        })
    }

    /// Hands the receiver a new socket for `client`. If the receiver has
    /// failed, its error is reported by [`Receiver::finish`].
    fn replace(&mut self, client: usize, sock: &UdpSocket) {
        if let Ok(clone) = sock.try_clone() {
            let _ = self.messages.send(Message::Replace(client, clone));
            let _ = self.waker.wake();
        }
    }

    /// Stops the receiver and returns its tally.
    fn finish(self) -> io::Result<Tally> {
        let _ = self.messages.send(Message::Stop);
        let _ = self.waker.wake();
        self.thread
            .join()
            .map_err(|_| io::Error::other("receiver thread panicked"))?
    }
}

/// The receiver thread: reads every socket until told to stop.
fn receive(
    mut poll: Poll,
    inbox: &mpsc::Receiver<Message>,
    mut sockets: Vec<mio::net::UdpSocket>,
    mut tally: Tally,
    clock: Instant,
) -> io::Result<Tally> {
    let mut events = Events::with_capacity(EVENT_CAPACITY);
    let mut buf = vec![0; RECV_BUF];
    loop {
        match poll.poll(&mut events, None) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
        let mut stop = false;
        for event in &events {
            if event.token() == WAKE {
                loop {
                    match inbox.try_recv() {
                        Ok(Message::Replace(client, sock)) => {
                            let mut sock = mio::net::UdpSocket::from_std(sock);
                            poll.registry().register(
                                &mut sock,
                                Token(client),
                                Interest::READABLE,
                            )?;
                            // What arrived before the replacement still counts.
                            let old = std::mem::replace(&mut sockets[client], sock);
                            drain(&old, client, &mut buf, &mut tally, clock);
                        }
                        Ok(Message::Stop) | Err(mpsc::TryRecvError::Disconnected) => stop = true,
                        Err(mpsc::TryRecvError::Empty) => break,
                    }
                    if stop {
                        break;
                    }
                }
            } else if let Some(sock) = sockets.get(event.token().0) {
                drain(sock, event.token().0, &mut buf, &mut tally, clock);
            }
        }
        if stop {
            return Ok(tally);
        }
    }
}

/// Reads everything queued on `sock`: readiness is reported once per burst.
fn drain(
    sock: &mio::net::UdpSocket,
    client: usize,
    buf: &mut [u8],
    tally: &mut Tally,
    clock: Instant,
) {
    loop {
        match sock.recv(buf) {
            Ok(n) => tally.reply(client, &buf[..n], nanos(clock.elapsed().as_nanos())),
            // An ICMP error for an earlier send; the queue may hold more.
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
    }
}

/// Opens a client socket on an ephemeral port, connected to `target`, so
/// that it only receives from there and the relay sees it as one session.
/// It is non-blocking: a full send buffer fails the send instead of
/// delaying the schedule.
fn connect(target: SocketAddr) -> io::Result<UdpSocket> {
    let local: SocketAddr = if target.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let sock = UdpSocket::bind(local)?;
    sock.connect(target)?;
    sock.set_nonblocking(true)?;
    Ok(sock)
}

/// Sleeps until `deadline`, if it is still ahead.
fn sleep_until(deadline: Instant) {
    let left = deadline.saturating_duration_since(Instant::now());
    if !left.is_zero() {
        thread::sleep(left);
    }
}

/// Narrows a nanosecond count, saturating; `u64` nanoseconds span centuries.
fn nanos(n: u128) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(client: u32, seq: u64, sent_ns: u64, size: usize) -> Vec<u8> {
        let mut out = vec![0; size];
        out[..HEADER_LEN].copy_from_slice(
            &Header {
                client,
                seq,
                sent_ns,
            }
            .encode(),
        );
        out
    }

    #[test]
    fn tally_classifies_replies() {
        let mut t = Tally::new(2, 32);
        t.reply(0, &payload(0, 0, 1_000, 32), 11_000);
        t.reply(0, &payload(0, 2, 2_000, 32), 32_000);
        t.reply(0, &payload(0, 1, 1_500, 32), 41_500);
        t.reply(0, &payload(0, 1, 1_500, 32), 41_500);
        t.reply(1, &payload(0, 3, 1_500, 32), 41_500);
        t.reply(1, &payload(1, 0, 1_500, 31), 41_500);
        t.reply(1, &payload(1, 0, 50_000, 32), 41_500);
        t.reply(1, &[0xaa; 32], 41_500);
        assert_eq!(t.received, 4);
        assert_eq!(t.distinct, 3);
        assert_eq!(t.duplicated, 1);
        assert_eq!(t.reordered, 1);
        assert_eq!(t.misrouted, 1);
        assert_eq!(t.corrupt, 3);
        assert_eq!(t.latency.count(), 3);
        assert_eq!(t.latency.max(), 40_000);
    }

    #[test]
    fn report_line_has_every_field_in_order() {
        let report = Report {
            offered_pps: 1,
            achieved_pps: 2,
            duration: Duration::from_micros(3_000_400),
            clients: 4,
            size: 5,
            sent: 6,
            send_errors: 7,
            received: 8,
            lost: 9,
            duplicated: 10,
            reordered: 11,
            misrouted: 12,
            corrupt: 13,
            p50_us: 14,
            p90_us: 15,
            p99_us: 16,
            max_us: 17,
            max_lag_us: 18,
        };
        assert_eq!(
            report.to_string(),
            "offered_pps=1 achieved_pps=2 duration_s=3.000 clients=4 size=5 sent=6 \
             send_errors=7 received=8 lost=9 duplicated=10 reordered=11 misrouted=12 \
             corrupt=13 p50_us=14 p90_us=15 p99_us=16 max_us=17 max_lag_us=18"
        );
    }
}
