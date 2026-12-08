//! The state of the trial: its settings, the three programs it owns, their
//! output, and where the run is, changed by keys and by what the programs
//! write.
//!
//! A run starts echo, waits until it says where it listens, starts the
//! relay towards that address, waits the same way, then starts the load
//! against the relay. When the load ends, when anything fails, when the run
//! is cancelled and when the dashboard leaves, every program still running
//! is asked to end, and ended if it does not.

use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use signal_hook::consts::signal::SIGTERM;

use crate::program::{self, Role, Settings, Trial};
use crate::runner::{Line, Running, Stream};

/// Lines of output kept; older ones are forgotten.
const LOG_LINES: usize = 5000;

/// Lines taken from one program per tick, so that a program that writes
/// faster than the screen is drawn cannot hold up the keys.
const LINES_PER_TICK: usize = 2000;

/// Lines that the page keys move by.
const PAGE: usize = 10;

/// How long echo and the relay each get to say they are listening.
const READY_LIMIT: Duration = Duration::from_secs(5);

/// How long the programs get to end once asked, before they are ended; the
/// relay takes at most two seconds.
pub(crate) const STOP_LIMIT: Duration = Duration::from_secs(3);

/// Where the executables are found.
#[derive(Debug)]
pub(crate) enum Launcher {
    /// In this directory. Unless `required`, an executable that is not
    /// there is looked up by name, as a shell would.
    Directory {
        /// The directory, if one is known.
        path: Option<PathBuf>,
        /// Whether the directory was asked for and is the only place to
        /// look.
        required: bool,
    },
    /// Every program is this shell script, given the arguments.
    #[cfg(test)]
    Script(&'static str),
}

impl Launcher {
    /// Looks in `directory` only, or without one beside this executable and
    /// then by name.
    pub(crate) fn new(directory: Option<PathBuf>) -> Self {
        let required = directory.is_some();
        let beside = || Some(std::env::current_exe().ok()?.parent()?.to_owned());
        Self::Directory {
            path: directory.or_else(beside),
            required,
        }
    }

    fn command(&self, binary: &str, args: &[String]) -> Command {
        let mut command = match self {
            Self::Directory { path, required } => {
                let beside = path.as_ref().map(|path| path.join(binary));
                let found = beside.filter(|path| *required || path.is_file());
                Command::new(found.unwrap_or_else(|| binary.into()))
            }
            #[cfg(test)]
            Self::Script(script) => {
                let mut command = Command::new("sh");
                command.args(["-c", script, binary]);
                command
            }
        };
        command.args(args);
        command
    }
}

/// Who wrote a line of output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    /// A program, on stdout.
    Out,
    /// A program, on stderr.
    Err,
    /// The dashboard, about what it did.
    Note,
    /// The dashboard, about what went wrong.
    Problem,
}

/// A line of output.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The program it is about, if any.
    pub(crate) role: Option<Role>,
    /// Who wrote it.
    pub(crate) source: Source,
    /// What it says.
    pub(crate) text: String,
}

/// The most recent output and which part of it is shown.
#[derive(Debug, Default)]
pub(crate) struct Log {
    entries: VecDeque<Entry>,
    /// Lines between the last one shown and the newest; 0 follows the
    /// output.
    scroll: usize,
}

impl Log {
    fn push(&mut self, role: Option<Role>, source: Source, text: String) {
        if self.entries.len() == LOG_LINES {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry { role, source, text });
        // A view that was scrolled back stays on the lines it shows.
        if self.scroll > 0 {
            self.scroll = (self.scroll + 1).min(self.entries.len() - 1);
        }
    }

    fn scroll_back(&mut self, lines: usize) {
        let furthest = self.entries.len().saturating_sub(1);
        self.scroll = self.scroll.saturating_add(lines).min(furthest);
    }

    fn scroll_on(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_sub(lines);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.scroll = 0;
    }

    /// Where a view `height` lines high ends: at the scroll position, or
    /// further on if that would leave the view short.
    fn end(&self, height: usize) -> usize {
        let len = self.entries.len();
        (len - self.scroll.min(len)).max(height.min(len))
    }

    /// Lines newer than the last one that a view `height` lines high shows.
    pub(crate) fn below(&self, height: usize) -> usize {
        self.entries.len() - self.end(height)
    }

    /// The lines to show in a view `height` lines high.
    pub(crate) fn window(&self, height: usize) -> impl Iterator<Item = &Entry> {
        let end = self.end(height);
        self.entries.range(end.saturating_sub(height)..end)
    }
}

/// What one program of the trial is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status<'a> {
    /// It runs, and has not said it is ready.
    Starting,
    /// It runs and is ready, or for the load, sending.
    Running,
    /// It runs and was asked to end.
    Stopping,
    /// It ended, well or not, as described. Ending when asked to is well.
    Ended(&'a str, bool),
}

/// One program the trial started.
#[derive(Debug)]
pub(crate) struct Child {
    /// The command line it was started with.
    pub(crate) command: String,
    /// Where it listens, once it said so.
    pub(crate) address: Option<SocketAddr>,
    process: Option<Running>,
    stopping: bool,
    ended: Option<(String, bool)>,
    /// The most recent error, or the first stderr line if no error was labelled.
    last_error: Option<String>,
}

impl Child {
    /// What the program is doing.
    pub(crate) fn status(&self, role: Role) -> Status<'_> {
        match (&self.process, &self.ended) {
            (Some(_), _) if self.stopping => Status::Stopping,
            (Some(_), _) if role == Role::Load || self.address.is_some() => Status::Running,
            (Some(_), _) => Status::Starting,
            (None, Some((how, well))) => Status::Ended(how, *well),
            (None, None) => Status::Ended("not running", false),
        }
    }

    /// Asks the program to end; asked again, ends it.
    fn stop(&mut self) {
        let Some(process) = &mut self.process else {
            return;
        };
        if self.stopping {
            process.kill();
        } else {
            process.terminate();
            self.stopping = true;
        }
    }

    fn is_running(&self) -> bool {
        self.process.is_some()
    }
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The load ran to its end and reported.
    Finished,
    /// Something went wrong, as described.
    Failed(String),
    /// The user stopped it.
    Cancelled,
}

/// Where the run is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Phase {
    /// No run has started.
    Idle,
    /// The program is started and the run waits until it is ready.
    Starting(Role),
    /// The load is sending.
    Loading,
    /// The run is over and its programs are ending.
    Stopping(Outcome),
    /// The run is over and nothing runs.
    Done(Outcome),
}

/// What the lower part of the screen shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    /// What the programs and the dashboard wrote.
    Output,
    /// The command line of each program.
    Commands,
    /// The load's report and the relay's last stats line, as written.
    Report,
}

impl View {
    /// Every view, in the order Tab goes through them.
    pub(crate) const ALL: [Self; 3] = [Self::Output, Self::Commands, Self::Report];

    /// What the screen calls it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Output => "output",
            Self::Commands => "commands",
            Self::Report => "report",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Output => Self::Commands,
            Self::Commands => Self::Report,
            Self::Report => Self::Output,
        }
    }
}

/// The whole dashboard.
#[derive(Debug)]
pub(crate) struct App {
    /// The settings, editable while nothing runs.
    pub(crate) settings: Settings,
    /// The index of the setting that keys edit.
    pub(crate) focus: usize,
    /// Where the run is.
    pub(crate) phase: Phase,
    /// What the lower part of the screen shows.
    pub(crate) view: View,
    /// Lines the commands or report view is scrolled down by.
    pub(crate) view_scroll: u16,
    /// What the programs and the dashboard wrote.
    pub(crate) log: Log,
    /// The programs of the current or last run, by [`Role::index`].
    pub(crate) children: [Option<Child>; 3],
    /// The relay's last stats line, as written.
    pub(crate) stats: Option<String>,
    /// The load's report, as written.
    pub(crate) report: Option<String>,
    /// The settings of the current or last run.
    pub(crate) trial: Option<Trial>,
    /// Whether the user asked to leave.
    pub(crate) quit: bool,
    /// When the current phase began.
    since: Instant,
    ready_limit: Duration,
    stop_limit: Duration,
    launcher: Launcher,
}

impl App {
    /// A dashboard with nothing running.
    pub(crate) fn new(launcher: Launcher) -> Self {
        Self {
            settings: Settings::default(),
            focus: 0,
            phase: Phase::Idle,
            view: View::Output,
            view_scroll: 0,
            log: Log::default(),
            children: [None, None, None],
            stats: None,
            report: None,
            trial: None,
            quit: false,
            since: Instant::now(),
            ready_limit: READY_LIMIT,
            stop_limit: STOP_LIMIT,
            launcher,
        }
    }

    /// The program of the current or last run in `role`.
    pub(crate) fn child(&self, role: Role) -> Option<&Child> {
        self.children[role.index()].as_ref()
    }

    /// Whether a run is under way, its programs ending included.
    pub(crate) fn busy(&self) -> bool {
        matches!(
            self.phase,
            Phase::Starting(_) | Phase::Loading | Phase::Stopping(_)
        )
    }

    /// How long the load has been sending, while it is.
    pub(crate) fn elapsed(&self) -> Option<Duration> {
        (self.phase == Phase::Loading).then(|| self.since.elapsed())
    }

    /// Acts on a key press.
    pub(crate) fn key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c' | 'q') if control => self.quit = true,
            KeyCode::Char('l') if control => self.log.clear(),
            KeyCode::Tab => {
                self.view = self.view.next();
                self.view_scroll = 0;
            }
            KeyCode::BackTab => {
                self.view = self.view.next().next();
                self.view_scroll = 0;
            }
            KeyCode::Enter => self.run(),
            KeyCode::Esc => self.cancel(),
            KeyCode::PageUp => self.scroll(PAGE, true),
            KeyCode::PageDown => self.scroll(PAGE, false),
            KeyCode::Home => self.scroll(usize::MAX, true),
            KeyCode::End => self.scroll(usize::MAX, false),
            KeyCode::Up => self.focus = self.focus.saturating_sub(1),
            KeyCode::Down => {
                self.focus = (self.focus + 1).min(self.settings.fields.len() - 1);
            }
            _ => self.edit(key),
        }
    }

    fn scroll(&mut self, lines: usize, back: bool) {
        if self.view == View::Output {
            if back {
                self.log.scroll_back(lines);
            } else {
                self.log.scroll_on(lines);
            }
        } else {
            let lines = u16::try_from(lines).unwrap_or(u16::MAX);
            self.view_scroll = if back {
                self.view_scroll.saturating_sub(lines)
            } else {
                self.view_scroll.saturating_add(lines)
            };
        }
    }

    /// Edits the focused setting, unless a run is under way.
    fn edit(&mut self, key: KeyEvent) {
        if self.busy() {
            return;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(field) = self.settings.fields.get_mut(self.focus) else {
            return;
        };
        match key.code {
            KeyCode::Char('u') if control => field.clear(),
            KeyCode::Char(c) if !control && !key.modifiers.contains(KeyModifiers::ALT) => {
                field.push(c);
            }
            KeyCode::Backspace => field.pop(),
            _ => {}
        }
    }

    /// Starts a run, unless one is under way.
    fn run(&mut self) {
        if self.busy() {
            let note = "a trial is running: Esc stops it";
            return self.log.push(None, Source::Note, note.to_owned());
        }
        let trial = match self.settings.trial() {
            Ok(trial) => trial,
            Err(problem) => return self.log.push(None, Source::Problem, problem),
        };
        self.log.scroll = 0;
        self.children = [None, None, None];
        self.stats = None;
        self.report = None;
        self.trial = Some(trial);
        self.start(Role::Echo, &program::echo_args());
    }

    /// Starts the program of `role` and waits for it, or fails the run.
    fn start(&mut self, role: Role, args: &[String]) {
        let binary = role.binary();
        let command = program::command_line(binary, args);
        self.log
            .push(Some(role), Source::Note, format!("$ {command}"));
        match Running::spawn(self.launcher.command(binary, args)) {
            Ok(process) => {
                self.children[role.index()] = Some(Child {
                    command,
                    address: None,
                    process: Some(process),
                    stopping: false,
                    ended: None,
                    last_error: None,
                });
                self.enter(match role {
                    Role::Echo | Role::Relay => Phase::Starting(role),
                    Role::Load => Phase::Loading,
                });
            }
            Err(err) => {
                let mut problem = format!("cannot start {binary}: {err}");
                if err.kind() == io::ErrorKind::NotFound {
                    problem.push_str(" (build it with: cargo build --workspace)");
                }
                self.finish(Outcome::Failed(problem));
            }
        }
    }

    fn enter(&mut self, phase: Phase) {
        self.phase = phase;
        self.since = Instant::now();
    }

    /// Stops the run: asks every program to end. Asked again while they
    /// end, ends them at once.
    fn cancel(&mut self) {
        match self.phase {
            Phase::Starting(_) | Phase::Loading => self.finish(Outcome::Cancelled),
            Phase::Stopping(_) => {
                for child in self.children.iter_mut().flatten() {
                    child.stop();
                }
            }
            Phase::Idle | Phase::Done(_) => {}
        }
    }

    /// Ends the run with `outcome`: every program still running is asked
    /// to end.
    fn finish(&mut self, outcome: Outcome) {
        let (source, text) = match &outcome {
            Outcome::Finished => (Source::Note, "load done: stopping the rest".to_owned()),
            Outcome::Cancelled => (Source::Note, "cancelled: stopping everything".to_owned()),
            Outcome::Failed(why) => (Source::Problem, format!("failed: {why}")),
        };
        self.log.push(None, source, text);
        for child in self.children.iter_mut().flatten() {
            if !child.stopping {
                child.stop();
            }
        }
        self.enter(Phase::Stopping(outcome));
        self.settle();
    }

    /// Moves from stopping to done once nothing runs.
    fn settle(&mut self) {
        if let Phase::Stopping(outcome) = &self.phase
            && !self.children.iter().flatten().any(Child::is_running)
        {
            let outcome = outcome.clone();
            let (source, text) = match &outcome {
                Outcome::Finished => (Source::Note, "trial finished".to_owned()),
                Outcome::Cancelled => (Source::Note, "trial cancelled".to_owned()),
                Outcome::Failed(_) => (Source::Problem, "trial failed".to_owned()),
            };
            self.log.push(None, source, text);
            self.enter(Phase::Done(outcome));
        }
    }

    /// Takes what the programs have written, notices their ends and moves
    /// the run on. Returns whether there is anything new to draw.
    pub(crate) fn tick(&mut self) -> bool {
        let mut changed = self.phase == Phase::Loading;
        for role in Role::ALL {
            let ended = self.take(role, &mut changed);
            if let Some((how, well)) = ended {
                self.ended(role, &how, well);
            }
        }
        self.advance();
        changed
    }

    /// Takes what the program of `role` wrote. Returns how it ended, if it
    /// just did.
    fn take(&mut self, role: Role, changed: &mut bool) -> Option<(String, bool)> {
        let child = self.children[role.index()].as_mut()?;
        let asked = child.stopping;
        let process = child.process.as_mut()?;
        let lines = process.lines(LINES_PER_TICK);
        let exited = process.exited();
        *changed |= !lines.is_empty() || !matches!(exited, Ok(None));
        for line in lines {
            self.file(role, line);
        }
        let (how, well) = match exited {
            Ok(None) => return None,
            // Echo and the load end on the signal that asks them to.
            Ok(Some(status)) if asked && status.signal() == Some(SIGTERM) => {
                ("stopped".to_owned(), true)
            }
            Ok(Some(status)) => (status.to_string(), status.success()),
            Err(err) => (format!("lost track of it: {err}"), false),
        };
        let child = self.children[role.index()].as_mut()?;
        child.process = None;
        child.ended = Some((how.clone(), well));
        Some((how, well))
    }

    /// Files a line from the program of `role`: its address, its counters,
    /// or output.
    fn file(&mut self, role: Role, line: Line) {
        let Some(child) = self.children[role.index()].as_mut() else {
            return;
        };
        match (role, line.stream) {
            (Role::Relay, Stream::Err) if line.text.starts_with("stats:") => {
                self.stats = Some(line.text);
                return;
            }
            (Role::Load, Stream::Out)
                if program::pairs(&line.text).is_some_and(|pairs| pairs.len() > 1) =>
            {
                self.report = Some(line.text);
                return;
            }
            (Role::Echo | Role::Relay, Stream::Err) if child.address.is_none() => {
                child.address = program::listening(&line.text);
            }
            _ => {}
        }
        let source = match line.stream {
            Stream::Out => Source::Out,
            Stream::Err => {
                if child.last_error.is_none()
                    || line.text.starts_with("error:")
                    || line.text.starts_with("panic:")
                {
                    child.last_error = Some(line.text.clone());
                }
                Source::Err
            }
        };
        self.log.push(Some(role), source, line.text);
    }

    /// Acts on the end of the program of `role`.
    fn ended(&mut self, role: Role, how: &str, well: bool) {
        let source = if well { Source::Note } else { Source::Problem };
        let name = role.name();
        self.log
            .push(Some(role), source, format!("{name} ended: {how}"));
        if matches!(self.phase, Phase::Stopping(_) | Phase::Done(_)) {
            return;
        }
        let why = self.child(role).and_then(|child| child.last_error.clone());
        let because = why.map_or_else(String::new, |why| format!(" ({why})"));
        let outcome = match role {
            Role::Load if well && self.report.is_some() => Outcome::Finished,
            Role::Load if well => Outcome::Failed("the load ended without a report".to_owned()),
            Role::Load => Outcome::Failed(format!("load ended: {how}{because}")),
            Role::Echo | Role::Relay if self.phase == Phase::Starting(role) => {
                Outcome::Failed(format!("{name} ended before it was ready: {how}{because}"))
            }
            Role::Echo | Role::Relay => Outcome::Failed(format!("{name} ended: {how}{because}")),
        };
        self.finish(outcome);
    }

    /// Starts the next program once the one before is ready, fails a
    /// program that takes too long to be, and ends programs that take too
    /// long to stop.
    fn advance(&mut self) {
        match self.phase.clone() {
            Phase::Starting(role) => {
                let address = self.child(role).and_then(|child| child.address);
                match (role, address) {
                    (Role::Echo, Some(echo)) => {
                        self.note_ready(role, echo);
                        self.start(Role::Relay, &program::relay_args(echo));
                    }
                    (Role::Relay, Some(relay)) => {
                        self.note_ready(role, relay);
                        if let Some(trial) = self.trial {
                            self.start(Role::Load, &program::load_args(relay, &trial));
                        }
                    }
                    _ if self.since.elapsed() >= self.ready_limit => {
                        let limit = self.ready_limit.as_secs_f64();
                        let name = role.name();
                        self.finish(Outcome::Failed(format!(
                            "{name} did not say it was listening within {limit} s"
                        )));
                    }
                    _ => {}
                }
            }
            Phase::Stopping(_) if self.since.elapsed() >= self.stop_limit => {
                for child in self.children.iter_mut().flatten() {
                    if let Some(process) = &mut child.process {
                        process.kill();
                    }
                }
                self.settle();
            }
            Phase::Stopping(_) => self.settle(),
            Phase::Idle | Phase::Loading | Phase::Done(_) => {}
        }
    }

    fn note_ready(&mut self, role: Role, address: SocketAddr) {
        let text = format!("{} ready on {address}", role.name());
        self.log.push(Some(role), Source::Note, text);
    }

    /// Asks every program to end and waits for them, for at most `limit`;
    /// those still running then are ended.
    pub(crate) fn shutdown(&mut self, limit: Duration) {
        let deadline = Instant::now() + limit;
        for child in self.children.iter_mut().flatten() {
            if let Some(process) = &mut child.process {
                process.terminate();
            }
        }
        loop {
            for child in self.children.iter_mut().flatten() {
                // Taking its output lets a program that is writing go on to
                // its end.
                let gone = child.process.as_mut().is_some_and(|process| {
                    process.lines(usize::MAX);
                    !matches!(process.exited(), Ok(None))
                });
                if gone {
                    child.process = None;
                }
            }
            let running = self.children.iter().flatten().any(Child::is_running);
            if !running || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        // Dropping a program that still runs ends it.
        for child in self.children.iter_mut().flatten() {
            child.process = None;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Stands in for all three programs, by subcommand: echo and the relay
    /// say where they listen and run until asked to end, the relay writing
    /// a last stats line as it does; the load says how it was called, then
    /// reports.
    pub(crate) const FAKE: &str = r#"
        case "$1" in
        echo)
            trap 'exit 0' TERM
            echo "listening on 127.0.0.1:40001" >&2
            ;;
        listen)
            trap 'echo "stats: client_datagrams=40 forwarded_datagrams=40 \
reply_datagrams=40 returned_datagrams=40 forward_dropped=0 sessions=0 sessions_peak=4" >&2; exit 0' TERM
            echo "info: listening on 127.0.0.1:40002" >&2
            echo "info: forwarding to $6:$7" >&2
            echo "stats: client_datagrams=20 forwarded_datagrams=20 reply_datagrams=20 \
returned_datagrams=19 forward_dropped=0 sessions=4 sessions_peak=4" >&2
            ;;
        load)
            echo "$0 $*"
            echo "offered_pps=10 sent=40 send_errors=0 received=39 lost=1 misrouted=0 \
p50_us=80 p99_us=250 max_us=900"
            exit 0
            ;;
        esac
        while :; do sleep 0.02; done
    "#;

    fn app(script: &'static str) -> App {
        App::new(Launcher::Script(script))
    }

    fn press(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn control(app: &mut App, c: char) {
        app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    fn texts(app: &App) -> Vec<(Option<Role>, Source, &str)> {
        let entries = app.log.window(usize::MAX);
        entries
            .map(|e| (e.role, e.source, e.text.as_str()))
            .collect()
    }

    /// Ticks until `done` holds.
    pub(crate) fn wait(app: &mut App, what: &str, done: impl Fn(&App) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(app) {
            assert!(Instant::now() < deadline, "no {what}: {:#?}", texts(app));
            thread::sleep(Duration::from_millis(5));
            app.tick();
        }
    }

    pub(crate) fn done(app: &App) -> bool {
        matches!(app.phase, Phase::Done(_))
    }

    fn pids(app: &App) -> Vec<u32> {
        let running = app.children.iter().flatten();
        let processes = running.filter_map(|child| child.process.as_ref());
        processes.map(Running::pid).collect()
    }

    /// Asserts that none of `pids` is a process any more.
    fn gone(pids: &[u32]) {
        assert_ne!(pids, []);
        for pid in pids {
            let probe = Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(!probe.success(), "process {pid} still exists");
        }
    }

    #[test]
    fn a_run_starts_each_program_once_the_one_before_listens() {
        let mut app = app(FAKE);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.phase, Phase::Starting(Role::Echo));
        assert!(app.child(Role::Relay).is_none(), "relay waits for echo");
        wait(&mut app, "relay", |app| {
            app.phase != Phase::Starting(Role::Echo)
        });
        assert_eq!(app.phase, Phase::Starting(Role::Relay));
        assert!(app.child(Role::Load).is_none(), "load waits for the relay");
        let mut pids = pids(&app);
        wait(&mut app, "load", |app| app.phase == Phase::Loading);
        pids.extend(self::pids(&app));
        wait(&mut app, "end", done);

        assert_eq!(app.phase, Phase::Done(Outcome::Finished));
        let command = |role| app.child(role).unwrap().command.as_str();
        assert_eq!(command(Role::Echo), "udepe-bench echo 0 --bind 127.0.0.1");
        assert!(
            command(Role::Relay)
                .starts_with("udepe listen 0 --bind 127.0.0.1 --forward 127.0.0.1 40001 ")
        );
        assert_eq!(
            command(Role::Load),
            "udepe-bench load 127.0.0.1 40002 --rate 1000 --clients 4 --duration 10"
        );
        let address = |role| app.child(role).unwrap().address;
        assert_eq!(
            address(Role::Echo),
            Some("127.0.0.1:40001".parse().unwrap())
        );
        assert_eq!(
            address(Role::Relay),
            Some("127.0.0.1:40002".parse().unwrap())
        );
        // The relay was stopped after the load and wrote its last counters.
        assert!(
            app.stats
                .as_deref()
                .unwrap()
                .contains("returned_datagrams=40")
        );
        assert!(app.report.as_deref().unwrap().contains("p99_us=250"));
        for role in Role::ALL {
            let status = app.child(role).unwrap().status(role);
            assert_eq!(status, Status::Ended("exit status: 0", true), "{role:?}");
        }
        gone(&pids);
        let lines = texts(&app);
        assert!(lines.contains(&(
            Some(Role::Relay),
            Source::Err,
            "info: forwarding to 127.0.0.1:40001"
        )));
        assert!(
            !lines.iter().any(|line| line.2.starts_with("stats:")),
            "counters are not output"
        );
        assert_eq!(lines.last().unwrap().2, "trial finished");
    }

    #[test]
    fn settings_change_only_while_nothing_runs() {
        let mut app = app(FAKE);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.focus, 0);
        control(&mut app, 'u');
        for c in "250".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Char('2'));
        app.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
        for _ in 0..5 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(app.focus, 2, "stops at the last setting");
        control(&mut app, 'u');
        press(&mut app, KeyCode::Char('1'));
        let values = |app: &App| app.settings.fields.clone().map(|field| field.value);
        assert_eq!(values(&app), ["250", "2", "1"]);

        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('9'));
        press(&mut app, KeyCode::Backspace);
        control(&mut app, 'u');
        assert_eq!(values(&app), ["250", "2", "1"], "locked while running");
        press(&mut app, KeyCode::Enter);
        let note = (None, Source::Note, "a trial is running: Esc stops it");
        assert!(texts(&app).contains(&note));
        wait(&mut app, "end", done);
        assert!(
            app.child(Role::Load)
                .unwrap()
                .command
                .ends_with("--rate 250 --clients 2 --duration 1")
        );
        press(&mut app, KeyCode::Char('0'));
        assert_eq!(values(&app), ["250", "2", "10"], "editable again");
    }

    #[test]
    fn invalid_settings_start_nothing() {
        let mut app = app(FAKE);
        control(&mut app, 'u');
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.phase, Phase::Idle);
        assert!(app.children.iter().all(Option::is_none));
        let problem = (None, Source::Problem, "rate must be a whole number above 0");
        assert_eq!(texts(&app), [problem]);
    }

    #[test]
    fn a_program_that_ends_early_fails_the_run_and_stops_the_rest() {
        let script = r#"
            case "$1" in
            echo) echo "listening on 127.0.0.1:40001" >&2 ;;
            listen) echo "error: address in use" >&2; exit 1 ;;
            esac
            while :; do sleep 0.02; done
        "#;
        let mut app = app(script);
        press(&mut app, KeyCode::Enter);
        wait(&mut app, "relay", |app| app.child(Role::Relay).is_some());
        let echo = pids(&app);
        wait(&mut app, "end", done);
        let why = "relay ended before it was ready: exit status: 1 (error: address in use)";
        assert_eq!(app.phase, Phase::Done(Outcome::Failed(why.to_owned())));
        assert!(app.child(Role::Load).is_none(), "the load never started");
        let echo_status = app.child(Role::Echo).unwrap().status(Role::Echo);
        assert!(matches!(echo_status, Status::Ended(..)), "{echo_status:?}");
        gone(&echo);
        assert!(texts(&app).contains(&(None, Source::Problem, &*format!("failed: {why}"))));
    }

    #[test]
    fn a_failed_load_stops_the_relay_and_echo() {
        let script = r#"
            case "$1" in
            echo) echo "listening on 127.0.0.1:40001" >&2 ;;
            listen) echo "info: listening on 127.0.0.1:40002" >&2 ;;
            load) echo "error: invalid address" >&2; echo "usage: load ..." >&2; exit 2 ;;
            esac
            while :; do sleep 0.02; done
        "#;
        let mut app = app(script);
        press(&mut app, KeyCode::Enter);
        wait(&mut app, "load", |app| app.child(Role::Load).is_some());
        let pids = pids(&app);
        wait(&mut app, "end", done);
        let why = "load ended: exit status: 2 (error: invalid address)";
        assert_eq!(app.phase, Phase::Done(Outcome::Failed(why.to_owned())));
        gone(&pids);
    }

    #[test]
    fn a_program_that_never_listens_fails_the_run_in_time() {
        let script = r#"
            [ "$1" = echo ] && echo "listening on 127.0.0.1:40001" >&2
            while :; do sleep 0.02; done
        "#;
        let mut app = app(script);
        app.ready_limit = Duration::from_millis(200);
        press(&mut app, KeyCode::Enter);
        wait(&mut app, "relay", |app| app.child(Role::Relay).is_some());
        let pids = pids(&app);
        wait(&mut app, "end", done);
        let why = "relay did not say it was listening within 0.2 s";
        assert_eq!(app.phase, Phase::Done(Outcome::Failed(why.to_owned())));
        assert!(app.child(Role::Load).is_none());
        gone(&pids);
    }

    #[test]
    fn esc_cancels_and_again_ends_programs_that_do_not_listen() {
        let script = r#"
            trap '' TERM
            case "$1" in
            echo) echo "listening on 127.0.0.1:40001" >&2 ;;
            listen) echo "info: listening on 127.0.0.1:40002" >&2 ;;
            load) echo "trap installed" ;;
            esac
            while :; do sleep 0.02; done
        "#;
        let mut app = app(script);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.phase, Phase::Idle, "nothing to cancel");
        press(&mut app, KeyCode::Enter);
        wait(&mut app, "load signal handler", |app| {
            texts(app).contains(&(Some(Role::Load), Source::Out, "trap installed"))
        });
        let pids = pids(&app);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.phase, Phase::Stopping(Outcome::Cancelled));
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(5));
            app.tick();
        }
        assert_eq!(
            app.phase,
            Phase::Stopping(Outcome::Cancelled),
            "TERM ignored"
        );
        let load = app.child(Role::Load).unwrap().status(Role::Load);
        assert_eq!(load, Status::Stopping);
        press(&mut app, KeyCode::Esc);
        wait(&mut app, "end", done);
        assert_eq!(app.phase, Phase::Done(Outcome::Cancelled));
        let killed = Status::Ended("signal: 9 (SIGKILL)", false);
        for role in Role::ALL {
            assert_eq!(app.child(role).unwrap().status(role), killed, "{role:?}");
        }
        gone(&pids);
    }

    #[test]
    fn programs_that_do_not_stop_are_ended_at_the_limit() {
        let script = r#"
            trap '' TERM
            echo "listening on 127.0.0.1:40001" >&2
            while :; do sleep 0.02; done
        "#;
        let mut app = app(script);
        app.stop_limit = Duration::from_millis(100);
        press(&mut app, KeyCode::Enter);
        wait(&mut app, "relay", |app| app.child(Role::Relay).is_some());
        let pids = pids(&app);
        let asked = Instant::now();
        press(&mut app, KeyCode::Esc);
        wait(&mut app, "end", done);
        assert!(asked.elapsed() < STOP_LIMIT, "ended at the shorter limit");
        assert_eq!(app.phase, Phase::Done(Outcome::Cancelled));
        gone(&pids);
    }

    #[test]
    fn a_missing_program_fails_the_run() {
        let mut app = App::new(Launcher::new(Some("/nonexistent".into())));
        press(&mut app, KeyCode::Enter);
        let problem = "cannot start udepe-bench: No such file or directory (os error 2) \
                       (build it with: cargo build --workspace)";
        assert_eq!(app.phase, Phase::Done(Outcome::Failed(problem.to_owned())));
    }

    #[test]
    fn shutdown_ends_every_program() {
        let mut app = app(FAKE);
        press(&mut app, KeyCode::Enter);
        wait(&mut app, "relay ready", |app| {
            app.child(Role::Relay)
                .is_some_and(|child| child.address.is_some())
        });
        let pids = pids(&app);
        let started = Instant::now();
        app.shutdown(Duration::from_secs(10));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "ended when asked"
        );
        assert!(!app.children.iter().flatten().any(Child::is_running));
        gone(&pids);

        // One that does not end when asked is ended at the limit.
        let mut app = self::app("trap '' TERM; echo 'listening on 127.0.0.1:1' >&2; exec sleep 30");
        press(&mut app, KeyCode::Enter);
        wait(&mut app, "relay", |app| app.child(Role::Relay).is_some());
        let pids = self::pids(&app);
        let started = Instant::now();
        app.shutdown(Duration::from_millis(100));
        assert!(started.elapsed() >= Duration::from_millis(100));
        gone(&pids);
    }

    #[test]
    fn tab_goes_round_the_views_and_page_keys_scroll_the_one_shown() {
        let mut app = app(FAKE);
        assert_eq!(app.view, View::Output);
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.view, View::Report);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.view_scroll, 10);
        press(&mut app, KeyCode::Tab);
        assert_eq!((app.view, app.view_scroll), (View::Output, 0));
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.view, View::Commands);
        assert!(!app.quit);
        control(&mut app, 'q');
        assert!(app.quit);
    }

    #[test]
    fn a_scrolled_log_stays_where_it_is() {
        let mut log = Log::default();
        let shown = |log: &Log, height| -> Vec<String> {
            log.window(height).map(|e| e.text.clone()).collect()
        };
        for n in 0..30 {
            log.push(None, Source::Out, n.to_string());
        }
        assert_eq!(shown(&log, 3), ["27", "28", "29"]);
        log.scroll_back(PAGE);
        assert_eq!(shown(&log, 3), ["17", "18", "19"]);
        log.push(None, Source::Out, "30".to_owned());
        assert_eq!(
            (shown(&log, 3), log.below(3)),
            (vec!["17".into(), "18".into(), "19".into()], 11)
        );
        log.scroll_back(usize::MAX);
        assert_eq!(shown(&log, 3), ["0", "1", "2"], "the view stays full");
        assert_eq!((log.below(3), log.below(100)), (28, 0));
        log.scroll_on(usize::MAX);
        assert_eq!(shown(&log, 3), ["28", "29", "30"]);
        assert_eq!(shown(&log, 100).len(), 31);

        for n in 0..LOG_LINES {
            log.push(None, Source::Out, n.to_string());
        }
        assert_eq!(log.window(usize::MAX).count(), LOG_LINES);
        log.clear();
        assert_eq!((shown(&log, 3).len(), log.below(3)), (0, 0));
        log.scroll_back(PAGE);
        assert_eq!(log.below(3), 0);
    }
}
