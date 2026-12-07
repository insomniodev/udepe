//! The listen command: receives datagrams in batches and writes each to an
//! output as one line, optionally relaying it upstream as well. Its loop is
//! single-threaded and returns on a failure or when asked to stop.

use std::io::{self, Write};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use log::{info, warn};
#[cfg(feature = "forward")]
use udepe_relay::{Config, Prefix, Relay};
use udepe_transport::{ErrorKind, Reactor, Received, RecvBatch};

use crate::control::Control;
use crate::diagnostics::Diagnostics;
#[cfg(feature = "forward")]
use crate::limits::Budget;
use crate::output::Format;
use crate::stats::{self, Schedule};

/// How to set up the listening socket and what to do with the datagrams
/// that arrive on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Settings {
    /// How to print them.
    pub output: Format,
    /// How often to write a stats line, if at all.
    pub stats_interval: Option<Duration>,
    /// Bytes of receive buffer to ask the kernel for, instead of its default.
    pub recv_buffer: Option<usize>,
}

/// How to relay; `None` leaves a setting at the relay's default.
#[cfg(feature = "forward")]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RelaySettings {
    /// How many senders are relayed at once. The default is lowered to what
    /// the host has room for; a given value must fit.
    pub max_sessions: Option<usize>,
    /// How long a session stays open without a datagram from its sender.
    pub idle_timeout: Option<Duration>,
    /// The same for a session that has not had a reply yet.
    pub unanswered_timeout: Option<Duration>,
    /// The networks whose senders are relayed; empty for all.
    pub allow: Vec<Prefix>,
    /// How many senders of one source are relayed at once.
    pub source_sessions: Option<usize>,
    /// How many new senders of one source are accepted per second.
    pub source_open_rate: Option<u32>,
    /// Bytes of send buffer to ask the kernel for on the listening socket,
    /// which replies leave from, instead of its default.
    pub send_buffer: Option<usize>,
    /// Whether every datagram is sent with a system call of its own.
    pub no_offload: bool,
}

/// The loop's links to the rest of the process.
#[derive(Clone, Copy)]
pub struct Process<'a> {
    /// Requests to stop or to report.
    pub control: &'a Control,
    /// Where stats lines go.
    pub status: &'a Diagnostics,
}

/// Receives on `local` until asked to stop, writing each datagram to `out`
/// and stats lines as `settings` and `process.control` say, the last one
/// when the loop ends. An IPv6 address also accepts IPv4 traffic.
///
/// # Errors
///
/// Fails if the socket cannot be bound, if polling or writing fails, or if
/// receiving fails for good; other failed receives are counted and warned
/// about at most once a second.
pub fn listen(
    local: SocketAddr,
    settings: &Settings,
    process: Process<'_>,
    out: &mut impl Write,
) -> io::Result<()> {
    let mut reactor = Reactor::new()?;
    let sock = reactor.bind(local)?;
    let recv_buffer = settings
        .recv_buffer
        .map(|bytes| reactor.set_recv_buffer(sock, bytes))
        .transpose()?;
    info!("listening on {}", reactor.local_addr(sock)?);
    report_buffers(recv_buffer, None);

    let waker = reactor.waker();
    process.control.wake_with(move || waker.wake());
    let mut batch = RecvBatch::new();
    let mut schedule = Schedule::new(settings.stats_interval, Instant::now());
    let mut counts = Counts::default();
    let report = |counts: &Counts| {
        let discarded = process.status.discarded();
        process.status.line(stats::listen_line(
            counts.datagrams,
            counts.bytes,
            counts.receive_errors,
            discarded,
        ));
    };
    // When a failed receive was last reported: at most one line a second.
    let mut warned: Option<Instant> = None;
    let mut serve = |counts: &mut Counts| -> io::Result<()> {
        while !process.control.stopping() {
            reactor.poll(schedule.timeout(Instant::now()))?;
            while let Some(ready) = reactor.next_ready() {
                loop {
                    match reactor.recv(ready, &mut batch) {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(err) if err.kind() == ErrorKind::Fatal => return Err(err.into()),
                        // The socket is still usable and is reported again
                        // by the next poll.
                        Err(err) => {
                            counts.receive_errors += 1;
                            let now = Instant::now();
                            if warned.is_none_or(|at| now.duration_since(at) >= WARN_INTERVAL) {
                                warned = Some(now);
                                warn!("receiving failed: {err}");
                            }
                            break;
                        }
                    }
                    for received in batch.iter() {
                        counts.datagrams += count(received.datagrams().count());
                        counts.bytes += count(received.data.len());
                        write_lines(out, settings.output, received)?;
                    }
                }
            }
            out.flush()?;
            if process.control.take_report() | schedule.due(Instant::now()) {
                report(counts);
            }
        }
        Ok(())
    };
    let served = serve(&mut counts);
    report(&counts);
    served
}

/// The least time between two warnings about failed receives.
const WARN_INTERVAL: Duration = Duration::from_secs(1);

/// What a listener that does not relay has done.
#[derive(Default)]
struct Counts {
    datagrams: u64,
    bytes: u64,
    receive_errors: u64,
}

/// Like [`listen`], and also relays each datagram to `upstream`, routing
/// replies back to the sender through the listening socket. A datagram that
/// cannot be relayed is logged or counted, not fatal.
///
/// # Errors
///
/// Fails if `relay` asks for more than the host allows, if the socket cannot
/// be bound, or if polling, receiving or writing fails.
#[cfg(feature = "forward")]
pub fn forward(
    local: SocketAddr,
    upstream: SocketAddr,
    settings: &Settings,
    relay: &RelaySettings,
    process: Process<'_>,
    out: &mut impl Write,
) -> io::Result<()> {
    let (max_sessions, lowered_by) = Budget::of_host()
        .max_sessions(relay.max_sessions)
        .map_err(io::Error::other)?;
    let mut config = Config::new(upstream);
    config.recv_buffer = settings.recv_buffer;
    config.send_buffer = relay.send_buffer;
    config.offload = !relay.no_offload;
    config.allow.clone_from(&relay.allow);
    let limits = &mut config.limits;
    limits.max_sessions = max_sessions;
    limits.source_sessions = relay.source_sessions;
    limits.source_open_rate = relay.source_open_rate;
    limits.idle_timeout = relay.idle_timeout.unwrap_or(limits.idle_timeout);
    limits.unanswered_timeout = relay
        .unanswered_timeout
        .unwrap_or(limits.unanswered_timeout);

    let mut relay = Relay::bind(local, config)?;
    info!("listening on {}", relay.local_addr()?);
    info!("forwarding to {upstream}");
    let buffers = relay.buffers();
    report_buffers(buffers.recv, buffers.send);
    if let Some(bound) = lowered_by {
        warn!("relaying at most {max_sessions} senders at once: {bound}");
    }

    let handle = relay.handle();
    process.control.wake_with(move || handle.wake());
    let mut schedule = Schedule::new(settings.stats_interval, Instant::now());
    let report = |relay: &mut Relay| {
        let discarded = process.status.discarded();
        process
            .status
            .line(stats::relay_line(&relay.snapshot(), discarded));
    };
    let mut serve = |relay: &mut Relay| -> io::Result<()> {
        while !process.control.stopping() {
            relay.turn(schedule.timeout(Instant::now()), &mut |received| {
                write_lines(out, settings.output, received)
            })?;
            out.flush()?;
            if process.control.take_report() | schedule.due(Instant::now()) {
                report(relay);
            }
        }
        Ok(())
    };
    let served = serve(&mut relay);
    report(&mut relay);
    served
}

/// Reports the buffer sizes the kernel granted, for those that were asked
/// for.
fn report_buffers(recv: Option<usize>, send: Option<usize>) {
    if let Some(bytes) = recv {
        info!("receive buffer: {bytes} bytes");
    }
    if let Some(bytes) = send {
        info!("send buffer: {bytes} bytes");
    }
}

/// Writes each datagram of `received` as one line.
fn write_lines(out: &mut impl Write, format: Format, received: Received<'_>) -> io::Result<()> {
    received
        .datagrams()
        .try_for_each(|datagram| format.write(out, received.from, datagram))
}

fn count(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}
