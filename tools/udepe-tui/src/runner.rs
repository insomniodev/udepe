//! A program run as a child process: its output arrives as lines on a
//! queue, read by one thread per stream, and it can be asked to stop.

use std::io::{self, BufRead, BufReader, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread;

use rustix::process::{Pid, Signal, kill_process};
use unicode_width::UnicodeWidthChar;

/// Lines the queue holds before the readers wait, and with them the program
/// once its pipe is full: output is never dropped.
const QUEUE: usize = 1024;

/// Characters of a line that are kept.
const MAX_LINE: usize = 1024;

/// Where a line was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stream {
    /// Standard output: data.
    Out,
    /// Standard error: status.
    Err,
}

/// One line of output, without its line break.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Line {
    /// Where it was written.
    pub(crate) stream: Stream,
    /// The line, made safe to show by [`clean`].
    pub(crate) text: String,
}

/// A started program.
#[derive(Debug)]
pub(crate) struct Running {
    child: Child,
    lines: Receiver<Line>,
    /// Whether both streams have ended and all their lines were taken.
    drained: bool,
    status: Option<ExitStatus>,
}

impl Running {
    /// Starts `command` with no input and with its output captured.
    ///
    /// # Errors
    ///
    /// Fails if the program or a thread to read it cannot be started.
    pub(crate) fn spawn(mut command: Command) -> io::Result<Self> {
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (queue, lines) = mpsc::sync_channel(QUEUE);
        let mut running = Self {
            child,
            lines,
            drained: false,
            status: None,
        };
        let child = &mut running.child;
        // If the second reader fails to start, dropping `running` ends the
        // program and with it the first.
        if let Some(out) = child.stdout.take() {
            read_lines(out, Stream::Out, queue.clone())?;
        }
        if let Some(err) = child.stderr.take() {
            read_lines(err, Stream::Err, queue)?;
        }
        Ok(running)
    }

    /// The process id of the program.
    #[cfg(test)]
    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Takes up to `limit` lines of output that are waiting.
    pub(crate) fn lines(&mut self, limit: usize) -> Vec<Line> {
        let mut taken = Vec::new();
        while taken.len() < limit {
            match self.lines.try_recv() {
                Ok(line) => taken.push(line),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.drained = true;
                    break;
                }
            }
        }
        taken
    }

    /// Returns how the program ended, once it has and all its output was
    /// taken by [`Running::lines`]; `None` until then.
    ///
    /// # Errors
    ///
    /// Fails if the program cannot be waited for.
    pub(crate) fn exited(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.status.is_none() && self.drained {
            self.status = self.child.try_wait()?;
        }
        Ok(self.status)
    }

    /// Asks the program to end, with `SIGTERM`.
    pub(crate) fn terminate(&mut self) {
        // The id stays the program's until it is waited for, which only
        // `exited` and `kill` do.
        if self.status.is_none() {
            let _ = kill_process(Pid::from_child(&self.child), Signal::TERM);
        }
    }

    /// Ends the program at once and waits for it.
    pub(crate) fn kill(&mut self) {
        if self.status.is_none() {
            let _ = self.child.kill();
            self.status = self.child.wait().ok();
        }
    }
}

impl Drop for Running {
    /// A program does not outlive its place in the dashboard.
    fn drop(&mut self) {
        self.kill();
    }
}

/// Starts a thread that queues each line of `source` until it ends or
/// nobody takes the lines any more.
fn read_lines(
    source: impl Read + Send + 'static,
    stream: Stream,
    queue: SyncSender<Line>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("output".into())
        .spawn(move || {
            let mut source = BufReader::new(source);
            let mut line = Vec::new();
            loop {
                line.clear();
                match source.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let text = clean(&line);
                if queue.send(Line { stream, text }).is_err() {
                    break;
                }
            }
        })
        .map(drop)
}

/// Returns `line` as text that is safe to put on a screen: without its line
/// break, with tabs as spaces, anything else that does not take up a column
/// of its own replaced, and cut after [`MAX_LINE`] characters.
pub(crate) fn clean(line: &[u8]) -> String {
    let mut line = line;
    while let [rest @ .., b'\r' | b'\n'] = line {
        line = rest;
    }
    let text = String::from_utf8_lossy(line);
    let mut chars = text.chars().map(|c| match c {
        '\t' => ' ',
        // A payload that is not text decodes to anything, such as marks
        // that combine with the character before them.
        c if !c.is_ascii() && c.width().unwrap_or(0) == 0 => char::REPLACEMENT_CHARACTER,
        c if c.is_control() => char::REPLACEMENT_CHARACTER,
        c => c,
    });
    let mut cleaned: String = chars.by_ref().take(MAX_LINE).collect();
    if chars.next().is_some() {
        cleaned.push('…');
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn shell(script: &str) -> Running {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        Running::spawn(command).unwrap()
    }

    /// Collects the output of `running` until it has ended.
    fn finish(running: &mut Running) -> (Vec<Line>, ExitStatus) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut lines = Vec::new();
        loop {
            lines.extend(running.lines(usize::MAX));
            if let Some(status) = running.exited().unwrap() {
                return (lines, status);
            }
            assert!(Instant::now() < deadline, "still running: {lines:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn texts(lines: &[Line], stream: Stream) -> Vec<&str> {
        let lines = lines.iter().filter(|line| line.stream == stream);
        lines.map(|line| line.text.as_str()).collect()
    }

    #[test]
    fn output_arrives_by_stream_and_then_the_status() {
        let mut running = shell("echo one; echo two >&2; printf 'no break'; exit 3");
        let (lines, status) = finish(&mut running);
        assert_eq!(texts(&lines, Stream::Out), ["one", "no break"]);
        assert_eq!(texts(&lines, Stream::Err), ["two"]);
        assert_eq!(status.code(), Some(3));
        // Asking again, or to stop, after the end changes nothing.
        running.terminate();
        running.kill();
        assert_eq!(running.exited().unwrap(), Some(status));
    }

    #[test]
    fn terminate_lets_the_program_end_itself() {
        let script = "trap 'echo bye; exit 0' TERM; echo ready; while :; do sleep 0.02; done";
        let mut running = shell(script);
        let started = Instant::now();
        while running.lines(1).is_empty() {
            assert!(started.elapsed() < Duration::from_secs(10), "no output");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(running.exited().unwrap(), None);
        running.terminate();
        let (lines, status) = finish(&mut running);
        assert_eq!(texts(&lines, Stream::Out), ["bye"]);
        assert_eq!(status.code(), Some(0));
    }

    #[test]
    fn kill_ends_a_program_that_ignores_requests() {
        use std::os::unix::process::ExitStatusExt;

        let mut running = shell("trap '' TERM; echo ready; exec sleep 30");
        let started = Instant::now();
        while running.lines(1).is_empty() {
            assert!(started.elapsed() < Duration::from_secs(10), "no output");
            thread::sleep(Duration::from_millis(5));
        }
        running.kill();
        let (_, status) = finish(&mut running);
        assert_eq!(status.signal(), Some(9));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_program_that_cannot_start_is_an_error() {
        let command = Command::new("/nonexistent/udepe");
        let err = Running::spawn(command).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn lines_are_made_safe_to_show() {
        assert_eq!(clean(b"plain\r\n"), "plain");
        assert_eq!(clean(b"a\tb"), "a b");
        assert_eq!(clean(b"\x1b[31mred\x07"), "\u{fffd}[31mred\u{fffd}");
        assert_eq!(clean(b"\xff\xfe"), "\u{fffd}\u{fffd}");
        assert_eq!(clean("añ€ 語\n".as_bytes()), "añ€ 語");
        assert_eq!(
            clean("a\u{31c}b\u{200b}\u{85}".as_bytes()),
            "a\u{fffd}b\u{fffd}\u{fffd}"
        );
        assert_eq!(clean(b""), "");
        let long = clean(&vec![b'x'; MAX_LINE + 1]);
        assert_eq!(long.chars().count(), MAX_LINE + 1);
        assert!(long.ends_with("x…"));
        assert_eq!(clean(&vec![b'x'; MAX_LINE]).chars().count(), MAX_LINE);
    }
}
