//! How received datagrams are shown: one line each on the data output.

use std::io::{self, Write};
use std::net::SocketAddr;

use udepe_transport::canonical;

/// How a datagram becomes a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Format {
    /// The payload as it is, without trailing line breaks. A payload with a
    /// line break inside reads as several lines.
    #[default]
    Text,
    /// The payload with every byte that is not printable ASCII escaped, so
    /// a line is always one datagram and [`unescape`] gives its bytes back.
    Escaped,
    /// Nothing is written.
    None,
}

impl Format {
    /// Writes one datagram as `<from>: <data>\n`, or nothing for
    /// [`Format::None`]. IPv4-mapped senders are shown as IPv4.
    ///
    /// # Errors
    ///
    /// Fails if writing to `out` fails.
    pub fn write(self, out: &mut impl Write, from: SocketAddr, data: &[u8]) -> io::Result<()> {
        match self {
            Self::Text => {
                let mut line = data;
                while let [rest @ .., b'\r' | b'\n'] = line {
                    line = rest;
                }
                write!(out, "{}: ", canonical(from))?;
                out.write_all(line)?;
            }
            Self::Escaped => {
                write!(out, "{}: ", canonical(from))?;
                write_escaped(out, data)?;
            }
            Self::None => return Ok(()),
        }
        out.write_all(b"\n")
    }
}

/// Writes `data` with a backslash as `\\`, line feed, carriage return and tab
/// as `\n`, `\r` and `\t`, and any other byte outside printable ASCII as
/// `\x` and two lowercase hex digits.
fn write_escaped(out: &mut impl Write, data: &[u8]) -> io::Result<()> {
    let mut rest = data;
    while let Some(i) = rest.iter().position(|&b| !is_plain(b)) {
        let Some((plain, [b, tail @ ..])) = rest.split_at_checked(i) else {
            break;
        };
        out.write_all(plain)?;
        match *b {
            b'\\' => out.write_all(b"\\\\")?,
            b'\n' => out.write_all(b"\\n")?,
            b'\r' => out.write_all(b"\\r")?,
            b'\t' => out.write_all(b"\\t")?,
            b => out.write_all(&[b'\\', b'x', hex_digit(b >> 4), hex_digit(b & 0xf)])?,
        }
        rest = tail;
    }
    out.write_all(rest)
}

/// The lowercase hex digit of a value below 16.
const fn hex_digit(nibble: u8) -> u8 {
    match nibble {
        0..=9 => b'0' + nibble,
        _ => b'a' + (nibble - 10),
    }
}

/// Bytes the escaped format writes as they are.
fn is_plain(b: u8) -> bool {
    matches!(b, b' '..=b'~') && b != b'\\'
}

/// Returns the payload that [`Format::Escaped`] wrote as `escaped` (the part
/// of a line after `<from>: `), or `None` if it is not something that format
/// writes.
#[must_use]
pub fn unescape(escaped: &[u8]) -> Option<Vec<u8>> {
    let mut data = Vec::with_capacity(escaped.len());
    let mut rest = escaped;
    while let [b, tail @ ..] = rest {
        rest = match (b, tail) {
            (b'\\', [b'\\', tail @ ..]) => {
                data.push(b'\\');
                tail
            }
            (b'\\', [b'n', tail @ ..]) => {
                data.push(b'\n');
                tail
            }
            (b'\\', [b'r', tail @ ..]) => {
                data.push(b'\r');
                tail
            }
            (b'\\', [b't', tail @ ..]) => {
                data.push(b'\t');
                tail
            }
            (b'\\', [b'x', hi, lo, tail @ ..]) => {
                let b = hex(*hi)? << 4 | hex(*lo)?;
                if is_plain(b) || matches!(b, b'\\' | b'\n' | b'\r' | b'\t') {
                    return None;
                }
                data.push(b);
                tail
            }
            (&b, tail) if is_plain(b) => {
                data.push(b);
                tail
            }
            _ => return None,
        };
    }
    Some(data)
}

/// Value of one lowercase hex digit.
fn hex(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV6};

    use super::*;

    fn line(format: Format, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        format
            .write(&mut out, (Ipv4Addr::LOCALHOST, 1234).into(), data)
            .unwrap();
        out
    }

    #[test]
    fn text_writes_one_line_per_datagram() {
        let mapped = SocketAddrV6::new(Ipv4Addr::LOCALHOST.to_ipv6_mapped(), 1234, 0, 0).into();
        let mut out = line(Format::Text, b"hello\r\n");
        Format::Text.write(&mut out, mapped, b"hello").unwrap();
        assert_eq!(out, b"127.0.0.1:1234: hello\n127.0.0.1:1234: hello\n");
    }

    #[test]
    fn text_passes_inner_bytes_through() {
        assert_eq!(
            line(Format::Text, b"a\nb\x1b\\\n\n"),
            b"127.0.0.1:1234: a\nb\x1b\\\n"
        );
    }

    #[test]
    fn escaped_keeps_a_datagram_on_one_line() {
        assert_eq!(
            line(Format::Escaped, b"a\nb\r\n"),
            b"127.0.0.1:1234: a\\nb\\r\\n\n"
        );
        assert_eq!(
            line(Format::Escaped, b"\x00\x1b[31m \\ ~\x7f\xff\t"),
            b"127.0.0.1:1234: \\x00\\x1b[31m \\\\ ~\\x7f\\xff\\t\n"
        );
        assert_eq!(line(Format::Escaped, b""), b"127.0.0.1:1234: \n");
    }

    /// Every payload of up to five bytes over an alphabet with one byte of
    /// each kind the formats tell apart.
    fn short_payloads() -> impl Iterator<Item = Vec<u8>> {
        const KINDS: &[u8] = b"a \\\r\n\t\x00\xff";
        (0..=5u32).flat_map(|len| {
            (0..KINDS.len().pow(len)).map(move |mut index| {
                let digits = (0..len).map(|_| {
                    let kind = KINDS[index % KINDS.len()];
                    index /= KINDS.len();
                    kind
                });
                digits.collect()
            })
        })
    }

    #[test]
    fn text_is_the_payload_without_its_trailing_line_breaks() {
        for payload in short_payloads() {
            let breaks = payload.iter().rev();
            let breaks = breaks.take_while(|b| matches!(b, b'\r' | b'\n')).count();
            let kept = &payload[..payload.len() - breaks];
            let expected = [b"127.0.0.1:1234: ", kept, b"\n"].concat();
            assert_eq!(line(Format::Text, &payload), expected, "{payload:?}");
        }
    }

    #[test]
    fn escaped_is_one_printable_line_that_decodes_to_the_payload() {
        for payload in short_payloads() {
            let line = line(Format::Escaped, &payload);
            let escaped = line.strip_prefix(b"127.0.0.1:1234: ").unwrap();
            let escaped = escaped.strip_suffix(b"\n").unwrap();
            assert!(escaped.iter().all(|b| matches!(b, b' '..=b'~')));
            assert_eq!(unescape(escaped), Some(payload));
        }
    }

    #[test]
    fn none_writes_nothing() {
        assert_eq!(line(Format::None, b"hello"), b"");
    }

    #[test]
    fn unescape_reverses_every_byte() {
        let all: Vec<u8> = (0..=u8::MAX).collect();
        let mut escaped = Vec::new();
        write_escaped(&mut escaped, &all).unwrap();
        assert!(escaped.iter().all(|b| matches!(b, b' '..=b'~')));
        assert_eq!(unescape(&escaped), Some(all));
    }

    #[test]
    fn unescape_rejects_what_escaping_never_writes() {
        for bad in [
            &b"\\"[..],
            b"\\q",
            b"\\x4",
            b"\\x4G",
            b"\\x41",
            b"\\x0A",
            b"\\x5c",
            b"\n",
            b"\xff",
        ] {
            assert_eq!(unescape(bad), None, "{bad:?}");
        }
    }
}
