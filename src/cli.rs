//! Command-line parsing. Parsing is pure and borrows from the arguments;
//! host names are resolved later by the caller, since that needs I/O.

use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use log::LevelFilter;

#[cfg(feature = "forward")]
use udepe_relay::Prefix;

#[cfg(feature = "forward")]
use crate::listen::RelaySettings;
use crate::listen::Settings;
use crate::output::Format;

/// The part of [`LISTEN_USAGE`] that only exists with the `forward` feature.
#[cfg(feature = "forward")]
macro_rules! forward_usage {
    () => {
        "  --forward <host> <port>
      Also relay each datagram to another listener and route its replies
      back to the sender.
"
    };
}
#[cfg(not(feature = "forward"))]
macro_rules! forward_usage {
    () => {
        ""
    };
}
/// The options of [`LISTEN_USAGE`] that only apply to a relay.
#[cfg(feature = "forward")]
macro_rules! relay_usage {
    () => {
        "options of listen with --forward:
  --max-sessions <count>
      Senders relayed at once (default 4096, or fewer where the host's
      limits on open files or local ports require). Datagrams of further
      senders are dropped.
  --allow <network>[,<network>...]
      Relay only for senders in these networks, each an address or
      <address>/<prefix length>. Datagrams of other senders are dropped.
  --source-sessions <count>
      Senders relayed at once from one source: one IPv4 address or one
      IPv6 /64. Datagrams of further senders from it are dropped.
  --source-open-rate <count>
      New senders accepted from one source per second.
  --idle-timeout <seconds>
      Forget a sender after this long without a datagram from it
      (default 60).
  --unanswered-timeout <seconds>
      The same for a sender that has had no reply yet (default 10).
  --send-buffer <bytes>
      Ask the kernel for a send buffer of this size on the listening
      socket, which replies leave from.
  --no-offload
      Send each datagram with a system call of its own.
"
    };
}
#[cfg(not(feature = "forward"))]
macro_rules! relay_usage {
    () => {
        ""
    };
}

/// Top-level usage for the executable.
pub const USAGE: &str = "\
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

/// Usage for the send command.
pub const SEND_USAGE: &str = "\
usage: udepe send <host> <port> [message]
    Send one datagram. Omit the message to read the payload from standard input.
";

/// Usage for the listen command, including options supported by this build.
pub const LISTEN_USAGE: &str = concat!(
    "\
usage: udepe listen <port> [--bind <address>] [options]
    Print received datagrams. Port 0 picks a free port.
options:
  --bind <address>
      Local address to listen on (default ::, or 0.0.0.0 with --ipv4).
",
    forward_usage!(),
    "  --output text|escaped|none
      Print payloads as they are (default), with line breaks and
      non-printable bytes escaped, or not at all.
  --log-level error|warn|info|debug
      What is reported on stderr (default info).
  --ipv4, --ipv6
      Resolve names to addresses of this family only. With --ipv4 the
      address defaults to 0.0.0.0.
  --stats-interval <seconds>
      Write a line of counters to stderr this often.
  --recv-buffer <bytes>
      Ask the kernel for a receive buffer of this size on the listening
      socket. It may grant another size, which is reported.
",
    relay_usage!(),
);

/// Help for a recognized command, or the command list otherwise.
#[must_use]
pub fn usage(command: Option<&str>) -> &'static str {
    match command {
        Some("send") => SEND_USAGE,
        Some("listen") => LISTEN_USAGE,
        _ => USAGE,
    }
}

/// What `--version` prints: the package version and the commit of the build.
pub const VERSION: &str = concat!(
    "udepe ",
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("UDEPE_COMMIT"),
    ")\n"
);

/// The level reported unless `--log-level` says otherwise.
pub const DEFAULT_LOG_LEVEL: LevelFilter = LevelFilter::Info;

/// A parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command<'a> {
    /// Print usage.
    Help(&'static str),
    /// Print the version.
    Version,
    /// Send one datagram to `dest`.
    Send {
        /// Where to send.
        dest: Endpoint<'a>,
        /// Datagram payload; `None` to read it from standard input.
        message: Option<&'a str>,
    },
    /// Receive datagrams.
    Listen(Listen<'a>),
}

/// An address family to resolve names in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// IPv4.
    V4,
    /// IPv6.
    V6,
}

impl Family {
    /// Returns whether `addr` is of this family.
    #[must_use]
    pub fn includes(self, addr: &SocketAddr) -> bool {
        match self {
            Self::V4 => addr.is_ipv4(),
            Self::V6 => addr.is_ipv6(),
        }
    }
}

impl fmt::Display for Family {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::V4 => "IPv4",
            Self::V6 => "IPv6",
        })
    }
}

/// The arguments of `listen`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listen<'a> {
    /// Address to bind.
    pub local: Endpoint<'a>,
    /// The only family names are resolved in, if one was chosen.
    pub family: Option<Family>,
    /// The least severe level that is reported.
    pub log_level: LevelFilter,
    /// What to do with what arrives.
    pub settings: Settings,
    /// Where and how to relay what arrives, if anywhere.
    #[cfg(feature = "forward")]
    pub relay: Option<Relay<'a>>,
}

/// The arguments of `listen` that describe its relay.
#[cfg(feature = "forward")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relay<'a> {
    /// Where received datagrams go.
    pub upstream: Endpoint<'a>,
    /// The options given.
    pub settings: RelaySettings,
}

/// An unresolved host and a validated port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint<'a> {
    /// Host name or IP literal.
    pub host: &'a str,
    /// Port number.
    pub port: u16,
}

impl<'a> Endpoint<'a> {
    fn parse(host: &'a str, port: &str) -> Result<Self, Error> {
        if port.starts_with('+') {
            return Err(Error::InvalidPort(port.to_owned()));
        }
        let port = port
            .parse()
            .map_err(|_| Error::InvalidPort(port.to_owned()))?;
        Ok(Self { host, port })
    }
}

/// Why arguments could not be parsed.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// Wrong number or shape of arguments.
    Usage,
    /// An argument is not valid UTF-8, so it cannot be an address, a number
    /// or a message.
    NotUnicode,
    /// The first argument is not a known command.
    UnknownCommand(String),
    /// A port is not a number in `0..=65535`.
    InvalidPort(String),
    /// The value of an option is not one it accepts.
    InvalidValue {
        /// The option, as written on the command line.
        option: String,
        /// What followed it.
        value: String,
    },
    /// An option of the relay was given without `--forward`.
    #[cfg(feature = "forward")]
    NeedsForward(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage => f.write_str("invalid arguments"),
            Self::NotUnicode => f.write_str("arguments must be valid UTF-8"),
            Self::UnknownCommand(cmd) => write!(f, "unknown command: {cmd}"),
            Self::InvalidPort(port) => write!(f, "invalid port: {port}"),
            Self::InvalidValue { option, value } => {
                write!(f, "invalid value for {option}: {value}")
            }
            #[cfg(feature = "forward")]
            Self::NeedsForward(option) => write!(f, "{option} needs --forward"),
        }
    }
}

impl std::error::Error for Error {}

/// Parses `args`, excluding the program name, into a [`Command`].
///
/// # Errors
///
/// Returns an [`Error`] describing the first problem found.
pub fn parse<'a>(args: &[&'a str]) -> Result<Command<'a>, Error> {
    match args {
        [command @ ("send" | "listen"), "-h" | "--help"] | ["help", command] => {
            Ok(Command::Help(usage(Some(command))))
        }
        ["-h" | "--help" | "help", ..] => Ok(Command::Help(USAGE)),
        ["-V" | "--version" | "version", ..] => Ok(Command::Version),
        ["send", host, port, message @ ..] if message.len() <= 1 => Ok(Command::Send {
            dest: Endpoint::parse(host, port)?,
            message: message.first().copied(),
        }),
        ["listen", rest @ ..] => parse_listen(rest),
        ["send", ..] | [] => Err(Error::Usage),
        [cmd, ..] => Err(Error::UnknownCommand((*cmd).to_owned())),
    }
}

/// Parses `<port> [address]` followed by options in any order. Everything
/// from the first argument that starts with `--` is an option or one of its
/// values; an option may be given once.
fn parse_listen<'a>(args: &[&'a str]) -> Result<Command<'a>, Error> {
    let split = args.iter().position(|arg| is_option(arg));
    let (positional, mut args) = args.split_at(split.unwrap_or(args.len()));
    let (port, mut host) = match positional {
        [port] => (port, None),
        [port, host] => (port, Some(*host)),
        _ => return Err(Error::Usage),
    };

    let (mut output, mut log_level) = (None, None);
    let mut family = None;
    let mut settings = Settings::default();
    #[cfg(feature = "forward")]
    let (mut upstream, mut relay) = (None, RelaySettings::default());
    // The first option given that only a relay has.
    #[cfg(feature = "forward")]
    let mut relay_only = None;
    while let [name, rest @ ..] = args {
        args = rest;
        let name = *name;
        match name {
            "--bind" => set(&mut host, value(&mut args)?)?,
            "--output" => set(&mut output, format(name, value(&mut args)?)?)?,
            "--log-level" => set(&mut log_level, level(name, value(&mut args)?)?)?,
            "--stats-interval" => {
                let interval = seconds(name, value(&mut args)?)?;
                set(&mut settings.stats_interval, interval)?;
            }
            "--recv-buffer" => set(&mut settings.recv_buffer, number(name, value(&mut args)?)?)?,
            "--ipv4" => set(&mut family, Family::V4)?,
            "--ipv6" => set(&mut family, Family::V6)?,
            #[cfg(feature = "forward")]
            "--forward" => {
                let ([host, port], rest) = values(args)?;
                args = rest;
                set(&mut upstream, Endpoint::parse(host, port)?)?;
            }
            #[cfg(feature = "forward")]
            "--no-offload" => {
                relay_only.get_or_insert(name);
                if std::mem::replace(&mut relay.no_offload, true) {
                    return Err(Error::Usage);
                }
            }
            #[cfg(feature = "forward")]
            name if RELAY_OPTIONS.contains(&name) => {
                relay_only.get_or_insert(name);
                relay_option(&mut relay, name, value(&mut args)?)?;
            }
            _ => return Err(Error::Usage),
        }
    }
    let default_host = if family == Some(Family::V4) {
        "0.0.0.0"
    } else {
        "::"
    };
    let local = Endpoint::parse(host.unwrap_or(default_host), port)?;
    settings.output = output.unwrap_or_default();
    #[cfg(feature = "forward")]
    let relay = match (upstream, relay_only) {
        (Some(upstream), _) => Some(Relay {
            upstream,
            settings: relay,
        }),
        (None, Some(option)) => return Err(Error::NeedsForward(option.to_owned())),
        (None, None) => None,
    };
    Ok(Command::Listen(Listen {
        local,
        family,
        log_level: log_level.unwrap_or(DEFAULT_LOG_LEVEL),
        settings,
        #[cfg(feature = "forward")]
        relay,
    }))
}

fn format(option: &str, value: &str) -> Result<Format, Error> {
    match value {
        "text" => Ok(Format::Text),
        "escaped" => Ok(Format::Escaped),
        "none" => Ok(Format::None),
        _ => Err(invalid(option, value)),
    }
}

fn level(option: &str, value: &str) -> Result<LevelFilter, Error> {
    match value {
        "error" => Ok(LevelFilter::Error),
        "warn" => Ok(LevelFilter::Warn),
        "info" => Ok(LevelFilter::Info),
        "debug" => Ok(LevelFilter::Debug),
        _ => Err(invalid(option, value)),
    }
}

/// Parses the value of `option` as a time in seconds, with or without a
/// fraction, that is more than zero.
fn seconds(option: &str, value: &str) -> Result<Duration, Error> {
    Some(value)
        .filter(|value| value.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
        .and_then(|value| value.parse().ok())
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .filter(|timeout| !timeout.is_zero())
        .ok_or_else(|| invalid(option, value))
}

/// The options that only a relay has and that take one value.
#[cfg(feature = "forward")]
const RELAY_OPTIONS: [&str; 7] = [
    "--max-sessions",
    "--idle-timeout",
    "--unanswered-timeout",
    "--allow",
    "--source-sessions",
    "--source-open-rate",
    "--send-buffer",
];

/// Stores the value of one of [`RELAY_OPTIONS`], which may only be given
/// once.
#[cfg(feature = "forward")]
fn relay_option(relay: &mut RelaySettings, name: &str, value: &str) -> Result<(), Error> {
    match name {
        "--max-sessions" => set(&mut relay.max_sessions, positive(name, value)?),
        "--idle-timeout" => set(&mut relay.idle_timeout, seconds(name, value)?),
        "--unanswered-timeout" => set(&mut relay.unanswered_timeout, seconds(name, value)?),
        "--allow" if relay.allow.is_empty() => {
            relay.allow = networks(name, value)?;
            Ok(())
        }
        "--source-sessions" => set(&mut relay.source_sessions, positive(name, value)?),
        "--source-open-rate" => set(&mut relay.source_open_rate, positive(name, value)?),
        "--send-buffer" => set(&mut relay.send_buffer, number(name, value)?),
        _ => Err(Error::Usage),
    }
}

/// Parses the value of `option` as a list of networks separated by commas.
/// The error names the one that is not a network.
#[cfg(feature = "forward")]
fn networks(option: &str, value: &str) -> Result<Vec<Prefix>, Error> {
    let network = |item: &str| item.parse().map_err(|_| invalid(option, item));
    value.split(',').map(network).collect()
}

/// Parses the value of `option` as a number above zero: a limit of zero
/// would serve nobody, and is more likely meant as "no limit".
#[cfg(feature = "forward")]
fn positive<T: std::str::FromStr + Default + PartialEq>(
    option: &str,
    value: &str,
) -> Result<T, Error> {
    let number = number(option, value)?;
    if number == T::default() {
        return Err(invalid(option, value));
    }
    Ok(number)
}

/// Parses the value of `option` as a number written in digits only.
fn number<T: std::str::FromStr>(option: &str, value: &str) -> Result<T, Error> {
    if value.starts_with('+') {
        return Err(invalid(option, value));
    }
    value.parse().map_err(|_| invalid(option, value))
}

fn invalid(option: &str, value: &str) -> Error {
    Error::InvalidValue {
        option: option.to_owned(),
        value: value.to_owned(),
    }
}

/// Options start with two dashes; no address, port or number does.
fn is_option(arg: &str) -> bool {
    arg.starts_with("--")
}

/// Takes the value of an option off the front of `args`.
fn value<'a>(args: &mut &[&'a str]) -> Result<&'a str, Error> {
    let ([value], rest) = values(args)?;
    *args = rest;
    Ok(value)
}

/// Splits the `N` values of an option off the front of `args`.
fn values<'a, 'b, const N: usize>(
    args: &'b [&'a str],
) -> Result<([&'a str; N], &'b [&'a str]), Error> {
    match args.split_first_chunk::<N>() {
        Some((taken, rest)) if !taken.iter().any(|arg| is_option(arg)) => Ok((*taken, rest)),
        _ => Err(Error::Usage),
    }
}

/// Stores the value of an option, which may only be given once.
fn set<T>(slot: &mut Option<T>, value: T) -> Result<(), Error> {
    match slot.replace(value) {
        None => Ok(()),
        Some(_) => Err(Error::Usage),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(host: &str, port: u16) -> Endpoint<'_> {
        Endpoint { host, port }
    }

    fn listen<'a>(args: &[&'a str]) -> Listen<'a> {
        match parse(args) {
            Ok(Command::Listen(listen)) => listen,
            other => panic!("expected listen, got {other:?}"),
        }
    }

    fn invalid_value(option: &str, value: &str) -> Result<Command<'static>, Error> {
        Err(invalid(option, value))
    }

    #[test]
    fn parses_commands() {
        assert_eq!(parse(&["--help"]), Ok(Command::Help(USAGE)));
        assert_eq!(parse(&["--version"]), Ok(Command::Version));
        assert_eq!(
            parse(&["send", "::1", "9", "hi"]),
            Ok(Command::Send {
                dest: ep("::1", 9),
                message: Some("hi")
            })
        );
        assert_eq!(
            parse(&["send", "::1", "9"]),
            Ok(Command::Send {
                dest: ep("::1", 9),
                message: None
            })
        );
        assert_eq!(
            listen(&["listen", "9998"]),
            Listen {
                local: ep("::", 9998),
                family: None,
                log_level: LevelFilter::Info,
                settings: Settings::default(),
                #[cfg(feature = "forward")]
                relay: None,
            }
        );
        assert_eq!(listen(&["listen", "1", "::1"]).local, ep("::1", 1));
    }

    #[test]
    fn parses_output() {
        for (value, format) in [
            ("text", Format::Text),
            ("escaped", Format::Escaped),
            ("none", Format::None),
        ] {
            let listen = listen(&["listen", "1", "--output", value]);
            assert_eq!(listen.settings.output, format);
        }
        assert_eq!(
            parse(&["listen", "1", "--output", "json"]),
            invalid_value("--output", "json")
        );
        for args in [
            &["listen", "1", "--output"][..],
            &["listen", "1", "--output", "text", "--output", "text"],
            &["listen", "--output", "text", "1"],
        ] {
            assert_eq!(parse(args), Err(Error::Usage), "{args:?}");
        }
    }

    #[test]
    fn parses_stats_interval() {
        let listen = listen(&["listen", "1", "--stats-interval", "2.5"]);
        assert_eq!(
            listen.settings.stats_interval,
            Some(Duration::from_millis(2500))
        );
        for value in ["0", "-1", "1e3", "soon"] {
            assert_eq!(
                parse(&["listen", "1", "--stats-interval", value]),
                invalid_value("--stats-interval", value)
            );
        }
    }

    #[test]
    fn parses_receive_buffer() {
        let settings = listen(&["listen", "1", "--recv-buffer", "1048576"]).settings;
        assert_eq!(settings.recv_buffer, Some(1 << 20));
        assert_eq!(
            parse(&["listen", "1", "--recv-buffer", "1k"]),
            invalid_value("--recv-buffer", "1k")
        );
    }

    #[cfg(feature = "forward")]
    #[test]
    fn parses_send_options_of_a_relay() {
        let forward = ["listen", "1", "--forward", "::1", "2"];
        let options = ["--send-buffer", "4096", "--no-offload"];
        let args: Vec<_> = forward.into_iter().chain(options).collect();
        let settings = listen(&args).relay.unwrap().settings;
        assert_eq!(settings.send_buffer, Some(4096));
        assert!(settings.no_offload);
        assert!(!listen(&forward).relay.unwrap().settings.no_offload);

        let twice = forward.into_iter().chain(["--no-offload", "--no-offload"]);
        assert_eq!(parse(&twice.collect::<Vec<_>>()), Err(Error::Usage));
        // Without a relay nothing is sent, so the options would do nothing.
        for option in [&["--no-offload"][..], &["--send-buffer", "4096"]] {
            let args: Vec<_> = ["listen", "1"]
                .into_iter()
                .chain(option.iter().copied())
                .collect();
            assert_eq!(parse(&args), Err(Error::NeedsForward(option[0].to_owned())));
        }
    }

    #[cfg(feature = "forward")]
    #[test]
    fn parses_allowed_networks() {
        let relay = |allow| {
            let args = ["listen", "1", "--forward", "::1", "2", "--allow", allow];
            listen(&args).relay.unwrap().settings
        };
        let networks = ["10.0.0.0/8", "192.0.2.7/32", "2001:db8::/32"];
        assert_eq!(
            relay("10.0.0.0/8,192.0.2.7,2001:db8::/32").allow,
            networks.map(|network| network.parse().unwrap())
        );
        for (list, bad) in [
            ("10.0.0.1/8", "10.0.0.1/8"),
            ("::1,example.com", "example.com"),
            ("10.0.0.0/8,", ""),
            ("10.0.0.0/33", "10.0.0.0/33"),
        ] {
            let args = ["listen", "1", "--forward", "::1", "2", "--allow", list];
            assert_eq!(parse(&args), invalid_value("--allow", bad));
        }
        let twice = ["listen", "1", "--forward", "::1", "2", "--allow", "::1"];
        let twice = twice.into_iter().chain(["--allow", "::2"]);
        assert_eq!(parse(&twice.collect::<Vec<_>>()), Err(Error::Usage));
        assert_eq!(
            parse(&["listen", "1", "--allow", "::1"]),
            Err(Error::NeedsForward("--allow".to_owned()))
        );
    }

    #[cfg(feature = "forward")]
    #[test]
    fn parses_source_limits() {
        let forward = ["listen", "1", "--forward", "::1", "2"];
        let limits = ["--source-open-rate", "20", "--source-sessions", "8"];
        let args: Vec<_> = forward.into_iter().chain(limits).collect();
        let settings = listen(&args).relay.unwrap().settings;
        assert_eq!(settings.source_sessions, Some(8));
        assert_eq!(settings.source_open_rate, Some(20));
        for option in ["--source-sessions", "--source-open-rate", "--max-sessions"] {
            for bad in ["1.5", "0"] {
                let args: Vec<_> = forward.into_iter().chain([option, bad]).collect();
                assert_eq!(parse(&args), invalid_value(option, bad));
            }
            assert_eq!(
                parse(&["listen", "1", option, "1"]),
                Err(Error::NeedsForward(option.to_owned()))
            );
        }
    }

    #[test]
    fn parses_address_family() {
        let any = listen(&["listen", "1"]);
        assert_eq!((any.local.host, any.family), ("::", None));
        let v4 = listen(&["listen", "1", "--ipv4"]);
        assert_eq!((v4.local.host, v4.family), ("0.0.0.0", Some(Family::V4)));
        let v6 = listen(&["listen", "1", "--ipv6"]);
        assert_eq!((v6.local.host, v6.family), ("::", Some(Family::V6)));
        let named = listen(&["listen", "1", "localhost", "--ipv4"]);
        assert_eq!(named.local.host, "localhost");
        for both in [["--ipv4", "--ipv6"], ["--ipv6", "--ipv6"]] {
            let args = ["listen", "1"].into_iter().chain(both);
            assert_eq!(parse(&args.collect::<Vec<_>>()), Err(Error::Usage));
        }
    }

    #[test]
    fn parses_log_level() {
        for (value, level) in [
            ("error", LevelFilter::Error),
            ("warn", LevelFilter::Warn),
            ("info", LevelFilter::Info),
            ("debug", LevelFilter::Debug),
        ] {
            let listen = listen(&["listen", "1", "--log-level", value]);
            assert_eq!(listen.log_level, level);
        }
        assert_eq!(
            parse(&["listen", "1", "--log-level", "trace"]),
            invalid_value("--log-level", "trace")
        );
    }

    #[cfg(feature = "forward")]
    #[test]
    fn parses_relay() {
        assert_eq!(
            listen(&["listen", "9998", "127.0.0.1", "--forward", "::1", "9997"]).relay,
            Some(Relay {
                upstream: ep("::1", 9997),
                settings: RelaySettings::default(),
            })
        );
        let relay = listen(&[
            "listen",
            "1",
            "--unanswered-timeout",
            "0.25",
            "--max-sessions",
            "7",
            "--forward",
            "::1",
            "2",
            "--idle-timeout",
            "90",
        ])
        .relay;
        assert_eq!(
            relay,
            Some(Relay {
                upstream: ep("::1", 2),
                settings: RelaySettings {
                    max_sessions: Some(7),
                    idle_timeout: Some(Duration::from_secs(90)),
                    unanswered_timeout: Some(Duration::from_millis(250)),
                    ..RelaySettings::default()
                },
            })
        );
        assert_eq!(
            parse(&["listen", "1", "--output", "none", "--forward", "::1", "2"]),
            parse(&["listen", "1", "--forward", "::1", "2", "--output", "none"]),
        );
        for args in [
            &["listen", "9998", "--forward", "::1"][..],
            &["listen", "--forward", "::1", "9", "9998"],
            &[
                "listen",
                "1",
                "--forward",
                "::1",
                "9",
                "--forward",
                "::1",
                "9",
            ],
            &["listen", "9998", "--forward", "--forward", "9"],
            &["listen", "9998", "--forward", "::1", "9", "extra"],
        ] {
            assert_eq!(parse(args), Err(Error::Usage), "{args:?}");
        }
    }

    #[cfg(feature = "forward")]
    #[test]
    fn rejects_bad_relay_options() {
        let with = |option: &'static str, value: &'static str| {
            parse(&["listen", "1", "--forward", "::1", "2", option, value])
        };
        for value in ["-1", "+1", "many", "", "1.5"] {
            assert_eq!(
                with("--max-sessions", value),
                invalid_value("--max-sessions", value)
            );
        }
        for option in ["--idle-timeout", "--unanswered-timeout"] {
            for value in [
                "0", "0.0", "-1", "+1", "1e3", "inf", "nan", "", "1s", "1.2.3",
            ] {
                assert_eq!(with(option, value), invalid_value(option, value));
            }
        }
        for option in ["--max-sessions", "--idle-timeout", "--unanswered-timeout"] {
            assert_eq!(
                parse(&["listen", "1", option, "5"]),
                Err(Error::NeedsForward(option.to_owned()))
            );
        }
    }

    #[test]
    fn named_and_positional_bind_select_the_same_address() {
        assert_eq!(
            listen(&["listen", "0", "--ipv4", "--bind", "localhost"]),
            listen(&["listen", "0", "localhost", "--ipv4"])
        );
        for args in [
            &["listen", "0", "--bind"][..],
            &["listen", "0", "--bind", "--ipv4"],
            &["listen", "0", "--bind", "::1", "--bind", "::"],
            &["listen", "0", "::", "--bind", "::1"],
        ] {
            assert_eq!(parse(args), Err(Error::Usage));
        }
    }

    #[test]
    fn rejects_bad_arguments() {
        assert_eq!(parse(&[]), Err(Error::Usage));
        assert_eq!(parse(&["send", "::1"]), Err(Error::Usage));
        assert_eq!(parse(&["send", "::1", "9", "a", "b"]), Err(Error::Usage));
        assert_eq!(parse(&["listen"]), Err(Error::Usage));
        assert_eq!(parse(&["listen", "1", "::", "extra"]), Err(Error::Usage));
        assert_eq!(parse(&["listen", "1", "--unknown"]), Err(Error::Usage));
        for port in ["70000", "-1", "", "+9"] {
            assert_eq!(
                parse(&["listen", port]),
                Err(Error::InvalidPort(port.into()))
            );
        }
        assert_eq!(parse(&["recv"]), Err(Error::UnknownCommand("recv".into())));
    }
}
