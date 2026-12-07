//! Where status lines go: a bounded queue drained to a sink by a writer
//! thread. Handing a line over never waits, so a reader of the sink that
//! falls behind cannot hold up the thread that reports; lines that find the
//! queue full are discarded and counted.

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

use log::{Log, Metadata, Record};

/// Lines the queue holds before new ones are discarded.
pub const CAPACITY: usize = 1024;

/// The sending side of the queue. As a logger it writes each record as
/// `<level>: <message>`.
#[derive(Debug)]
pub struct Diagnostics {
    queue: SyncSender<Message>,
    discarded: Arc<AtomicU64>,
}

enum Message {
    Line(String),
    /// Flush the sink, then answer.
    Flush(SyncSender<()>),
}

impl Diagnostics {
    /// Starts the thread that writes to `sink`.
    ///
    /// # Errors
    ///
    /// Fails if the thread cannot be started.
    pub fn start(mut sink: impl Write + Send + 'static) -> io::Result<Self> {
        let (queue, lines) = mpsc::sync_channel(CAPACITY);
        let discarded = Arc::new(AtomicU64::new(0));
        let unwritten = Arc::clone(&discarded);
        thread::Builder::new()
            .name("diagnostics".into())
            .spawn(move || {
                for message in lines {
                    // Reporting must never take the program down, e.g. on a
                    // closed pipe.
                    match message {
                        Message::Line(line) => {
                            if sink.write_all(line.as_bytes()).is_err() {
                                unwritten.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Message::Flush(done) => {
                            let _ = sink.flush();
                            let _ = done.try_send(());
                        }
                    }
                }
            })?;
        Ok(Self { queue, discarded })
    }

    /// Queues `line`, which ends with its line break, or discards it if the
    /// queue is full. A line the sink then fails to take is discarded too.
    pub fn line(&self, line: String) {
        if self.queue.try_send(Message::Line(line)).is_err() {
            self.discarded.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Returns how many lines have been discarded so far.
    #[must_use]
    pub fn discarded(&self) -> u64 {
        self.discarded.load(Ordering::Relaxed)
    }

    /// Waits until everything queued so far has reached the sink, for at
    /// most `limit`. Returns whether it has.
    #[expect(
        clippy::must_use_candidate,
        reason = "a caller about to exit waits and goes on either way"
    )]
    pub fn drain(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let (done, written) = mpsc::sync_channel(1);
        let mut message = Message::Flush(done);
        loop {
            match self.queue.try_send(message) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(unsent)) => message = unsent,
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        written
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
    }
}

impl Log for Diagnostics {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record) {
        if self.enabled(record.metadata()) {
            let level = record.level().as_str().to_ascii_lowercase();
            self.line(format!("{level}: {}\n", record.args()));
        }
    }

    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Condvar, Mutex};

    use super::*;

    /// A sink whose writes wait until it is opened.
    #[derive(Clone, Default)]
    struct Gated {
        open: Arc<(Mutex<bool>, Condvar)>,
        written: Arc<Mutex<Vec<u8>>>,
    }

    impl Gated {
        fn open(&self) {
            *self.open.0.lock().unwrap() = true;
            self.open.1.notify_all();
        }
    }

    impl Write for Gated {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let (open, changed) = &*self.open;
            drop(changed.wait_while(open.lock().unwrap(), |open| !*open));
            self.written.lock().unwrap().extend(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn lines_reach_the_sink_in_order() {
        let sink = Gated::default();
        sink.open();
        let diagnostics = Diagnostics::start(sink.clone()).unwrap();
        diagnostics.line("one\n".into());
        diagnostics.line("two\n".into());
        assert!(diagnostics.drain(Duration::from_secs(5)));
        assert_eq!(*sink.written.lock().unwrap(), b"one\ntwo\n");
        assert_eq!(diagnostics.discarded(), 0);
    }

    #[test]
    fn a_stalled_sink_costs_lines_not_time() {
        let sink = Gated::default();
        let diagnostics = Diagnostics::start(sink.clone()).unwrap();

        // The writer may hold one line while the queue holds its capacity.
        let start = Instant::now();
        for i in 0..CAPACITY + 10 {
            diagnostics.line(format!("{i}\n"));
        }
        assert!(start.elapsed() < Duration::from_secs(1));
        let discarded = diagnostics.discarded();
        assert!((9..=10).contains(&discarded), "{discarded}");
        assert!(!diagnostics.drain(Duration::from_millis(20)));

        sink.open();
        assert!(diagnostics.drain(Duration::from_secs(5)));
        let written = sink.written.lock().unwrap();
        let kept = CAPACITY + 10 - usize::try_from(discarded).unwrap();
        let written = str::from_utf8(&written).unwrap();
        assert_eq!(written.lines().count(), kept);
        assert!(written.starts_with("0\n1\n2\n"));
    }
}
