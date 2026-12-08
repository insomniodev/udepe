//! The local relay trial, without I/O: the settings it is started from,
//! the command line of each program it runs, how those programs say they
//! are ready, and what their counters mean together.

use std::net::SocketAddr;

/// The address every program of the trial binds or sends to.
pub(crate) const LOOPBACK: &str = "127.0.0.1";

/// One of the programs of the trial, in the order they start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// `udepe-bench echo`: the upstream, which answers every datagram.
    Echo,
    /// `udepe listen --forward`: the relay under trial.
    Relay,
    /// `udepe-bench load`: the clients, which send and measure.
    Load,
}

impl Role {
    /// Every program, in the order they start.
    pub(crate) const ALL: [Self; 3] = [Self::Echo, Self::Relay, Self::Load];

    /// Its position in [`Role::ALL`].
    pub(crate) fn index(self) -> usize {
        self as usize
    }

    /// The name the screen gives it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Echo => "echo",
            Self::Relay => "relay",
            Self::Load => "load",
        }
    }

    /// The executable that implements it.
    pub(crate) fn binary(self) -> &'static str {
        match self {
            Self::Relay => "udepe",
            Self::Echo | Self::Load => "udepe-bench",
        }
    }
}

/// The arguments of `udepe-bench echo`: a free port on loopback.
pub(crate) fn echo_args() -> Vec<String> {
    strings(&["echo", "0", "--bind", LOOPBACK])
}

/// The arguments of the relay: a free port on loopback, forwarding to
/// `upstream`, with counters every second and no datagrams on stdout.
pub(crate) fn relay_args(upstream: SocketAddr) -> Vec<String> {
    let (host, port) = (upstream.ip().to_string(), upstream.port().to_string());
    let mut args = strings(&["listen", "0", "--bind", LOOPBACK, "--forward"]);
    args.extend([host, port]);
    args.extend(strings(&[
        "--output",
        "none",
        "--log-level",
        "info",
        "--stats-interval",
        "1",
    ]));
    args
}

/// The arguments of `udepe-bench load` against `target`.
pub(crate) fn load_args(target: SocketAddr, trial: &Trial) -> Vec<String> {
    vec![
        "load".to_owned(),
        target.ip().to_string(),
        target.port().to_string(),
        "--rate".to_owned(),
        trial.rate.to_string(),
        "--clients".to_owned(),
        trial.clients.to_string(),
        "--duration".to_owned(),
        trial.duration.to_string(),
    ]
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|&arg| arg.to_owned()).collect()
}

/// The address in a `listening on <address>` line, which echo writes bare
/// and the relay at level info, once its socket is bound.
pub(crate) fn listening(line: &str) -> Option<SocketAddr> {
    let line = line.strip_prefix("info: ").unwrap_or(line);
    line.strip_prefix("listening on ")?.trim().parse().ok()
}

/// One setting of the trial, edited as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Field {
    /// What the screen calls it.
    pub(crate) label: &'static str,
    /// What was typed.
    pub(crate) value: String,
    /// What the value counts, shown after it.
    pub(crate) unit: &'static str,
}

impl Field {
    fn new(label: &'static str, value: &str, unit: &'static str) -> Self {
        let value = value.to_owned();
        Self { label, value, unit }
    }

    /// Adds `c` to the value, unless it is a control character.
    pub(crate) fn push(&mut self, c: char) {
        if !c.is_control() {
            self.value.push(c);
        }
    }

    /// Removes the last character of the value.
    pub(crate) fn pop(&mut self) {
        self.value.pop();
    }

    /// Empties the value.
    pub(crate) fn clear(&mut self) {
        self.value.clear();
    }
}

/// The settings of the trial as typed: rate, clients and duration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Settings {
    /// The fields, in the order they are shown.
    pub(crate) fields: [Field; 3],
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fields: [
                Field::new("rate", "1000", "datagrams/s"),
                Field::new("clients", "4", "sockets"),
                Field::new("duration", "10", "s"),
            ],
        }
    }
}

/// The settings of a trial that can run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Trial {
    /// Datagrams per second over all clients.
    pub(crate) rate: u64,
    /// Client sockets.
    pub(crate) clients: u32,
    /// Seconds of sending.
    pub(crate) duration: f64,
}

impl Settings {
    /// The trial these settings describe.
    ///
    /// # Errors
    ///
    /// Names the first setting that is not a number above zero.
    pub(crate) fn trial(&self) -> Result<Trial, String> {
        let [rate, clients, duration] = &self.fields;
        let invalid = |field: &Field| {
            let what = if field.label == "duration" {
                "a number of seconds above 0"
            } else {
                "a whole number above 0"
            };
            format!("{} must be {what}", field.label)
        };
        let whole = |field: &Field| -> Result<u64, String> {
            let value = field.value.trim();
            match value.parse::<u64>() {
                Ok(n) if n > 0 && !value.starts_with('+') => Ok(n),
                _ => Err(invalid(field)),
            }
        };
        let rate = whole(rate)?;
        let clients = u32::try_from(whole(clients)?).map_err(|_| invalid(clients))?;
        let seconds = duration.value.trim().parse::<f64>().ok();
        let duration = seconds
            .filter(|s| s.is_finite() && *s > 0.0)
            .ok_or_else(|| invalid(duration))?;
        Ok(Trial {
            rate,
            clients,
            duration,
        })
    }
}

/// Splits a line that is `name=value` pairs only; `None` for any other.
pub(crate) fn pairs(line: &str) -> Option<Vec<(&str, &str)>> {
    fn pair(token: &str) -> Option<(&str, &str)> {
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
        let (name, value) = token.split_once('=')?;
        let named = !name.is_empty() && name.bytes().all(plain);
        (named && !value.is_empty()).then_some((name, value))
    }
    line.split_whitespace().map(pair).collect()
}

/// The counters that count something that went wrong, from the relay's
/// stats line and the load's report.
const ERRORS: &[&str] = &[
    "send_errors",
    "misrouted",
    "corrupt",
    "forward_dropped",
    "forward_refused",
    "forward_unreachable",
    "forward_oversized",
    "forward_other",
    "return_dropped",
    "return_refused",
    "return_unreachable",
    "return_oversized",
    "return_other",
    "upstream_refusals",
    "receive_errors",
    "sessions_failed",
    "sessions_refused",
    "sessions_limited",
    "denied_datagrams",
];

/// What a trial measured so far, from the relay's last stats line and the
/// load's report. A value is `None` until the line that has it arrived.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    /// Datagrams the load sent.
    pub(crate) sent: Option<u64>,
    /// Datagrams the relay took from the clients.
    pub(crate) relay_in: Option<u64>,
    /// Datagrams the relay sent to echo.
    pub(crate) forwarded: Option<u64>,
    /// Datagrams the relay took from echo.
    pub(crate) replies: Option<u64>,
    /// Datagrams the relay sent back to the clients.
    pub(crate) returned: Option<u64>,
    /// Replies the load received.
    pub(crate) received: Option<u64>,
    /// Sends without a reply.
    pub(crate) lost: Option<u64>,
    /// Latency percentiles and maximum, in microseconds.
    pub(crate) p50_us: Option<u64>,
    pub(crate) p99_us: Option<u64>,
    pub(crate) max_us: Option<u64>,
    /// Sessions open, and the most open at once.
    pub(crate) sessions: Option<u64>,
    pub(crate) sessions_peak: Option<u64>,
    /// The error counters that are not zero, by name.
    pub(crate) errors: Vec<(String, u64)>,
}

impl Summary {
    /// Reads the relay's stats line (with or without its `stats:` prefix)
    /// and the load's report line, either of which may not exist yet.
    pub(crate) fn new(stats: Option<&str>, report: Option<&str>) -> Self {
        fn parse(line: Option<&str>) -> Vec<(&str, &str)> {
            let line = line.map(|line| line.strip_prefix("stats:").unwrap_or(line));
            line.and_then(pairs).unwrap_or_default()
        }
        let (stats, report) = (parse(stats), parse(report));
        let number = |pairs: &[(&str, &str)], name: &str| {
            let value = pairs.iter().find(|pair| pair.0 == name)?.1;
            value.parse::<u64>().ok()
        };
        let errors = ERRORS.iter().filter_map(|&name| {
            let count = number(&stats, name).or_else(|| number(&report, name))?;
            (count > 0).then(|| (name.to_owned(), count))
        });
        Self {
            sent: number(&report, "sent"),
            relay_in: number(&stats, "client_datagrams"),
            forwarded: number(&stats, "forwarded_datagrams"),
            replies: number(&stats, "reply_datagrams"),
            returned: number(&stats, "returned_datagrams"),
            received: number(&report, "received"),
            lost: number(&report, "lost"),
            p50_us: number(&report, "p50_us"),
            p99_us: number(&report, "p99_us"),
            max_us: number(&report, "max_us"),
            sessions: number(&stats, "sessions"),
            sessions_peak: number(&stats, "sessions_peak"),
            errors: errors.collect(),
        }
    }

    /// The share of sends that had no reply, as a percentage with two
    /// decimals, once the load has reported.
    pub(crate) fn loss(&self) -> Option<String> {
        let (lost, sent) = (self.lost?, self.sent?);
        if sent == 0 {
            return Some("–".to_owned());
        }
        let hundredths = u128::from(lost) * 10_000 / u128::from(sent);
        Some(format!("{}.{:02}%", hundredths / 100, hundredths % 100))
    }

    /// The sum of the error counters.
    pub(crate) fn error_count(&self) -> u64 {
        self.errors
            .iter()
            .fold(0, |sum, (_, count)| sum.saturating_add(*count))
    }
}

/// A latency in microseconds, as µs below a millisecond and as ms above.
pub(crate) fn latency(us: u64) -> String {
    if us < 1000 {
        format!("{us} µs")
    } else {
        format!("{}.{} ms", us / 1000, us % 1000 / 100)
    }
}

/// Returns a command line as a shell would take it, for display.
pub(crate) fn command_line(binary: &str, args: &[String]) -> String {
    let mut line = binary.to_owned();
    for arg in args {
        line.push(' ');
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:,=+@%".contains(c);
        if !arg.is_empty() && arg.chars().all(plain) {
            line.push_str(arg);
        } else {
            line.push('\'');
            line.push_str(&arg.replace('\'', "'\\''"));
            line.push('\'');
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    fn set(settings: &mut Settings, label: &str, value: &str) {
        let field = settings.fields.iter_mut().find(|f| f.label == label);
        value.clone_into(&mut field.unwrap().value);
    }

    #[test]
    fn the_trial_is_echo_then_relay_then_load_on_loopback() {
        let line = |role: Role, args: Vec<String>| command_line(role.binary(), &args);
        assert_eq!(
            line(Role::Echo, echo_args()),
            "udepe-bench echo 0 --bind 127.0.0.1"
        );
        assert_eq!(
            line(Role::Relay, relay_args(addr("127.0.0.1:40001"))),
            "udepe listen 0 --bind 127.0.0.1 --forward 127.0.0.1 40001 --output none \
             --log-level info --stats-interval 1"
        );
        let trial = Settings::default().trial().unwrap();
        assert_eq!(
            line(Role::Load, load_args(addr("127.0.0.1:40002"), &trial)),
            "udepe-bench load 127.0.0.1 40002 --rate 1000 --clients 4 --duration 10"
        );
        let ipv6 = relay_args(addr("[::1]:7"));
        assert_eq!(ipv6[5..7], ["::1", "7"]);
    }

    #[test]
    fn readiness_is_the_bound_address() {
        assert_eq!(
            listening("listening on 127.0.0.1:40001"),
            Some(addr("127.0.0.1:40001"))
        );
        assert_eq!(
            listening("info: listening on [::1]:9"),
            Some(addr("[::1]:9"))
        );
        for line in [
            "info: forwarding to 127.0.0.1:1",
            "warn: listening on 127.0.0.1:1",
            "listening on somewhere",
            "",
        ] {
            assert_eq!(listening(line), None, "{line}");
        }
    }

    #[test]
    fn settings_must_be_numbers_above_zero() {
        let mut settings = Settings::default();
        set(&mut settings, "duration", " 2.5 ");
        let trial = settings.trial().unwrap();
        assert_eq!((trial.rate, trial.clients, trial.duration), (1000, 4, 2.5));
        assert_eq!(load_args(addr("127.0.0.1:1"), &trial)[8], "2.5");
        for (label, value, problem) in [
            ("rate", "", "rate must be a whole number above 0"),
            ("rate", "0", "rate must be a whole number above 0"),
            ("rate", "+5", "rate must be a whole number above 0"),
            ("clients", "1.5", "clients must be a whole number above 0"),
            (
                "clients",
                "4294967296",
                "clients must be a whole number above 0",
            ),
            (
                "duration",
                "0",
                "duration must be a number of seconds above 0",
            ),
            (
                "duration",
                "inf",
                "duration must be a number of seconds above 0",
            ),
            (
                "duration",
                "x",
                "duration must be a number of seconds above 0",
            ),
        ] {
            let mut settings = Settings::default();
            set(&mut settings, label, value);
            assert_eq!(settings.trial(), Err(problem.to_owned()), "{label}={value}");
        }
    }

    #[test]
    fn fields_take_text_without_control_characters() {
        let mut field = Field::new("rate", "10", "");
        field.push('0');
        field.push('\n');
        assert_eq!(field.value, "100");
        field.pop();
        assert_eq!(field.value, "10");
        field.clear();
        assert_eq!(field.value, "");
    }

    #[test]
    fn the_summary_puts_both_programs_together() {
        let stats = "stats: client_datagrams=1000 client_bytes=64000 forwarded_datagrams=998 \
                     forward_dropped=2 reply_datagrams=997 returned_datagrams=996 \
                     return_dropped=0 receive_errors=0 sessions=4 sessions_peak=4";
        let report = "offered_pps=100 sent=1000 send_errors=0 received=996 lost=4 \
                      misrouted=1 corrupt=0 p50_us=80 p90_us=100 p99_us=1250 max_us=4000";
        let summary = Summary::new(Some(stats), Some(report));
        assert_eq!(
            summary,
            Summary {
                sent: Some(1000),
                relay_in: Some(1000),
                forwarded: Some(998),
                replies: Some(997),
                returned: Some(996),
                received: Some(996),
                lost: Some(4),
                p50_us: Some(80),
                p99_us: Some(1250),
                max_us: Some(4000),
                sessions: Some(4),
                sessions_peak: Some(4),
                errors: vec![("misrouted".into(), 1), ("forward_dropped".into(), 2)],
            }
        );
        assert_eq!(summary.loss().as_deref(), Some("0.40%"));
        assert_eq!(summary.error_count(), 3);

        let before = Summary::new(Some(stats.strip_prefix("stats:").unwrap()), None);
        assert_eq!(
            (before.relay_in, before.sent, before.loss()),
            (Some(1000), None, None)
        );
        assert_eq!(Summary::new(None, Some("not a report")), Summary::default());
        let nothing_sent = Summary::new(None, Some("sent=0 lost=0"));
        assert_eq!(nothing_sent.loss().as_deref(), Some("–"));
        let all_lost = Summary::new(None, Some("sent=3 lost=3"));
        assert_eq!(all_lost.loss().as_deref(), Some("100.00%"));
    }

    #[test]
    fn latencies_read_in_their_unit() {
        assert_eq!(latency(0), "0 µs");
        assert_eq!(latency(999), "999 µs");
        assert_eq!(latency(1000), "1.0 ms");
        assert_eq!(latency(12_345), "12.3 ms");
    }

    #[test]
    fn only_lines_of_pairs_are_counters() {
        assert_eq!(
            pairs(" a=1 b_2=x=y"),
            Some(vec![("a", "1"), ("b_2", "x=y")])
        );
        assert_eq!(pairs(""), Some(vec![]));
        for line in ["a=1 b", "a= b=1", "=1", "A=1", "127.0.0.1:9: a=1"] {
            assert_eq!(pairs(line), None, "{line}");
        }
    }

    #[test]
    fn command_lines_quote_what_a_shell_would_split() {
        let args = ["send", "::1", "9", "it's here", ""].map(str::to_owned);
        assert_eq!(
            command_line("udepe", &args),
            r"udepe send ::1 9 'it'\''s here' ''"
        );
    }
}
