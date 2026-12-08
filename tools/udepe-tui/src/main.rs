//! Terminal dashboard for udepe: one local relay trial. It starts an echo
//! upstream, a relay in front of it and a load generator against the relay,
//! all on loopback, and shows what each counted.
//!
//! Nothing here depends on udepe itself: the programs run as child
//! processes, started with the command line a shell would give them, and
//! are read like any other reader of their output would read them.
//! - [`program`] is pure: command lines, readiness and results.
//! - [`runner`] runs one program and queues its output.
//! - [`app`] is the trial that keys and output move on.
//! - [`ui`] draws it.

mod app;
mod program;
mod runner;
mod ui;

use std::ffi::OsString;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};

use crate::app::{App, Launcher, STOP_LIMIT};

const USAGE: &str = "\
usage: udepe-tui [--bin-dir <directory>]
    Run a local relay trial: udepe-bench echo, then udepe listen --forward
    in front of it, then udepe-bench load against the relay, each started
    once the one before is listening, all on 127.0.0.1. When the load ends,
    fails or is stopped, the others are stopped too.
  --bin-dir <directory>
      Where the udepe and udepe-bench executables are (default: beside
      this one, then the search path).
  udepe-tui -h | --help
  udepe-tui -V | --version
keys:
  Enter               run the trial
  Esc                 stop it; again, end its programs at once
  Up, Down            select rate, clients or duration (while idle)
  typing, Backspace   edit it; Ctrl+U empties it
  Tab, Shift+Tab      show output, commands or the raw report
  PgUp, PgDn          scroll that view; Home, End: oldest, newest
  Ctrl+L              clear the output
  Ctrl+C, Ctrl+Q      stop every program and leave
";

/// How long the screen waits for a key before looking at the programs and
/// at the signals.
const TICK: Duration = Duration::from_millis(50);

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Version,
    /// Show the dashboard, with the executables in this directory if given.
    Run(Option<PathBuf>),
}

fn parse(args: &[OsString]) -> Option<Command> {
    let is = |arg: &OsString, names: &[&str]| names.iter().any(|name| arg == name);
    match args {
        [] => Some(Command::Run(None)),
        [arg] if is(arg, &["-h", "--help", "help"]) => Some(Command::Help),
        [arg] if is(arg, &["-V", "--version", "version"]) => Some(Command::Version),
        [option, directory] if is(option, &["--bin-dir"]) && !directory.is_empty() => {
            Some(Command::Run(Some(directory.into())))
        }
        _ => None,
    }
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let directory = match parse(&args) {
        Some(Command::Run(directory)) => directory,
        Some(Command::Help) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some(Command::Version) => {
            println!("udepe-tui {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        None => {
            eprintln!("error: invalid arguments");
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        eprintln!("error: udepe-tui needs a terminal");
        return ExitCode::FAILURE;
    }
    match run(directory) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Shows the dashboard until the user leaves or a signal asks to, then ends
/// the programs it started and gives the terminal back.
fn run(directory: Option<PathBuf>) -> io::Result<()> {
    let leave = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        signal_hook::flag::register(signal, Arc::clone(&leave))?;
    }
    let mut app = App::new(Launcher::new(directory));
    let mut terminal = ratatui::try_init()?;
    let shown = show(&mut terminal, &mut app, &leave);
    app.shutdown(STOP_LIMIT);
    ratatui::restore();
    shown
}

fn show(terminal: &mut DefaultTerminal, app: &mut App, leave: &AtomicBool) -> io::Result<()> {
    let events = read_events()?;
    let mut stale = true;
    while !app.quit && !leave.load(Ordering::Relaxed) {
        if stale {
            terminal.draw(|frame| ui::draw(frame, app))?;
            stale = false;
        }
        match events.recv_timeout(TICK) {
            Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                app.key(key);
                stale = true;
            }
            Ok(Event::Resize(..)) => stale = true,
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("the terminal cannot be read"));
            }
        }
        stale |= app.tick();
    }
    Ok(())
}

/// Starts the thread that reads the terminal, until reading fails. Reading
/// is not done by the loop that draws because it may never return once the
/// terminal is gone, and the signal that says so must still be acted on.
fn read_events() -> io::Result<Receiver<Event>> {
    let (queue, events) = mpsc::channel();
    thread::Builder::new().name("input".into()).spawn(move || {
        while let Ok(event) = event::read() {
            if queue.send(event).is_err() {
                break;
            }
        }
    })?;
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Option<Command> {
        let args: Vec<OsString> = args.iter().map(Into::into).collect();
        parse(&args)
    }

    #[test]
    fn parses_arguments() {
        assert_eq!(parsed(&[]), Some(Command::Run(None)));
        assert_eq!(
            parsed(&["--bin-dir", "target/debug"]),
            Some(Command::Run(Some("target/debug".into())))
        );
        for help in ["-h", "--help", "help"] {
            assert_eq!(parsed(&[help]), Some(Command::Help));
        }
        for version in ["-V", "--version", "version"] {
            assert_eq!(parsed(&[version]), Some(Command::Version));
        }
        for bad in [
            &["--bin-dir"][..],
            &["--bin-dir", ""],
            &["--bin-dir", "a", "b"],
            &["listen"],
            &["--help", "listen"],
        ] {
            assert_eq!(parsed(bad), None, "{bad:?}");
        }
    }
}
