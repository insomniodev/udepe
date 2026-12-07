//! Helpers for driving the built binary: child processes whose output is
//! read with a deadline, and UDP sockets that time out instead of blocking.

#![allow(
    dead_code,
    reason = "compiled into several test crates, each using a subset"
)]

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// Path of the binary under test.
pub(crate) const BIN: &str = env!("CARGO_BIN_EXE_udepe");

/// How long any single wait on the binary or a socket may take.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(5);

/// Top-level usage for all builds.
pub(crate) const USAGE: &[u8] = b"\
usage:
  udepe send <host> <port> [message]
      Send one datagram.
  udepe listen <port> [--bind <address>] [options]
      Print received datagrams.
  udepe <command> --help
      Show help for a command.
  udepe --version
      Print the version and build commit.
";

/// Returns `prefix` followed by the usage text.
pub(crate) fn after_usage(prefix: &str, usage: &[u8]) -> Vec<u8> {
    [prefix.as_bytes(), usage].concat()
}

/// One pipe of a child, read on a background thread so every read can
/// give up at a deadline.
pub(crate) struct Stream {
    chunks: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    eof: bool,
    stalled: Arc<AtomicBool>,
}

impl Stream {
    fn new(mut pipe: impl Read + Send + 'static) -> Self {
        let (tx, chunks) = mpsc::channel();
        let stalled = Arc::new(AtomicBool::new(false));
        let stall = Arc::clone(&stalled);
        thread::spawn(move || {
            let mut buf = [0; 4096];
            // The pipe ends with the child; a closed receiver ends the thread.
            while let Ok(n @ 1..) = pipe.read(&mut buf) {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
                while stall.load(Ordering::Relaxed) {
                    thread::park();
                }
            }
        });
        Self {
            chunks,
            buf: Vec::new(),
            eof: false,
            stalled,
        }
    }

    /// A stream that is already at its end.
    fn ended() -> Self {
        let (_, chunks) = mpsc::channel();
        Self {
            chunks,
            buf: Vec::new(),
            eof: true,
            stalled: Arc::default(),
        }
    }

    /// Stops reading the pipe while keeping it open, as a reader that has
    /// hung would. At most one more chunk is taken from it.
    pub(crate) fn stall(&self) {
        self.stalled.store(true, Ordering::Relaxed);
    }

    /// Waits until more bytes arrive or the pipe ends, panicking at `deadline`.
    fn fill(&mut self, deadline: Instant) {
        let wait = deadline.saturating_duration_since(Instant::now());
        match self.chunks.recv_timeout(wait) {
            Ok(chunk) => self.buf.extend(chunk),
            Err(RecvTimeoutError::Disconnected) => self.eof = true,
            Err(RecvTimeoutError::Timeout) => panic!(
                "no output within {TIMEOUT:?}; so far: {:?}",
                String::from_utf8_lossy(&self.buf)
            ),
        }
    }

    /// Returns the next line without its `\n`.
    pub(crate) fn line(&mut self) -> Vec<u8> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let mut line: Vec<u8> = self.buf.drain(..=i).collect();
                line.pop();
                return line;
            }
            assert!(
                !self.eof,
                "stream ended before a full line: {:?}",
                String::from_utf8_lossy(&self.buf)
            );
            self.fill(deadline);
        }
    }

    /// Returns the next line as text, which it must be.
    pub(crate) fn text_line(&mut self) -> String {
        String::from_utf8(self.line()).expect("line is UTF-8")
    }

    /// Returns everything up to the end of the stream.
    pub(crate) fn read_to_end(&mut self) -> Vec<u8> {
        let deadline = Instant::now() + TIMEOUT;
        while !self.eof {
            self.fill(deadline);
        }
        std::mem::take(&mut self.buf)
    }
}

/// A running `udepe`, killed and reaped on drop.
pub(crate) struct Proc {
    child: Child,
    pub(crate) stdout: Stream,
    pub(crate) stderr: Stream,
}

impl Proc {
    /// Starts the binary with `args` and both output pipes read.
    pub(crate) fn spawn<S: AsRef<OsStr>>(args: impl IntoIterator<Item = S>) -> Self {
        let (child, stdout) = start(binary(args), Stdio::null());
        Self::with(child, Stream::new(stdout))
    }

    /// Starts the binary with `args` under a limit of `open_files` open
    /// files.
    pub(crate) fn spawn_limited<S: AsRef<OsStr>>(
        open_files: u32,
        args: impl IntoIterator<Item = S>,
    ) -> Self {
        let script = format!("ulimit -n {open_files} && exec \"$0\" \"$@\"");
        let mut command = Command::new("sh");
        command.args(["-c", &script, BIN]).args(args);
        let (child, stdout) = start(command, Stdio::null());
        Self::with(child, Stream::new(stdout))
    }

    /// Starts the binary with `args` and the read end of its stdout closed,
    /// so writing data fails.
    pub(crate) fn spawn_stdout_closed<S: AsRef<OsStr>>(args: impl IntoIterator<Item = S>) -> Self {
        let (child, stdout) = start(binary(args), Stdio::null());
        drop(stdout);
        Self::with(child, Stream::ended())
    }

    fn with(mut child: Child, stdout: Stream) -> Self {
        let stderr = Stream::new(child.stderr.take().expect("stderr is piped"));
        Self {
            child,
            stdout,
            stderr,
        }
    }

    /// Returns the child's process id.
    pub(crate) fn id(&self) -> u32 {
        self.child.id()
    }

    /// Waits for the child to exit, panicking after [`TIMEOUT`].
    pub(crate) fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll child") {
                return status;
            }
            assert!(Instant::now() < deadline, "child still running");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Returns the number the child's next descriptor would get: the lowest
    /// one not open. A limit on open files at this number makes the next
    /// open fail, even when descriptors it inherited leave gaps below them.
    #[cfg(target_os = "linux")]
    pub(crate) fn next_descriptor(&self) -> usize {
        let open: std::collections::HashSet<usize> =
            std::fs::read_dir(format!("/proc/{}/fd", self.id()))
                .expect("list the child's descriptors")
                .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
                .collect();
        // Of len + 1 numbers, at least one is not open.
        (0..=open.len()).find(|fd| !open.contains(fd)).unwrap()
    }

    /// Changes the child's soft limit on open files while it runs.
    #[cfg(target_os = "linux")]
    pub(crate) fn limit_open_files(&self, limit: usize) {
        let set = Command::new("prlimit")
            .args(["--pid", &self.id().to_string()])
            .arg(format!("--nofile={limit}:"))
            .status()
            .expect("run prlimit");
        assert!(set.success());
    }

    /// Sends the child the signal `name`, as in `kill -<name>`.
    pub(crate) fn signal(&self, name: &str) {
        let sent = Command::new("kill")
            .args([format!("-{name}"), self.id().to_string()])
            .status()
            .expect("run kill");
        assert!(sent.success());
    }

    /// Kills the child and waits for it, which ends both of its pipes.
    pub(crate) fn wait_killed(&mut self) -> ExitStatus {
        self.child.kill().expect("kill child");
        self.wait()
    }

    /// Reads both pipes to their end and waits for the exit status.
    pub(crate) fn finish(mut self) -> Output {
        let stdout = self.stdout.read_to_end();
        let stderr = self.stderr.read_to_end();
        Output {
            status: self.wait(),
            stdout,
            stderr,
        }
    }

    /// Reads the `listening on` status line and returns the bound address.
    pub(crate) fn bound_addr(&mut self) -> SocketAddr {
        let line = self.stderr.text_line();
        line.strip_prefix("info: listening on ")
            .and_then(|addr| addr.parse().ok())
            .unwrap_or_else(|| panic!("unexpected status line: {line}"))
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The binary under test with `args`.
fn binary<S: AsRef<OsStr>>(args: impl IntoIterator<Item = S>) -> Command {
    let mut command = Command::new(BIN);
    command.args(args);
    command
}

/// Spawns `command` with its output piped and `stdin` to read.
fn start(mut command: Command, stdin: Stdio) -> (Child, ChildStdout) {
    let mut child = command
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn udepe");
    let stdout = child.stdout.take().expect("stdout is piped");
    (child, stdout)
}

/// Everything a finished run produced.
pub(crate) struct Output {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

impl Output {
    /// Returns stderr as text, which it must be.
    pub(crate) fn stderr_text(&self) -> String {
        String::from_utf8(self.stderr.clone()).expect("stderr is UTF-8")
    }
}

/// Runs the binary with `args` to completion.
pub(crate) fn run<S: AsRef<OsStr>>(args: impl IntoIterator<Item = S>) -> Output {
    Proc::spawn(args).finish()
}

/// Runs the binary with `args` to completion, with `input` as its standard
/// input.
pub(crate) fn run_with_input<S: AsRef<OsStr>>(
    args: impl IntoIterator<Item = S>,
    input: &[u8],
) -> Output {
    let (mut child, stdout) = start(binary(args), Stdio::piped());
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let proc = Proc::with(child, Stream::new(stdout));
    // The child may exit without reading everything.
    let _ = stdin.write_all(input);
    drop(stdin);
    proc.finish()
}

/// Binds a UDP socket whose receives time out after [`TIMEOUT`].
pub(crate) fn udp(addr: impl ToSocketAddrs) -> UdpSocket {
    let sock = UdpSocket::bind(addr).expect("bind test socket");
    sock.set_read_timeout(Some(TIMEOUT)).expect("set timeout");
    sock
}

/// Receives one datagram, panicking if none arrives in time.
pub(crate) fn recv(sock: &UdpSocket) -> (Vec<u8>, SocketAddr) {
    let mut buf = vec![0; 65_536];
    let (n, from) = sock.recv_from(&mut buf).expect("receive datagram");
    buf.truncate(n);
    (buf, from)
}

/// Asserts that nothing is queued on `sock` right now.
pub(crate) fn assert_empty(sock: &UdpSocket) {
    sock.set_nonblocking(true).expect("set nonblocking");
    let res = sock.recv_from(&mut [0; 64]);
    sock.set_nonblocking(false).expect("set blocking");
    match res {
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
        other => panic!("unexpected datagram: {other:?}"),
    }
}

/// Returns the value of `name` in a stats line, which must have it.
pub(crate) fn stat(line: &str, name: &str) -> u64 {
    line.strip_prefix("stats: ")
        .into_iter()
        .flat_map(|fields| fields.split(' '))
        .filter_map(|field| field.split_once('='))
        .find(|(field, _)| *field == name)
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or_else(|| panic!("no {name} in {line:?}"))
}

/// Returns `<from>: <payload>` as the bytes of one stdout line.
pub(crate) fn data_line(from: SocketAddr, payload: &[u8]) -> Vec<u8> {
    [format!("{from}: ").as_bytes(), payload].concat()
}
