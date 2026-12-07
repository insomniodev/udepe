//! End-to-end tests driving the built tools through their public interface:
//! arguments in, datagrams and the report line out.
//!
//! The report arithmetic is checked against a scripted upstream that reacts
//! to each datagram as it arrives, by client and sequence, so the expected
//! counts do not depend on timing.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

use udepe_bench::Header;

const BENCH: &str = env!("CARGO_BIN_EXE_udepe-bench");
const LOAD: &str = env!("CARGO_BIN_EXE_udepe-load");
const ECHO: &str = env!("CARGO_BIN_EXE_udepe-echo");

const KEYS: [&str; 18] = [
    "offered_pps",
    "achieved_pps",
    "duration_s",
    "clients",
    "size",
    "sent",
    "send_errors",
    "received",
    "lost",
    "duplicated",
    "reordered",
    "misrouted",
    "corrupt",
    "p50_us",
    "p90_us",
    "p99_us",
    "max_us",
    "max_lag_us",
];

/// Runs `udepe-load` against `target` with `args` after the positionals.
fn load(target: SocketAddr, args: &[&str]) -> Output {
    Command::new(LOAD)
        .arg(target.ip().to_string())
        .arg(target.port().to_string())
        .args(args)
        .output()
        .expect("run udepe-load")
}

/// Parses the single report line, checking that every key is there in order.
fn report(output: &Output) -> HashMap<String, String> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{}: {stderr}", output.status);
    let mut lines = stdout.lines();
    let line = lines.next().expect("a report line");
    assert_eq!(lines.next(), None, "one line only");
    let pairs: Vec<(&str, &str)> = line
        .split(' ')
        .map(|pair| pair.split_once('=').expect("key=value"))
        .collect();
    let keys: Vec<&str> = pairs.iter().map(|(k, _)| *k).collect();
    assert_eq!(keys, KEYS);
    pairs
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn count(report: &HashMap<String, String>, key: &str) -> u64 {
    report[key].parse().expect("an integer")
}

/// Replies to 100 datagrams from two clients, misbehaving on purpose for
/// some of them, then returns.
fn scripted_upstream(sock: &UdpSocket) {
    sock.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut buf = [0; 256];
    let mut senders: HashMap<u32, SocketAddr> = HashMap::new();
    let mut held = HashMap::new();
    for _ in 0..100 {
        let (n, from) = sock.recv_from(&mut buf).expect("all datagrams arrive");
        let data = &buf[..n];
        let header = Header::decode(data).expect("a valid payload");
        senders.insert(header.client, from);
        let reply = |data: &[u8]| sock.send_to(data, from).unwrap();
        match (header.client, header.seq) {
            // Lost.
            (0, 1) | (1, 0) => {}
            // Duplicated right away.
            (0, 2) => {
                reply(data);
                reply(data);
            }
            // Reordered: answered after 4.
            (0, 3) => {
                held.insert(3, data.to_vec());
            }
            (0, 4) => {
                reply(data);
                reply(&held[&3]);
            }
            // Misrouted to the other client, so lost to this one.
            (0, 5) => {
                sock.send_to(data, senders[&1]).unwrap();
            }
            // Corrupt: truncated, then with the wrong magic.
            (0, 6) => {
                reply(&data[..n - 1]);
            }
            (0, 7) => {
                let mut wrong = data.to_vec();
                wrong[0] = b'X';
                reply(&wrong);
            }
            // Duplicated late, after 10: a duplicate, not a reordering.
            (0, 8) => {
                reply(data);
                held.insert(8, data.to_vec());
            }
            (0, 10) => {
                reply(data);
                reply(&held[&8]);
            }
            _ => {
                reply(data);
            }
        }
    }
}

#[test]
fn report_counts_what_the_upstream_did() {
    let upstream = UdpSocket::bind("127.0.0.1:0").unwrap();
    let target = upstream.local_addr().unwrap();
    let script = thread::spawn(move || scripted_upstream(&upstream));

    let output = load(
        target,
        &[
            "--rate",
            "100",
            "--clients",
            "2",
            "--size",
            "32",
            "--duration",
            "1",
        ],
    );
    script.join().expect("upstream script");
    let report = report(&output);

    for (key, expected) in [
        ("offered_pps", 100),
        ("clients", 2),
        ("size", 32),
        ("sent", 100),
        ("send_errors", 0),
        // 50 + 50, minus 5 without a valid reply, plus 2 duplicates.
        ("received", 97),
        ("lost", 5),
        ("duplicated", 2),
        ("reordered", 1),
        ("misrouted", 1),
        ("corrupt", 2),
    ] {
        assert_eq!(count(&report, key), expected, "{key}");
    }
    let p50 = count(&report, "p50_us");
    assert!(p50 <= count(&report, "p99_us"));
    assert!(count(&report, "p99_us") <= count(&report, "max_us"));
}

#[test]
fn no_replies_reports_reply_fields_as_zero() {
    // Bound but never read: datagrams are accepted and nothing comes back.
    let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
    let target = sink.local_addr().unwrap();
    let output = Command::new(BENCH)
        .arg("load")
        .arg(target.ip().to_string())
        .arg(target.port().to_string())
        .args(["--no-replies", "--duration", "0.2", "--rate", "50"])
        .output()
        .unwrap();
    let report = report(&output);
    assert_eq!(count(&report, "sent"), 10);
    for key in [
        "received",
        "lost",
        "duplicated",
        "reordered",
        "misrouted",
        "corrupt",
        "p50_us",
        "p90_us",
        "p99_us",
        "max_us",
    ] {
        assert_eq!(count(&report, key), 0, "{key}");
    }
}

#[test]
fn bad_arguments_exit_2_with_usage() {
    let target: SocketAddr = "127.0.0.1:9".parse().unwrap();
    for args in [&["--size", "8", "--rate", "1"][..], &["--clients", "2"]] {
        let output = load(target, args);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "");
        assert!(String::from_utf8_lossy(&output.stderr).contains("usage:"));
    }
}

#[test]
fn echo_returns_datagrams_unchanged() {
    for (binary, args, bind) in [
        (
            BENCH,
            &["echo", "0", "--bind", "0.0.0.0"][..],
            Ipv4Addr::UNSPECIFIED,
        ),
        (ECHO, &["0", "0.0.0.0"][..], Ipv4Addr::UNSPECIFIED),
        (ECHO, &["0"][..], Ipv4Addr::LOCALHOST),
    ] {
        check_echo(binary, args, bind);
    }
}

fn check_echo(binary: &str, args: &[&str], bind: Ipv4Addr) {
    let mut child = Command::new(binary)
        .args(args)
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn udepe-echo");
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    let addr: SocketAddr = line
        .trim()
        .strip_prefix("listening on ")
        .expect("announces its address")
        .parse()
        .unwrap();

    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    let target = SocketAddr::from((Ipv4Addr::LOCALHOST, addr.port()));
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut buf = [0; 64];
    for data in [&b"one"[..], b"", &[0xff; 48]] {
        client.send_to(data, target).unwrap();
        let (n, from) = client.recv_from(&mut buf).unwrap();
        assert_eq!((&buf[..n], from), (data, target));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(addr.ip(), bind);
}

#[test]
fn help_and_version_succeed_on_stdout() {
    for (binary, args, expected) in [
        (BENCH, &["-h"][..], "udepe-bench echo"),
        (BENCH, &["--help"][..], "udepe-bench load"),
        (BENCH, &["echo", "-h"][..], "--bind <address>"),
        (BENCH, &["echo", "--help"][..], "--bind <address>"),
        (BENCH, &["help", "echo"][..], "--bind <address>"),
        (BENCH, &["load", "-h"][..], "--no-replies"),
        (BENCH, &["load", "--help"][..], "--no-replies"),
        (BENCH, &["help", "load"][..], "--no-replies"),
        (ECHO, &["--help"][..], "udepe-echo <port>"),
        (LOAD, &["--help"][..], "udepe-load <address>"),
    ] {
        let output = Command::new(binary).args(args).output().unwrap();
        assert!(output.status.success(), "{binary} {args:?}");
        assert_eq!(output.stderr, []);
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains(expected), "{stdout}");
    }
    for binary in [BENCH, ECHO, LOAD] {
        for flag in ["-V", "--version"] {
            let output = Command::new(binary).arg(flag).output().unwrap();
            assert!(output.status.success(), "{binary} {flag}");
            assert_eq!(output.stderr, []);
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(stdout.contains(env!("CARGO_PKG_VERSION")), "{stdout}");
        }
    }
}

#[test]
fn bench_usage_errors_identify_the_problem() {
    for (args, error, usage) in [
        (&[][..], "expected a command", "udepe-bench echo"),
        (
            &["unknown"][..],
            "unknown command: unknown",
            "udepe-bench echo",
        ),
        (
            &["echo", "0", "--bind"][..],
            "--bind needs an address",
            "udepe-bench echo",
        ),
        (
            &["echo", "0", "--bind", "--help"][..],
            "--bind needs an address",
            "udepe-bench echo",
        ),
        (
            &["load", "localhost", "9"][..],
            "--rate is required",
            "udepe-bench load",
        ),
    ] {
        let output = Command::new(BENCH).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(output.stdout, []);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(error), "{stderr}");
        assert!(stderr.contains(usage), "{stderr}");
    }
}
