//! Command-line parsing for `udepe-load`. Parsing is pure; the target host
//! is resolved later by the caller, since that needs I/O.

use std::fmt;
use std::time::Duration;

use crate::HEADER_LEN;

macro_rules! load_usage {
    ($command:literal, $host:literal) => {
        concat!(
            "usage: ",
            $command,
            " <",
            $host,
            "> <port> --rate <pps> [--clients <n>] [--size <bytes>]\n",
            "    [--duration <s>] [--churn <s>] [--no-replies]\n",
            "    Send <pps> datagrams per second in total, round-robin over <n> client\n",
            "    sockets (default 1), each <bytes> long (default 64, at least 24), for\n",
            "    <s> seconds (default 10), then print one report line on stdout.\n",
            "    --churn <s>   replace each client's socket every <s> seconds\n",
            "    --no-replies  expect nothing back\n",
        )
    };
}

/// Usage text for the legacy load executable.
pub const USAGE: &str = load_usage!("udepe-load", "address");

pub(crate) const BENCH_USAGE: &str = load_usage!("udepe-bench load", "host");

/// Largest UDP payload over IPv4.
const MAX_SIZE: usize = 65_507;

/// A parsed `udepe-load` command line.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Target host name or IP literal.
    pub host: String,
    /// Target port.
    pub port: u16,
    /// Datagrams per second over all clients; never 0.
    pub rate: u64,
    /// Number of client sockets; never 0.
    pub clients: u32,
    /// Payload length in bytes, `HEADER_LEN..=65507`.
    pub size: usize,
    /// How long to send for; never zero.
    pub duration: Duration,
    /// How often each client's socket is replaced, if at all.
    pub churn: Option<Duration>,
    /// Whether replies are expected.
    pub replies: bool,
}

/// Why arguments could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// Parses the arguments after the program name. Options may come in any
/// order after the two positionals; each may be given once.
///
/// # Errors
///
/// Fails on a missing, unknown, repeated or out-of-range argument.
pub fn parse(args: &[&str]) -> Result<Config, Error> {
    let [host, port, rest @ ..] = args else {
        return Err(Error("expected <address> <port>".into()));
    };
    let port = match port.parse::<u16>() {
        Ok(n) if n != 0 && !port.starts_with('+') => n,
        _ => return Err(Error(format!("invalid port: {port}"))),
    };

    let mut rate = None;
    let mut clients = None;
    let mut size = None;
    let mut duration = None;
    let mut churn = None;
    let mut no_replies = false;
    let mut rest = rest.iter();
    while let Some(&option) = rest.next() {
        if option == "--no-replies" {
            if no_replies {
                return Err(Error("--no-replies given twice".into()));
            }
            no_replies = true;
            continue;
        }
        let slot = match option {
            "--rate" => &mut rate,
            "--clients" => &mut clients,
            "--size" => &mut size,
            "--duration" => &mut duration,
            "--churn" => &mut churn,
            _ => return Err(Error(format!("unknown argument: {option}"))),
        };
        if slot.is_some() {
            return Err(Error(format!("{option} given twice")));
        }
        let Some(&value) = rest.next() else {
            return Err(Error(format!("{option} needs a value")));
        };
        *slot = Some((option, value));
    }

    let Some(rate) = rate else {
        return Err(Error("--rate is required".into()));
    };
    let size = size.map_or(Ok(64), number)?;
    if !(HEADER_LEN..=MAX_SIZE).contains(&size) {
        return Err(Error(format!(
            "--size must be {HEADER_LEN} to {MAX_SIZE}: {size}"
        )));
    }
    Ok(Config {
        host: (*host).to_owned(),
        port,
        rate: positive(rate)?,
        clients: clients.map_or(Ok(1), positive)?,
        size,
        duration: duration.map_or(Ok(Duration::from_secs(10)), seconds)?,
        churn: churn.map(seconds).transpose()?,
        replies: !no_replies,
    })
}

/// Parses a decimal integer, rejecting signs.
fn number<T: std::str::FromStr>((option, value): (&str, &str)) -> Result<T, Error> {
    value
        .parse()
        .ok()
        .filter(|_| !value.starts_with('+'))
        .ok_or_else(|| Error(format!("invalid {option}: {value}")))
}

/// Parses a decimal integer greater than zero.
fn positive<T: std::str::FromStr + Default + PartialEq>(arg: (&str, &str)) -> Result<T, Error> {
    let n: T = number(arg)?;
    if n == T::default() {
        return Err(Error(format!("{} must be positive", arg.0)));
    }
    Ok(n)
}

/// Parses a positive, finite number of seconds, possibly fractional.
fn seconds((option, value): (&str, &str)) -> Result<Duration, Error> {
    value
        .parse::<f64>()
        .ok()
        .filter(|s| s.is_finite() && *s > 0.0)
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| Error(format!("invalid {option}: {value}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_defaults() {
        let config = parse(&["127.0.0.1", "9000", "--rate", "100"]).unwrap();
        assert_eq!(
            config,
            Config {
                host: "127.0.0.1".into(),
                port: 9000,
                rate: 100,
                clients: 1,
                size: 64,
                duration: Duration::from_secs(10),
                churn: None,
                replies: true,
            }
        );
    }

    #[test]
    fn accepts_options_in_any_order() {
        let config = parse(&[
            "localhost",
            "1",
            "--no-replies",
            "--duration",
            "2.5",
            "--size",
            "24",
            "--churn",
            "0.5",
            "--clients",
            "7",
            "--rate",
            "20000",
        ])
        .unwrap();
        assert_eq!(config.rate, 20_000);
        assert_eq!(config.clients, 7);
        assert_eq!(config.size, 24);
        assert_eq!(config.duration, Duration::from_millis(2500));
        assert_eq!(config.churn, Some(Duration::from_millis(500)));
        assert!(!config.replies);
    }

    #[test]
    fn rejects_bad_arguments() {
        let bad: &[&[&str]] = &[
            &[],
            &["127.0.0.1"],
            &["127.0.0.1", "9000"],
            &["127.0.0.1", "0", "--rate", "1"],
            &["127.0.0.1", "+80", "--rate", "1"],
            &["127.0.0.1", "65536", "--rate", "1"],
            &["127.0.0.1", "9000", "--rate"],
            &["127.0.0.1", "9000", "--rate", "0"],
            &["127.0.0.1", "9000", "--rate", "-1"],
            &["127.0.0.1", "9000", "--rate", "1.5"],
            &["127.0.0.1", "9000", "--rate", "1", "--rate", "2"],
            &["127.0.0.1", "9000", "--rate", "1", "--clients", "0"],
            &["127.0.0.1", "9000", "--rate", "1", "--size", "23"],
            &["127.0.0.1", "9000", "--rate", "1", "--size", "65508"],
            &["127.0.0.1", "9000", "--rate", "1", "--duration", "0"],
            &["127.0.0.1", "9000", "--rate", "1", "--duration", "inf"],
            &["127.0.0.1", "9000", "--rate", "1", "--duration", "NaN"],
            &["127.0.0.1", "9000", "--rate", "1", "--churn", "-1"],
            &[
                "127.0.0.1",
                "9000",
                "--rate",
                "1",
                "--no-replies",
                "--no-replies",
            ],
            &["127.0.0.1", "9000", "--rate", "1", "--verbose"],
            &["127.0.0.1", "9000", "extra", "--rate", "1"],
        ];
        for args in bad {
            assert!(parse(args).is_err(), "accepted {args:?}");
        }
    }
}
