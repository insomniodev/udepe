//! End-to-end behaviour of the binary that callers rely on: arguments in,
//! datagrams, stdout, stderr and exit codes out. Output is compared byte
//! for byte unless only a prefix is stable.

mod support;

use std::net::{Ipv4Addr, Ipv6Addr};

use udepe::cli::{LISTEN_USAGE, SEND_USAGE};

use support::{Proc, USAGE, after_usage, data_line, recv, run, run_with_input, stat, udp};

#[test]
fn help_prints_usage_to_stdout() {
    for args in [&["--help"][..], &["-h"], &["help"], &["help", "extra"]] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        assert_eq!(out.stdout, USAGE, "{args:?}");
        assert_eq!(out.stderr, b"", "{args:?}");
    }
}

#[test]
fn command_help_is_scoped_to_the_command() {
    for command in ["send", "listen"] {
        for args in [[command, "--help"], [command, "-h"], ["help", command]] {
            let out = run(args);
            assert_eq!(out.status.code(), Some(0));
            assert_eq!(out.stderr, b"");
            let help = String::from_utf8(out.stdout).unwrap();
            assert!(help.starts_with(&format!("usage: udepe {command} ")));
            assert_eq!(help.contains("--bind"), command == "listen");
            assert_eq!(
                help.contains("--forward"),
                command == "listen" && cfg!(feature = "forward")
            );
        }
    }
}

#[test]
fn version_names_the_package_version_and_a_commit() {
    for flag in ["--version", "-V", "version"] {
        let out = run([flag]);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(out.stderr, b"");
        let line = String::from_utf8(out.stdout).unwrap();
        let commit = line
            .strip_prefix(concat!("udepe ", env!("CARGO_PKG_VERSION"), " ("))
            .and_then(|rest| rest.strip_suffix(")\n"))
            .unwrap_or_else(|| panic!("unexpected version line: {line:?}"));
        assert!(
            !commit.is_empty() && commit.chars().all(|c| c.is_ascii_alphanumeric()),
            "{line:?}"
        );
    }
}

#[test]
fn no_arguments_is_a_usage_error() {
    let out = run::<&str>([]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(out.stdout, b"");
    assert_eq!(out.stderr, USAGE);
}

#[test]
fn unknown_command_is_named() {
    let out = run(["recv"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(out.stdout, b"");
    assert_eq!(out.stderr, after_usage("unknown command: recv\n", USAGE));
}

#[test]
fn invalid_port_is_named() {
    for port in ["70000", "-1", "", "+9"] {
        let out = run(["listen", port]);
        assert_eq!(out.status.code(), Some(2), "{port:?}");
        assert_eq!(out.stdout, b"", "{port:?}");
        assert_eq!(
            out.stderr,
            after_usage(&format!("invalid port: {port}\n"), LISTEN_USAGE.as_bytes()),
            "{port:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_argument_is_a_usage_error() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let host = OsStr::from_bytes(b"\xff");
    let out = run([OsStr::new("send"), host, OsStr::new("9"), OsStr::new("hi")]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(out.stdout, b"");
    assert_eq!(
        out.stderr,
        after_usage("arguments must be valid UTF-8\n", SEND_USAGE.as_bytes())
    );
}

#[test]
fn wrong_shape_prints_usage_only() {
    for args in [
        &["send", "::1"][..],
        &["listen"],
        &["listen", "1", "::", "extra"],
        &["listen", "0", "--forward", "::1"],
        &["listen", "--forward", "::1", "9", "0"],
    ] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(out.stdout, b"", "{args:?}");
        let expected = if args[0] == "send" {
            SEND_USAGE
        } else {
            LISTEN_USAGE
        };
        assert_eq!(out.stderr, expected.as_bytes(), "{args:?}");
    }
}

#[cfg(not(feature = "forward"))]
#[test]
fn forward_is_a_usage_error_without_the_feature() {
    let out = run(["listen", "0", "--forward", "127.0.0.1", "9"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(out.stdout, b"");
    assert_eq!(out.stderr, LISTEN_USAGE.as_bytes());
}

#[test]
fn send_delivers_one_datagram() {
    let sock = udp((Ipv4Addr::LOCALHOST, 0));
    let port = sock.local_addr().unwrap().port();

    let out = run(["send", "127.0.0.1", &port.to_string(), "hello"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stdout, b"");
    assert_eq!(
        out.stderr_text(),
        format!("info: sent 5 bytes to 127.0.0.1:{port}\n")
    );
    assert_eq!(recv(&sock).0, b"hello");
}

#[test]
fn send_over_ipv6() {
    let sock = udp((Ipv6Addr::LOCALHOST, 0));
    let port = sock.local_addr().unwrap().port();

    let out = run(["send", "::1", &port.to_string(), "hi"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stdout, b"");
    assert_eq!(
        out.stderr_text(),
        format!("info: sent 2 bytes to [::1]:{port}\n")
    );
    assert_eq!(recv(&sock).0, b"hi");
}

#[test]
fn send_reads_the_payload_from_stdin() {
    let sock = udp((Ipv4Addr::LOCALHOST, 0));
    let port = sock.local_addr().unwrap().port().to_string();

    let payload = b"\xff\x00line\nbreak\n";
    let out = run_with_input(["send", "127.0.0.1", &port], payload);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        out.stderr_text(),
        format!("info: sent 13 bytes to 127.0.0.1:{port}\n")
    );
    assert_eq!(recv(&sock).0, payload);

    // Nothing to read is an empty datagram.
    let out = run(["send", "127.0.0.1", &port]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(recv(&sock).0, b"");

    let out = run_with_input(["send", "127.0.0.1", &port], &vec![0; 70_000]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stderr.starts_with(b"error: "));
}

#[test]
fn send_to_unresolvable_host_fails() {
    let out = run(["send", "bad host", "9", "hi"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, b"");
    let err = out.stderr_text();
    assert!(
        err.starts_with("error: invalid address bad host: "),
        "{err}"
    );
}

#[test]
fn send_too_large_fails() {
    let message = "x".repeat(70_000);
    let out = run(["send", "127.0.0.1", "9", &message]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, b"");
    let err = out.stderr_text();
    assert!(err.starts_with("error: "), "{err}");
}

#[test]
fn send_reaches_listener() {
    let mut listen = Proc::spawn(["listen", "0", "--bind", "127.0.0.1"]);
    let addr = listen.bound_addr();

    let out = run(["send", "127.0.0.1", &addr.port().to_string(), "hello"]);
    assert_eq!(out.status.code(), Some(0));

    let line = listen.stdout.text_line();
    assert!(line.ends_with(": hello"), "{line}");
}

#[test]
fn listen_announces_bound_address() {
    let mut listen = Proc::spawn(["listen", "0", "127.0.0.1"]);
    let line = listen.stderr.text_line();
    let port = line
        .strip_prefix("info: listening on 127.0.0.1:")
        .and_then(|port| port.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("{line}"));
    assert_ne!(port, 0);

    let mut listen = Proc::spawn(["listen", "0"]);
    let line = listen.stderr.text_line();
    let port = line
        .strip_prefix("info: listening on [::]:")
        .and_then(|port| port.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("{line}"));
    assert_ne!(port, 0);
}

#[test]
fn listen_on_busy_port_fails() {
    let holder = udp((Ipv4Addr::LOCALHOST, 0));
    let port = holder.local_addr().unwrap().port();

    let out = run(["listen", &port.to_string(), "127.0.0.1"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, b"");
    let err = out.stderr_text();
    assert!(err.starts_with("error: "), "{err}");
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(!err.contains("listening on"), "{err}");
}

#[test]
fn listen_on_unresolvable_host_fails() {
    let out = run(["listen", "0", "bad host"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, b"");
    let err = out.stderr_text();
    assert!(
        err.starts_with("error: invalid address bad host: "),
        "{err}"
    );
}

#[test]
fn listen_prints_one_line_per_datagram() {
    let mut listen = Proc::spawn(["listen", "0", "127.0.0.1"]);
    let addr = listen.bound_addr();
    let sender = udp((Ipv4Addr::LOCALHOST, 0));
    let from = sender.local_addr().unwrap();

    for (payload, shown) in [
        (&b""[..], &b""[..]),
        (b"hello\r\n", b"hello"),
        (b"\xff\x00\xfe", b"\xff\x00\xfe"),
        (b"\n\n", b""),
    ] {
        sender.send_to(payload, addr).unwrap();
        assert_eq!(listen.stdout.line(), data_line(from, shown), "{payload:?}");
    }
}

/// The default output is the payload itself, so a payload can contain line
/// breaks and control bytes; `--output escaped` is the format without that.
#[test]
fn text_output_passes_payload_bytes_through() {
    let mut listen = Proc::spawn(["listen", "0", "127.0.0.1"]);
    let addr = listen.bound_addr();
    let sender = udp((Ipv4Addr::LOCALHOST, 0));
    let from = sender.local_addr().unwrap();

    sender.send_to(b"a\n1.2.3.4:5: forged", addr).unwrap();
    assert_eq!(listen.stdout.line(), data_line(from, b"a"));
    assert_eq!(listen.stdout.line(), b"1.2.3.4:5: forged");

    sender.send_to(b"\x1b[31mred", addr).unwrap();
    assert_eq!(listen.stdout.line(), data_line(from, b"\x1b[31mred"));
}

#[test]
fn escaped_output_keeps_one_line_per_datagram() {
    let mut listen = Proc::spawn(["listen", "0", "127.0.0.1", "--output", "escaped"]);
    let addr = listen.bound_addr();
    let sender = udp((Ipv4Addr::LOCALHOST, 0));
    let from = sender.local_addr().unwrap();

    for (payload, shown) in [
        (&b""[..], &b""[..]),
        (b"hello\r\n", b"hello\\r\\n"),
        (b"a\n1.2.3.4:5: forged", b"a\\n1.2.3.4:5: forged"),
        (b"\x1b[31mred", b"\\x1b[31mred"),
        (b"\xff\x00\\\t", b"\\xff\\x00\\\\\\t"),
    ] {
        sender.send_to(payload, addr).unwrap();
        assert_eq!(listen.stdout.line(), data_line(from, shown), "{payload:?}");
    }
}

#[test]
fn invalid_output_value_is_named() {
    let out = run(["listen", "0", "--output", "json"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(out.stdout, b"");
    assert_eq!(
        out.stderr,
        after_usage(
            "invalid value for --output: json\n",
            LISTEN_USAGE.as_bytes()
        )
    );
}

#[test]
fn log_level_limits_what_is_reported() {
    let out = run(["listen", "0", "bad host", "--log-level", "error"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stderr.starts_with(b"error: invalid address bad host: "));

    // Without the announcement the port has to be known in advance.
    let port = udp((Ipv4Addr::LOCALHOST, 0)).local_addr().unwrap().port();
    let mut listen = Proc::spawn([
        "listen",
        &port.to_string(),
        "127.0.0.1",
        "--log-level",
        "warn",
    ]);
    let sender = udp((Ipv4Addr::LOCALHOST, 0));
    let from = sender.local_addr().unwrap();
    // Sent until the listener is up; the first to arrive is printed first.
    let printed = std::thread::scope(|scope| {
        let printed = scope.spawn(|| listen.stdout.line());
        while !printed.is_finished() {
            sender
                .send_to(b"ping", (Ipv4Addr::LOCALHOST, port))
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        printed.join().unwrap()
    });
    assert_eq!(printed, data_line(from, b"ping"));
    listen.wait_killed();
    assert_eq!(listen.stderr.read_to_end(), b"");
}

#[test]
fn listen_counts_what_it_receives() {
    let mut listen = Proc::spawn(["listen", "0", "127.0.0.1", "--stats-interval", "0.05"]);
    let addr = listen.bound_addr();
    assert_eq!(
        listen.stderr.text_line(),
        "stats: client_datagrams=0 client_bytes=0 receive_errors=0 diagnostics_discarded=0"
    );

    let sender = udp((Ipv4Addr::LOCALHOST, 0));
    sender.send_to(b"12345", addr).unwrap();
    sender.send_to(b"", addr).unwrap();
    listen.stdout.line();
    listen.stdout.line();
    let line = std::iter::repeat_with(|| listen.stderr.text_line())
        .find(|line| stat(line, "client_datagrams") == 2)
        .unwrap();
    assert_eq!(stat(&line, "client_bytes"), 5);
}

/// Reads `info: <name> buffer: <n> bytes` and returns the size.
fn granted(proc: &mut Proc, name: &str) -> usize {
    let line = proc.stderr.text_line();
    line.strip_prefix(&format!("info: {name} buffer: "))
        .and_then(|rest| rest.strip_suffix(" bytes"))
        .and_then(|bytes| bytes.parse().ok())
        .unwrap_or_else(|| panic!("unexpected line: {line}"))
}

#[test]
fn listen_reports_the_buffer_it_was_granted() {
    let mut listen = Proc::spawn(["listen", "0", "127.0.0.1", "--recv-buffer", "60000"]);
    listen.bound_addr();
    // The kernel rounds and may double; it does not grant less than asked
    // for sizes this small.
    assert!(granted(&mut listen, "receive") >= 60_000);
}

#[cfg(unix)]
#[test]
fn listen_stops_cleanly_on_a_signal() {
    for signal in ["TERM", "INT"] {
        let mut listen = Proc::spawn(["listen", "0", "127.0.0.1"]);
        let addr = listen.bound_addr();
        let sender = udp((Ipv4Addr::LOCALHOST, 0));
        sender.send_to(b"last words", addr).unwrap();
        let from = sender.local_addr().unwrap();
        assert_eq!(listen.stdout.line(), data_line(from, b"last words"));

        listen.signal(signal);
        assert_eq!(listen.wait().code(), Some(0), "{signal}");
        assert_eq!(listen.stdout.read_to_end(), b"");
        assert_eq!(
            listen.stderr.read_to_end(),
            b"stats: client_datagrams=1 client_bytes=10 receive_errors=0 diagnostics_discarded=0\n"
        );
    }
}

#[cfg(unix)]
#[test]
fn listen_reports_when_asked_by_signal() {
    let mut listen = Proc::spawn(["listen", "0", "127.0.0.1"]);
    listen.bound_addr();
    for _ in 0..2 {
        listen.signal("USR1");
        assert_eq!(
            listen.stderr.text_line(),
            "stats: client_datagrams=0 client_bytes=0 receive_errors=0 diagnostics_discarded=0"
        );
    }
}

#[test]
fn listen_resolves_names_in_the_family_asked_for() {
    let mut v4 = Proc::spawn(["listen", "0", "localhost", "--ipv4"]);
    assert_eq!(v4.bound_addr().ip(), Ipv4Addr::LOCALHOST);
    let mut v6 = Proc::spawn(["listen", "0", "localhost", "--ipv6"]);
    assert_eq!(v6.bound_addr().ip(), Ipv6Addr::LOCALHOST);
    let mut any = Proc::spawn(["listen", "0", "--ipv4"]);
    assert_eq!(any.bound_addr().ip(), Ipv4Addr::UNSPECIFIED);

    let out = run(["listen", "0", "127.0.0.1", "--ipv6"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        out.stderr,
        b"error: invalid address 127.0.0.1: no IPv6 address\n"
    );
}

#[test]
fn listen_on_any_address_shows_both_families() {
    let mut listen = Proc::spawn(["listen", "0"]);
    let port = listen.bound_addr().port();

    let v4 = udp((Ipv4Addr::LOCALHOST, 0));
    v4.send_to(b"four", (Ipv4Addr::LOCALHOST, port)).unwrap();
    let line = listen.stdout.text_line();
    let v4_port = v4.local_addr().unwrap().port();
    assert_eq!(line, format!("127.0.0.1:{v4_port}: four"));

    let v6 = udp((Ipv6Addr::LOCALHOST, 0));
    v6.send_to(b"six", (Ipv6Addr::LOCALHOST, port)).unwrap();
    let line = listen.stdout.text_line();
    let v6_port = v6.local_addr().unwrap().port();
    assert_eq!(line, format!("[::1]:{v6_port}: six"));
}

#[cfg(feature = "forward")]
#[test]
fn forward_to_unresolvable_host_fails_before_announcing() {
    let out = run(["listen", "0", "127.0.0.1", "--forward", "bad host", "9"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, b"");
    let err = out.stderr_text();
    assert!(
        err.starts_with("error: invalid address bad host: "),
        "{err}"
    );
    assert_eq!(err.lines().count(), 1, "{err}");
}

/// Arguments of a relay on an ephemeral loopback port to `upstream`,
/// followed by `options`.
#[cfg(feature = "forward")]
fn relay_args(upstream: &std::net::UdpSocket, options: &[&str]) -> Vec<String> {
    let port = upstream.local_addr().unwrap().port().to_string();
    ["listen", "0", "127.0.0.1", "--forward", "127.0.0.1", &port]
        .iter()
        .chain(options)
        .map(ToString::to_string)
        .collect()
}

#[cfg(feature = "forward")]
#[test]
fn forward_routes_each_reply_to_its_client() {
    use support::assert_empty;

    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let up = upstream.local_addr().unwrap();
    let mut relay = Proc::spawn(relay_args(&upstream, &[]));
    let front = relay.bound_addr();
    assert_eq!(
        relay.stderr.text_line(),
        format!("info: forwarding to {up}")
    );

    let clients = [udp((Ipv4Addr::LOCALHOST, 0)), udp((Ipv4Addr::LOCALHOST, 0))];
    let payloads = [&b"one"[..], b"two"];
    let mut sessions = Vec::new();
    for (client, payload) in clients.iter().zip(payloads) {
        client.send_to(payload, front).unwrap();
        let (got, session) = recv(&upstream);
        assert_eq!(got, payload);
        sessions.push(session);
    }
    assert_ne!(sessions[0], sessions[1], "each client has its own session");

    // Reverse order: routing follows the session, not arrival.
    for (i, session) in sessions.iter().enumerate().rev() {
        upstream
            .send_to(format!("reply {i}").as_bytes(), session)
            .unwrap();
    }
    for (i, client) in clients.iter().enumerate() {
        let (got, from) = recv(client);
        assert_eq!(got, format!("reply {i}").as_bytes());
        assert_eq!(from, front);
    }
    for client in &clients {
        assert_empty(client);
    }

    for (client, payload) in clients.iter().zip(payloads) {
        let from = client.local_addr().unwrap();
        assert_eq!(relay.stdout.line(), data_line(from, payload));
    }
}

/// Printing is part of what a relay does unless it is switched off, so a
/// relay whose output has nowhere to go stops.
#[cfg(feature = "forward")]
#[test]
fn forward_stops_when_stdout_closes() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let mut relay = Proc::spawn_stdout_closed(relay_args(&upstream, &[]));
    let front = relay.bound_addr();
    relay.stderr.line();

    let client = udp((Ipv4Addr::LOCALHOST, 0));
    client.send_to(b"ping", front).unwrap();

    let err = String::from_utf8(relay.stderr.read_to_end()).expect("stderr is UTF-8");
    assert!(err.contains("error: Broken pipe"), "{err}");
    assert_eq!(relay.wait().code(), Some(1));
}

#[cfg(feature = "forward")]
#[test]
fn forward_without_output_outlives_stdout() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let mut relay = Proc::spawn_stdout_closed(relay_args(&upstream, &["--output", "none"]));
    let front = relay.bound_addr();

    let client = udp((Ipv4Addr::LOCALHOST, 0));
    for payload in [&b"one"[..], b"two"] {
        client.send_to(payload, front).unwrap();
        let (got, session) = recv(&upstream);
        assert_eq!(got, payload);
        upstream.send_to(payload, session).unwrap();
        assert_eq!(recv(&client), (payload.to_vec(), front));
    }
}

#[cfg(feature = "forward")]
#[test]
fn forward_without_output_prints_nothing() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let mut relay = Proc::spawn(relay_args(&upstream, &["--output", "none"]));
    let front = relay.bound_addr();

    let client = udp((Ipv4Addr::LOCALHOST, 0));
    client.send_to(b"ping", front).unwrap();
    assert_eq!(recv(&upstream).0, b"ping");
    relay.wait_killed();
    assert_eq!(relay.stdout.read_to_end(), b"");
}

/// Reporting never waits for whoever reads stderr.
#[cfg(feature = "forward")]
#[test]
fn forward_survives_a_stalled_stderr_reader() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let options = [
        "--output",
        "none",
        "--log-level",
        "debug",
        "--unanswered-timeout",
        "0.01",
    ];
    let mut relay = Proc::spawn(relay_args(&upstream, &options));
    let front = relay.bound_addr();
    relay.stderr.stall();

    let client = udp((Ipv4Addr::LOCALHOST, 0));
    client.send_to(b"before", front).unwrap();
    let (_, session) = recv(&upstream);
    upstream.send_to(b"answered", session).unwrap();
    recv(&client);

    // Each new sender is reported when its session opens and when it
    // closes: several times what the pipe and the queue behind it can hold.
    for _ in 0..4000 {
        udp((Ipv4Addr::LOCALHOST, 0)).send_to(b"x", front).unwrap();
        std::thread::sleep(std::time::Duration::from_micros(50));
    }

    upstream.send_to(b"after", session).unwrap();
    assert_eq!(recv(&client), (b"after".to_vec(), front));
}

/// Sessions come and go as a matter of routine, so they are only reported
/// on request.
#[cfg(feature = "forward")]
#[test]
fn session_events_are_reported_at_debug_level() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let client = udp((Ipv4Addr::LOCALHOST, 0));
    let from = client.local_addr().unwrap();

    let options = ["--log-level", "debug", "--unanswered-timeout", "0.05"];
    let mut relay = Proc::spawn(relay_args(&upstream, &options));
    let front = relay.bound_addr();
    relay.stderr.line();
    client.send_to(b"ping", front).unwrap();
    let line = relay.stderr.text_line();
    let opened = format!("debug: session {from} opened via ");
    assert!(line.starts_with(&opened), "{line}");
    assert_eq!(
        relay.stderr.text_line(),
        format!("debug: session {from} closed")
    );

    let mut relay = Proc::spawn(relay_args(&upstream, &["--unanswered-timeout", "0.05"]));
    let front = relay.bound_addr();
    relay.stderr.line();
    client.send_to(b"ping", front).unwrap();
    recv(&upstream);
    std::thread::sleep(std::time::Duration::from_millis(200));
    relay.wait_killed();
    assert_eq!(relay.stderr.read_to_end(), b"");
}

/// A full relay keeps serving the senders it has and drops the others.
#[cfg(feature = "forward")]
#[test]
fn forward_at_capacity_serves_its_sessions_only() {
    use support::assert_empty;

    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let mut relay = Proc::spawn(relay_args(&upstream, &["--max-sessions", "2"]));
    let front = relay.bound_addr();

    let clients = [udp((Ipv4Addr::LOCALHOST, 0)), udp((Ipv4Addr::LOCALHOST, 0))];
    let mut sessions = Vec::new();
    for client in &clients {
        client.send_to(b"in", front).unwrap();
        sessions.push(recv(&upstream).1);
    }

    let late = udp((Ipv4Addr::LOCALHOST, 0));
    late.send_to(b"late", front).unwrap();
    for (client, session) in clients.iter().zip(&sessions) {
        client.send_to(b"again", front).unwrap();
        assert_eq!(recv(&upstream), (b"again".to_vec(), *session));
        upstream.send_to(b"back", session).unwrap();
        assert_eq!(recv(client), (b"back".to_vec(), front));
    }
    assert_empty(&upstream);

    // The refused datagram is still printed, after the two that were relayed.
    relay.stdout.line();
    relay.stdout.line();
    let from = late.local_addr().unwrap();
    assert_eq!(relay.stdout.line(), data_line(from, b"late"));
}

#[cfg(feature = "forward")]
#[test]
fn session_limit_must_fit_the_open_file_limit() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let args = relay_args(&upstream, &["--max-sessions", "37"]);
    let out = Proc::spawn_limited(100, args).finish();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        out.stderr_text(),
        "error: no room for 37 sessions, only for 36: \
         the limit on open files is 100, and 64 are kept free\n"
    );

    let args = relay_args(&upstream, &["--max-sessions", "36"]);
    let mut relay = Proc::spawn_limited(100, args);
    relay.bound_addr();
    relay.stderr.line();
    relay.wait_killed();
    assert_eq!(relay.stderr.read_to_end(), b"");
}

/// The default limit adapts, and says so after the usual first lines.
#[cfg(feature = "forward")]
#[test]
fn default_session_limit_fits_the_open_file_limit() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let mut relay = Proc::spawn_limited(100, relay_args(&upstream, &[]));
    relay.bound_addr();
    relay.stderr.line();
    assert_eq!(
        relay.stderr.text_line(),
        "warn: relaying at most 36 senders at once: \
         the limit on open files is 100, and 64 are kept free"
    );
}

/// A relay that could serve nobody does not start.
#[cfg(feature = "forward")]
#[test]
fn a_session_limit_of_zero_is_refused() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let out = Proc::spawn_limited(64, relay_args(&upstream, &[])).finish();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        out.stderr,
        b"error: no room for a session: \
          the limit on open files is 64, and 64 are kept free\n"
    );

    for option in ["--max-sessions", "--source-sessions", "--source-open-rate"] {
        let out = run(relay_args(&upstream, &[option, "0"]));
        assert_eq!(out.status.code(), Some(2), "{option}");
        let message = format!("invalid value for {option}: 0\n");
        assert_eq!(
            out.stderr,
            after_usage(&message, LISTEN_USAGE.as_bytes()),
            "{option}"
        );
    }
}

#[cfg(feature = "forward")]
#[test]
fn relay_options_need_forward() {
    let out = run(["listen", "0", "--max-sessions", "5"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        out.stderr,
        after_usage("--max-sessions needs --forward\n", LISTEN_USAGE.as_bytes())
    );
}

/// A sender that never gets a reply gives its place up early; one that has
/// had a reply keeps it for the idle timeout, however long it stays silent.
#[cfg(feature = "forward")]
#[test]
fn unanswered_sessions_make_room_first() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let options = [
        "--max-sessions",
        "2",
        "--idle-timeout",
        "30",
        "--unanswered-timeout",
        "0.05",
    ];
    let mut relay = Proc::spawn(relay_args(&upstream, &options));
    let front = relay.bound_addr();

    let answered = udp((Ipv4Addr::LOCALHOST, 0));
    answered.send_to(b"hello", front).unwrap();
    let (_, session) = recv(&upstream);
    upstream.send_to(b"hi", session).unwrap();
    recv(&answered);

    // Each of these takes the second place once the one before has lost it.
    for i in 0..3 {
        let silent = udp((Ipv4Addr::LOCALHOST, 0));
        let payload = format!("anyone? {i}");
        while {
            silent.send_to(payload.as_bytes(), front).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(10));
            upstream.set_nonblocking(true).unwrap();
            let arrived = upstream.recv_from(&mut [0; 64]).is_ok();
            upstream.set_nonblocking(false).unwrap();
            !arrived
        } {}
    }

    upstream.send_to(b"still here", session).unwrap();
    assert_eq!(recv(&answered), (b"still here".to_vec(), front));
}

/// The stats line of a relay accounts for every datagram it was handed.
#[cfg(feature = "forward")]
#[test]
fn forward_counts_what_it_relays_and_refuses() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let options = ["--max-sessions", "1", "--stats-interval", "0.05"];
    let mut relay = Proc::spawn(relay_args(&upstream, &options));
    let front = relay.bound_addr();
    relay.stderr.line();

    let client = udp((Ipv4Addr::LOCALHOST, 0));
    client.send_to(b"ping", front).unwrap();
    let (_, session) = recv(&upstream);
    upstream.send_to(b"pong!", session).unwrap();
    recv(&client);
    udp((Ipv4Addr::LOCALHOST, 0))
        .send_to(b"no room", front)
        .unwrap();

    let line = std::iter::repeat_with(|| relay.stderr.text_line())
        .find(|line| stat(line, "client_datagrams") == 2)
        .unwrap();
    for (name, value) in [
        ("client_bytes", 11),
        ("forwarded_datagrams", 1),
        ("forwarded_bytes", 4),
        ("reply_datagrams", 1),
        ("reply_bytes", 5),
        ("returned_datagrams", 1),
        ("returned_bytes", 5),
        ("sessions", 1),
        ("sessions_peak", 1),
        ("sessions_opened", 1),
        ("sessions_refused", 1),
        ("sessions_failed", 0),
        ("forward_dropped", 0),
        ("diagnostics_discarded", 0),
    ] {
        assert_eq!(stat(&line, name), value, "{name} in {line}");
    }
}

/// On a wildcard address a host answers from whichever address its routes
/// pick unless told otherwise; the relay answers from the one that was
/// contacted.
#[cfg(feature = "forward")]
#[test]
fn forward_replies_from_the_address_the_client_used() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let port = upstream.local_addr().unwrap().port().to_string();
    let mut relay = Proc::spawn(["listen", "0", "--forward", "127.0.0.1", &port]);
    let port = relay.bound_addr().port();

    let client = udp((Ipv4Addr::UNSPECIFIED, 0));
    let contacted = [Ipv4Addr::new(127, 0, 0, 2), Ipv4Addr::LOCALHOST];
    let mut sessions = Vec::new();
    for (i, address) in contacted.iter().enumerate() {
        client
            .send_to(&[b'0' + u8::try_from(i).unwrap()], (*address, port))
            .unwrap();
        sessions.push(recv(&upstream).1);
    }
    assert_ne!(
        sessions[0], sessions[1],
        "one session per contacted address"
    );

    // Answered in reverse order, each reply names its session.
    for (i, session) in sessions.iter().enumerate().rev() {
        upstream
            .send_to(&[b'a' + u8::try_from(i).unwrap()], session)
            .unwrap();
    }
    let mut replies = [recv(&client), recv(&client)];
    replies.sort();
    assert_eq!(
        replies,
        [
            (b"a".to_vec(), (contacted[0], port).into()),
            (b"b".to_vec(), (contacted[1], port).into()),
        ]
    );
}

#[cfg(feature = "forward")]
#[test]
fn forward_reports_buffers_and_works_without_offload() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let buffers = ["--recv-buffer", "60000", "--send-buffer", "30000"];
    let options = buffers
        .into_iter()
        .chain(["--no-offload", "--stats-interval", "0.05"]);
    let mut relay = Proc::spawn(relay_args(&upstream, &options.collect::<Vec<_>>()));
    let front = relay.bound_addr();
    relay.stderr.line();
    assert!(granted(&mut relay, "receive") >= 60_000);
    assert!(granted(&mut relay, "send") >= 30_000);
    assert_eq!(stat(&relay.stderr.text_line(), "send_segments"), 1);

    let client = udp((Ipv4Addr::LOCALHOST, 0));
    client.send_to(b"ping", front).unwrap();
    let (_, session) = recv(&upstream);
    upstream.send_to(b"pong", session).unwrap();
    assert_eq!(recv(&client), (b"pong".to_vec(), front));
}

/// A relay asked to stop while busy ends in time, with its counters as the
/// last line.
#[cfg(all(unix, feature = "forward"))]
#[test]
fn forward_stops_cleanly_under_load() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let mut relay = Proc::spawn(relay_args(&upstream, &["--output", "none"]));
    let front = relay.bound_addr();
    relay.stderr.line();

    let done = AtomicBool::new(false);
    let status = std::thread::scope(|scope| {
        scope.spawn(|| {
            let client = udp((Ipv4Addr::LOCALHOST, 0));
            while !done.load(Ordering::Relaxed) {
                let _ = client.send_to(&[0; 200], front);
            }
        });
        // Echo, so that both directions are busy.
        scope.spawn(|| {
            upstream
                .set_read_timeout(Some(std::time::Duration::from_millis(20)))
                .unwrap();
            let mut buf = [0; 256];
            while !done.load(Ordering::Relaxed) {
                if let Ok((n, session)) = upstream.recv_from(&mut buf) {
                    let _ = upstream.send_to(&buf[..n], session);
                }
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        relay.signal("TERM");
        let status = relay.wait();
        done.store(true, Ordering::Relaxed);
        status
    });
    assert_eq!(status.code(), Some(0));
    let line = String::from_utf8(relay.stderr.read_to_end()).unwrap();
    assert_eq!(line.lines().count(), 1, "{line}");
    let line = line.trim_end();
    assert!(stat(line, "forwarded_datagrams") > 0, "{line}");
    assert!(stat(line, "returned_datagrams") > 0, "{line}");
    assert_eq!(stat(line, "sessions"), 1, "{line}");
}

/// A relay whose output nobody reads still ends when asked to: after its
/// limit it gives up on what it could not write.
#[cfg(all(unix, feature = "forward"))]
#[test]
fn forward_stops_despite_a_stalled_stdout_reader() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let mut relay = Proc::spawn(relay_args(&upstream, &[]));
    let front = relay.bound_addr();
    relay.stdout.stall();

    // Far more lines than the pipe holds, so the relay ends up waiting to
    // write one.
    let client = udp((Ipv4Addr::LOCALHOST, 0));
    for _ in 0..3000 {
        client.send_to(&[b'x'; 100], front).unwrap();
        std::thread::sleep(std::time::Duration::from_micros(50));
    }
    relay.signal("TERM");
    assert_eq!(relay.wait().code(), Some(0));
    let err = String::from_utf8(relay.stderr.read_to_end()).unwrap();
    assert!(
        err.ends_with("warn: stopping took more than 2s: output may be incomplete\n"),
        "{err}"
    );
}

/// Asks the relay for a stats line by signal and returns it, skipping
/// whatever else it has reported meanwhile.
#[cfg(all(unix, feature = "forward"))]
fn stats_now(relay: &mut Proc) -> String {
    relay.signal("USR1");
    std::iter::repeat_with(|| relay.stderr.text_line())
        .find(|line| line.starts_with("stats: "))
        .unwrap()
}

/// A relay that runs out of descriptors keeps serving the sessions it has,
/// counts the senders it cannot serve, and admits them once it can.
#[cfg(all(target_os = "linux", feature = "forward"))]
#[test]
fn forward_survives_running_out_of_descriptors() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let mut relay = Proc::spawn(relay_args(&upstream, &["--output", "none"]));
    let front = relay.bound_addr();
    let exchange = |client: &std::net::UdpSocket, payload: &[u8]| {
        client.send_to(payload, front).unwrap();
        let (received, session) = recv(&upstream);
        assert_eq!(received, payload);
        upstream.send_to(b"reply", session).unwrap();
        assert_eq!(recv(client), (b"reply".to_vec(), front));
    };

    let served = udp((Ipv4Addr::LOCALHOST, 0));
    exchange(&served, b"before");
    let next = relay.next_descriptor();
    relay.limit_open_files(next);

    let unserved = udp((Ipv4Addr::LOCALHOST, 0));
    unserved.send_to(b"no socket", front).unwrap();
    // The served client's datagram is handled after the one above.
    exchange(&served, b"during");
    let line = stats_now(&mut relay);
    assert_eq!(stat(&line, "sessions_failed"), 1, "{line}");
    assert_eq!(stat(&line, "sessions"), 1, "{line}");
    support::assert_empty(&upstream);

    relay.limit_open_files(next + 16);
    exchange(&unserved, b"after");
    let line = stats_now(&mut relay);
    assert_eq!(stat(&line, "sessions_failed"), 1, "{line}");
    assert_eq!(stat(&line, "sessions"), 2, "{line}");
}

/// Payloads at the edges of every size class, up to the largest UDP allows,
/// reach the upstream and come back unchanged, and the escaped output
/// decodes to them.
#[cfg(feature = "forward")]
#[test]
fn forward_carries_payloads_of_any_size_unchanged() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let mut relay = Proc::spawn(relay_args(&upstream, &["--output", "escaped"]));
    let front = relay.bound_addr();
    let client = udp((Ipv4Addr::LOCALHOST, 0));
    let prefix = data_line(client.local_addr().unwrap(), b"");

    let sizes = [0, 1, 2, 63, 64, 65, 1199, 1200, 1472, 1473, 8972, 8973];
    for size in sizes.into_iter().chain([65_506, 65_507]) {
        let payload: Vec<u8> = (0..size)
            .map(|i: usize| (i * 31 + size).to_le_bytes()[0])
            .collect();
        client.send_to(&payload, front).unwrap();
        let (forwarded, session) = recv(&upstream);
        assert!(forwarded == payload, "{size} bytes changed on the way up");
        let line = relay.stdout.line();
        let shown = line
            .strip_prefix(&prefix[..])
            .and_then(udepe::output::unescape);
        assert!(shown.as_ref() == Some(&payload), "{size} bytes shown wrong");

        let reply: Vec<u8> = payload.iter().rev().copied().collect();
        upstream.send_to(&reply, session).unwrap();
        let (returned, from) = recv(&client);
        assert!(returned == reply, "{size} bytes changed on the way back");
        assert_eq!(from, front);
    }
}

/// Only senders in the allowed networks get a session, a line of output or
/// anything forwarded; the others are counted.
#[cfg(feature = "forward")]
#[test]
fn forward_serves_only_allowed_senders() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let options = [
        "--allow",
        "127.0.0.2,2001:db8::/32",
        "--stats-interval",
        "0.05",
    ];
    let mut relay = Proc::spawn(relay_args(&upstream, &options));
    let front = relay.bound_addr();
    relay.stderr.line();

    let denied = udp((Ipv4Addr::LOCALHOST, 0));
    denied.send_to(b"stranger", front).unwrap();
    let allowed = udp((Ipv4Addr::new(127, 0, 0, 2), 0));
    allowed.send_to(b"member", front).unwrap();
    let (forwarded, session) = recv(&upstream);
    assert_eq!(forwarded, b"member");
    upstream.send_to(b"welcome", session).unwrap();
    assert_eq!(recv(&allowed), (b"welcome".to_vec(), front));

    let from = allowed.local_addr().unwrap();
    assert_eq!(relay.stdout.line(), data_line(from, b"member"));
    let line = std::iter::repeat_with(|| relay.stderr.text_line())
        .find(|line| stat(line, "returned_datagrams") == 1)
        .unwrap();
    for (name, value) in [
        ("denied_datagrams", 1),
        ("client_datagrams", 1),
        ("sessions_opened", 1),
    ] {
        assert_eq!(stat(&line, name), value, "{name} in {line}");
    }
    support::assert_empty(&upstream);
}

/// One source cannot hold more sessions than it may; its other senders are
/// dropped and counted while another source is still admitted.
#[cfg(feature = "forward")]
#[test]
fn forward_bounds_the_sessions_of_one_source() {
    let upstream = udp((Ipv4Addr::LOCALHOST, 0));
    let options = ["--source-sessions", "1", "--stats-interval", "0.05"];
    let mut relay = Proc::spawn(relay_args(&upstream, &options));
    let front = relay.bound_addr();
    relay.stderr.line();

    let first = udp((Ipv4Addr::LOCALHOST, 0));
    first.send_to(b"first", front).unwrap();
    assert_eq!(recv(&upstream).0, b"first");
    udp((Ipv4Addr::LOCALHOST, 0))
        .send_to(b"second", front)
        .unwrap();
    let other = udp((Ipv4Addr::new(127, 0, 0, 2), 0));
    other.send_to(b"other", front).unwrap();
    assert_eq!(recv(&upstream).0, b"other");
    first.send_to(b"again", front).unwrap();
    assert_eq!(recv(&upstream).0, b"again");

    let line = std::iter::repeat_with(|| relay.stderr.text_line())
        .filter(|line| line.starts_with("stats: "))
        .find(|line| stat(line, "forwarded_datagrams") == 3)
        .unwrap();
    assert_eq!(stat(&line, "sessions_limited"), 1, "{line}");
    assert_eq!(stat(&line, "sessions"), 2, "{line}");
    assert_eq!(stat(&line, "sessions_refused"), 0, "{line}");
}
