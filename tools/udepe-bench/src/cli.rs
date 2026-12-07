//! Command-line entry points for the benchmark tools.

use std::ffi::OsString;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::process::ExitCode;

use crate::{args, load};

const USAGE: &str = "\
usage:
  udepe-bench echo <port> [--bind <address>]
      Echo each datagram back to its sender.
  udepe-bench load <host> <port> --rate <pps> [options]
      Generate UDP traffic and print a report.
  udepe-bench -h | --help
  udepe-bench help <command>
  udepe-bench -V | --version
Run udepe-bench <command> --help for command options.
";

const ECHO_USAGE: &str = "\
usage: udepe-bench echo <port> [--bind <address>]
    Echo every datagram back to its sender. Address defaults to 127.0.0.1.
    Port 0 picks a free port.
";

const LEGACY_ECHO_USAGE: &str = "\
usage: udepe-echo <port> [address | --bind <address>]
    Echo every datagram back to its sender. Address defaults to 127.0.0.1.
    Port 0 picks a free port.
";

/// Selects the command-line interface for each installed executable.
#[derive(Clone, Copy)]
pub enum EntryPoint {
    /// Dispatches to the echo or load subcommand.
    Bench,
    /// Runs the legacy echo command directly.
    Echo,
    /// Runs the legacy load command directly.
    Load,
}

/// Runs a benchmark tool with the process arguments.
pub fn run(entry: EntryPoint) -> ExitCode {
    let (name, usage) = match entry {
        EntryPoint::Bench => ("udepe-bench", USAGE),
        EntryPoint::Echo => ("udepe-echo", LEGACY_ECHO_USAGE),
        EntryPoint::Load => ("udepe-load", args::USAGE),
    };
    let args: Result<Vec<_>, _> = std::env::args_os()
        .skip(1)
        .map(OsString::into_string)
        .collect();
    let Ok(args) = args else {
        return invalid("arguments must be valid UTF-8", usage);
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    match args.as_slice() {
        ["-h" | "--help" | "help"] => return help(usage),
        ["-V" | "--version" | "version"] => return version(name),
        _ => {}
    }

    match entry {
        EntryPoint::Bench => match args.as_slice() {
            ["echo", "-h" | "--help"] | ["help", "echo"] => help(ECHO_USAGE),
            ["load", "-h" | "--help"] | ["help", "load"] => help(args::BENCH_USAGE),
            ["echo", rest @ ..] => echo_command(rest, ECHO_USAGE, false),
            ["load", rest @ ..] => load_command(rest, args::BENCH_USAGE),
            [] => invalid("expected a command", USAGE),
            [command, ..] => invalid(&format!("unknown command: {command}"), USAGE),
        },
        EntryPoint::Echo => echo_command(&args, usage, true),
        EntryPoint::Load => load_command(&args, usage),
    }
}

fn help(usage: &str) -> ExitCode {
    print!("{usage}");
    ExitCode::SUCCESS
}

fn version(name: &str) -> ExitCode {
    println!("{name} {}", env!("CARGO_PKG_VERSION"));
    ExitCode::SUCCESS
}

fn invalid(error: &str, usage: &str) -> ExitCode {
    eprintln!("error: {error}");
    eprint!("{usage}");
    ExitCode::from(2)
}

fn failed(error: &io::Error) -> ExitCode {
    eprintln!("error: {error}");
    ExitCode::FAILURE
}

fn load_command(args: &[&str], usage: &str) -> ExitCode {
    let config = match args::parse(args) {
        Ok(config) => config,
        Err(err) => return invalid(&err.to_string(), usage),
    };
    match resolve(&config.host, config.port).and_then(|target| load::run(&config, target)) {
        Ok(report) => {
            println!("{report}");
            ExitCode::SUCCESS
        }
        Err(err) => failed(&err),
    }
}

fn echo_command(args: &[&str], usage: &str, positional_bind: bool) -> ExitCode {
    let [port, rest @ ..] = args else {
        return invalid("expected <port>", usage);
    };
    let port_number = match port.parse::<u16>() {
        Ok(number) if !port.starts_with('+') => number,
        _ => return invalid(&format!("invalid port: {port}"), usage),
    };
    let host = match rest {
        [] => "127.0.0.1",
        ["--bind", host] if !host.starts_with('-') => host,
        ["--bind"] | ["--bind", _] => return invalid("--bind needs an address", usage),
        [host] if positional_bind && !host.starts_with('-') => host,
        [argument, ..] if *argument != "--bind" => {
            return invalid(&format!("unexpected argument: {argument}"), usage);
        }
        _ => return invalid("expected one address after --bind", usage),
    };

    let sock = match resolve(host, port_number).and_then(UdpSocket::bind) {
        Ok(sock) => sock,
        Err(err) => return failed(&err),
    };
    match sock.local_addr() {
        Ok(addr) => eprintln!("listening on {addr}"),
        Err(err) => return failed(&err),
    }
    failed(&echo(&sock))
}

/// Resolves a host to its first address, naming the host in the error.
fn resolve(host: &str, port: u16) -> io::Result<SocketAddr> {
    (host, port)
        .to_socket_addrs()
        .and_then(|mut addrs| {
            addrs
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address found"))
        })
        .map_err(|err| io::Error::new(err.kind(), format!("invalid address {host}: {err}")))
}

/// Echoes until receiving fails for a reason other than an earlier send's
/// ICMP error or a signal. A failed send drops that datagram.
fn echo(sock: &UdpSocket) -> io::Error {
    let mut buf = vec![0; 1 << 16];
    loop {
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => {
                let _ = sock.send_to(&buf[..n], from);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionReset
                ) => {}
            Err(err) => return err,
        }
    }
}
