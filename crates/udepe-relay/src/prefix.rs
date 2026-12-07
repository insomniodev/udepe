//! Networks written as an address and a prefix length, such as
//! `192.0.2.0/24`, for deciding which senders a relay serves.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

/// A network: an address and how many of its leading bits count. Every
/// address that agrees with it in those bits belongs to it.
///
/// Parsed from `<address>/<length>`, or from a bare `<address>` meaning that
/// one address, and displayed as `<address>/<length>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Prefix {
    addr: IpAddr,
    len: u8,
}

/// Why a [`Prefix`] could not be made or parsed.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefixError {
    /// The address part is not an IPv4 or IPv6 address.
    Address,
    /// The length is not a number of digits, or exceeds the bits of the
    /// address family: 32 for IPv4, 128 for IPv6.
    Length,
    /// The address has a bit set beyond the length, as in `10.0.0.1/8`,
    /// which is more likely a mistake than `10.0.0.0/8`.
    HostBits,
}

impl fmt::Display for PrefixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Address => "not an IP address",
            Self::Length => "prefix length is not a number up to 32 for IPv4 or 128 for IPv6",
            Self::HostBits => "address has bits set beyond the prefix length",
        })
    }
}

impl std::error::Error for PrefixError {}

impl Prefix {
    /// The network of `addr`'s first `len` bits.
    ///
    /// # Errors
    ///
    /// Fails with [`PrefixError::Length`] if `len` exceeds 32 for IPv4 or 128
    /// for IPv6, and with [`PrefixError::HostBits`] if `addr` has a bit set
    /// beyond `len`.
    pub fn new(addr: IpAddr, len: u8) -> Result<Self, PrefixError> {
        if len > width(addr) {
            return Err(PrefixError::Length);
        }
        if bits(addr) & !mask(addr, len) != 0 {
            return Err(PrefixError::HostBits);
        }
        Ok(Self { addr, len })
    }

    /// Returns whether `addr` belongs to the network. An IPv4-mapped IPv6
    /// address, as a dual-stack socket reports an IPv4 sender, counts as the
    /// IPv4 address it maps; otherwise an IPv4 network contains no IPv6
    /// address and the reverse. Length 0 contains every address of its
    /// family.
    #[must_use]
    pub fn contains(&self, addr: IpAddr) -> bool {
        let addr = addr.to_canonical();
        addr.is_ipv4() == self.addr.is_ipv4()
            && bits(addr) & mask(addr, self.len) == bits(self.addr)
    }
}

impl FromStr for Prefix {
    type Err = PrefixError;

    /// Parses `<address>/<length>`, or a bare `<address>` for that one
    /// address. The length is digits only, without sign or spaces.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (addr, len) = match s.split_once('/') {
            Some((addr, len)) => (addr, Some(len)),
            None => (s, None),
        };
        let addr: IpAddr = addr.parse().map_err(|_| PrefixError::Address)?;
        let len = match len {
            None => width(addr),
            Some(len) if !len.is_empty() && len.bytes().all(|b| b.is_ascii_digit()) => {
                len.parse().map_err(|_| PrefixError::Length)?
            }
            Some(_) => return Err(PrefixError::Length),
        };
        Self::new(addr, len)
    }
}

impl fmt::Display for Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.len)
    }
}

/// The first address of the network of `addr`'s first `len` bits: `addr`
/// with the bits beyond `len` cleared. A `len` past the family's width keeps
/// every bit.
pub(crate) fn network(addr: IpAddr, len: u8) -> IpAddr {
    let net = bits(addr) & mask(addr, len.min(width(addr)));
    match addr {
        IpAddr::V4(_) => Ipv4Addr::from(u32::try_from(net).unwrap_or(u32::MAX)).into(),
        IpAddr::V6(_) => Ipv6Addr::from(net).into(),
    }
}

/// Bits of an address of `addr`'s family.
fn width(addr: IpAddr) -> u8 {
    match addr {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    }
}

/// The address as a number, IPv4 in the low 32 bits.
fn bits(addr: IpAddr) -> u128 {
    match addr {
        IpAddr::V4(v4) => u128::from(u32::from(v4)),
        IpAddr::V6(v6) => u128::from(v6),
    }
}

/// The first `len` bits of an address of `addr`'s family set, as [`bits`]
/// lays them out; `len` at most the family's width.
fn mask(addr: IpAddr, len: u8) -> u128 {
    let width = u32::from(width(addr));
    let all = u128::MAX >> (128 - width);
    let host = all.checked_shr(u32::from(len)).unwrap_or(0);
    all & !host
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefix(s: &str) -> Prefix {
        s.parse().unwrap_or_else(|err| panic!("{s}: {err}"))
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap_or_else(|err| panic!("{s}: {err}"))
    }

    #[test]
    fn parses_and_displays_as_address_and_length() {
        for (text, shown) in [
            ("10.0.0.0/8", "10.0.0.0/8"),
            ("192.0.2.7", "192.0.2.7/32"),
            ("0.0.0.0/0", "0.0.0.0/0"),
            ("2001:db8::/32", "2001:db8::/32"),
            ("2001:db8::1", "2001:db8::1/128"),
            ("::/0", "::/0"),
            ("10.0.0.0/008", "10.0.0.0/8"),
        ] {
            let parsed = prefix(text);
            assert_eq!(parsed.to_string(), shown);
            assert_eq!(prefix(&parsed.to_string()), parsed, "{text}");
        }
    }

    #[test]
    fn rejects_what_is_not_a_prefix() {
        for (text, err) in [
            ("", PrefixError::Address),
            ("/8", PrefixError::Address),
            ("10.0.0/8", PrefixError::Address),
            ("example.org/8", PrefixError::Address),
            ("fe80::1%2/64", PrefixError::Address),
            ("10.0.0.0/", PrefixError::Length),
            ("10.0.0.0/x", PrefixError::Length),
            ("10.0.0.0/+8", PrefixError::Length),
            ("10.0.0.0/-8", PrefixError::Length),
            ("10.0.0.0/ 8", PrefixError::Length),
            ("10.0.0.0/8 ", PrefixError::Length),
            ("10.0.0.0/33", PrefixError::Length),
            ("10.0.0.0/256", PrefixError::Length),
            ("::/129", PrefixError::Length),
            ("10.0.0.1/8", PrefixError::HostBits),
            ("10.16.0.0/11", PrefixError::HostBits),
            ("2001:db8::1/64", PrefixError::HostBits),
        ] {
            assert_eq!(text.parse::<Prefix>(), Err(err), "{text:?}");
        }
        assert_eq!(Prefix::new(ip("10.0.0.0"), 33), Err(PrefixError::Length));
        assert_eq!(Prefix::new(ip("::"), 129), Err(PrefixError::Length));
        assert_eq!(Prefix::new(ip("10.0.0.1"), 31), Err(PrefixError::HostBits));
        assert_eq!(Prefix::new(ip("10.0.0.1"), 32).map(|p| p.len), Ok(32));
    }

    #[test]
    fn errors_read_as_lowercase_messages() {
        for err in [
            PrefixError::Address,
            PrefixError::Length,
            PrefixError::HostBits,
        ] {
            let text = err.to_string();
            assert!(text.starts_with(char::is_lowercase), "{text}");
            assert!(!text.ends_with('.'), "{text}");
        }
    }

    #[test]
    fn contains_its_first_and_last_address_only() {
        for (net, first, last, before, after) in [
            (
                "10.0.0.0/8",
                "10.0.0.0",
                "10.255.255.255",
                "9.255.255.255",
                "11.0.0.0",
            ),
            // Lengths that end inside a byte.
            (
                "172.16.0.0/12",
                "172.16.0.0",
                "172.31.255.255",
                "172.15.255.255",
                "172.32.0.0",
            ),
            (
                "2001:db8:0:8::/61",
                "2001:db8:0:8::",
                "2001:db8:0:f:ffff:ffff:ffff:ffff",
                "2001:db8:0:7:ffff:ffff:ffff:ffff",
                "2001:db8:0:10::",
            ),
            (
                "192.0.2.7/32",
                "192.0.2.7",
                "192.0.2.7",
                "192.0.2.6",
                "192.0.2.8",
            ),
            (
                "2001:db8::7/128",
                "2001:db8::7",
                "2001:db8::7",
                "2001:db8::6",
                "2001:db8::8",
            ),
        ] {
            let net = prefix(net);
            assert!(net.contains(ip(first)), "{net} {first}");
            assert!(net.contains(ip(last)), "{net} {last}");
            assert!(!net.contains(ip(before)), "{net} {before}");
            assert!(!net.contains(ip(after)), "{net} {after}");
        }
    }

    #[test]
    fn length_zero_contains_its_whole_family() {
        let (v4, v6) = (prefix("0.0.0.0/0"), prefix("::/0"));
        for addr in ["0.0.0.0", "255.255.255.255", "10.1.2.3"] {
            assert!(v4.contains(ip(addr)), "{addr}");
            assert!(!v6.contains(ip(addr)), "{addr}");
        }
        for addr in [
            "::",
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "2001:db8::1",
        ] {
            assert!(v6.contains(ip(addr)), "{addr}");
            assert!(!v4.contains(ip(addr)), "{addr}");
        }
    }

    #[test]
    fn mapped_ipv4_counts_as_ipv4() {
        let mapped = IpAddr::V6(Ipv4Addr::new(10, 1, 2, 3).to_ipv6_mapped());
        assert!(prefix("10.0.0.0/8").contains(mapped));
        assert!(!prefix("11.0.0.0/8").contains(mapped));
        assert!(!prefix("::/0").contains(mapped));
        assert!(!prefix("::ffff:0:0/96").contains(mapped));
        assert!(!prefix("10.0.0.0/8").contains(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }
}
