//! Binary boundary: reads arguments, starts the diagnostics, resolves
//! addresses and maps failures to exit codes. All behavior lives in the
//! libraries.

// Code that handles datagrams must not be able to panic on what a peer sends.
#![cfg_attr(
    not(test),
    warn(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented
    )
)]

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::panic;
use std::process::{self, ExitCode};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use log::{error, info, warn};
use signal_hook::consts::signal::{SIGINT, SIGTERM, SIGUSR1};
use signal_hook::iterator::Signals;
use udepe::cli::{self, Command, Endpoint, Family};
use udepe::control::Control;
use udepe::diagnostics::Diagnostics;
use udepe::listen::{self, Process};
use udepe_transport::MAX_DATAGRAM;

/// Receives everything reported on stderr once the arguments are understood.
static DIAGNOSTICS: OnceLock<Diagnostics> = OnceLock::new();

/// Requests to the listen loop, made by the signal thread.
static CONTROL: Control = Control::new();

/// How long the listen loop gets to end after being asked to.
const STOP_LIMIT: Duration = Duration::from_secs(2);

/// How long the exit waits for a slow reader of stderr to take the last lines.
const DRAIN_LIMIT: Duration = Duration::from_secs(1);

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let utf8_args: Option<Vec<&str>> = args.iter().map(|arg| arg.to_str()).collect();
    let parsed = utf8_args
        .ok_or(cli::Error::NotUnicode)
        .and_then(|args| cli::parse(&args));

    let cmd = match parsed {
        Ok(cmd) => cmd,
        Err(err) => {
            if err != cli::Error::Usage {
                eprintln!("{err}");
            }
            eprint!("{}", cli::usage(args.first().and_then(|arg| arg.to_str())));
            return ExitCode::from(2);
        }
    };
    let diagnostics = match Diagnostics::start(io::stderr()) {
        Ok(diagnostics) => DIAGNOSTICS.get_or_init(|| diagnostics),
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };
    report_panics(diagnostics);
    if log::set_logger(diagnostics).is_ok() {
        log::set_max_level(match &cmd {
            Command::Listen(args) => args.log_level,
            Command::Help(_) | Command::Version | Command::Send { .. } => cli::DEFAULT_LOG_LEVEL,
        });
    }

    let code = run(cmd, diagnostics).unwrap_or_else(|err| {
        error!("{err}");
        ExitCode::FAILURE
    });
    diagnostics.drain(DRAIN_LIMIT);
    code
}

fn run(cmd: Command<'_>, diagnostics: &'static Diagnostics) -> io::Result<ExitCode> {
    match cmd {
        Command::Help(usage) => {
            io::stdout().write_all(usage.as_bytes())?;
        }
        Command::Version => {
            io::stdout().write_all(cli::VERSION.as_bytes())?;
        }
        Command::Send { dest, message } => {
            let dest = resolve(dest, None)?;
            let payload = match message {
                Some(message) => message.as_bytes().to_vec(),
                None => read_payload(io::stdin().lock())?,
            };
            let n = udepe_transport::send_to(dest, &payload)?;
            info!("sent {n} bytes to {dest}");
        }
        Command::Listen(args) => {
            // Before resolving names, which can take long: a signal that
            // arrives meanwhile is then acted on rather than fatal.
            watch_signals(diagnostics)?;
            let local = resolve(args.local, args.family)?;
            let process = Process {
                control: &CONTROL,
                status: diagnostics,
            };
            let out = &mut io::stdout().lock();
            #[cfg(feature = "forward")]
            if let Some(relay) = args.relay {
                let upstream = resolve(relay.upstream, args.family)?;
                let (settings, relay) = (&args.settings, &relay.settings);
                listen::forward(local, upstream, settings, relay, process, out)?;
                return Ok(ExitCode::SUCCESS);
            }
            listen::listen(local, &args.settings, process, out)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Makes a panic on any thread report itself as one `panic:` line through
/// the diagnostics, which a stalled reader of stderr cannot hold up, before
/// the process aborts.
fn report_panics(diagnostics: &'static Diagnostics) {
    panic::set_hook(Box::new(move |info| {
        let message = info.payload_as_str().unwrap_or("no message");
        let line = match info.location() {
            Some(at) => format!("panic: {message} at {at}\n"),
            None => format!("panic: {message}\n"),
        };
        diagnostics.line(line);
        diagnostics.drain(DRAIN_LIMIT);
    }));
}

/// Starts the thread that turns signals into requests to the listen loop:
/// `SIGUSR1` asks for a stats line, `SIGINT` and `SIGTERM` ask it to stop.
/// A loop that has not ended [`STOP_LIMIT`] after being asked, because it
/// waits for a reader of its output, is ended from here.
fn watch_signals(diagnostics: &'static Diagnostics) -> io::Result<()> {
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGUSR1])?;
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            for signal in signals.forever() {
                if signal == SIGUSR1 {
                    CONTROL.report();
                    continue;
                }
                CONTROL.stop();
                thread::sleep(STOP_LIMIT);
                warn!("stopping took more than {STOP_LIMIT:?}: output may be incomplete");
                diagnostics.drain(DRAIN_LIMIT);
                process::exit(0);
            }
        })?;
    Ok(())
}

/// Reads a datagram's payload from `input` up to its end. Reads one byte
/// more than a datagram can hold, so that input that is too long fails to
/// send instead of being cut short.
fn read_payload(input: impl Read) -> io::Result<Vec<u8>> {
    let mut payload = Vec::new();
    let limit = u64::try_from(MAX_DATAGRAM + 1).unwrap_or(u64::MAX);
    input.take(limit).read_to_end(&mut payload)?;
    Ok(payload)
}

/// Resolves `ep` to its first address, or its first one of `family` if one
/// is given, naming the host in the error.
fn resolve(ep: Endpoint<'_>, family: Option<Family>) -> io::Result<SocketAddr> {
    let invalid =
        |err: io::Error| io::Error::new(err.kind(), format!("invalid address {}: {err}", ep.host));
    let addrs =
        udepe_transport::resolve_all(ep.host, ep.port).map_err(|err| invalid(err.into()))?;
    let wanted = |addr: &SocketAddr| family.is_none_or(|family| family.includes(addr));
    addrs.into_iter().find(wanted).ok_or_else(|| {
        let missing = match family {
            Some(family) => format!("no {family} address"),
            None => "no addresses found".to_owned(),
        };
        invalid(io::Error::new(io::ErrorKind::NotFound, missing))
    })
}
