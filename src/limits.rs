//! What the host lets a relay open. Each session holds one descriptor and
//! one local port, so the session limit is checked against both before the
//! relay starts; where the host does not say, nothing is checked.

use std::fmt;
use std::fs;

use udepe_relay::DEFAULT_MAX_SESSIONS;

/// Descriptors kept free of sessions: the standard streams, the listening
/// socket, the event loop and its waker, and room for whatever else the
/// process opens.
pub const RESERVED_DESCRIPTORS: u64 = 64;

/// How many descriptors and local ports this process may use, where known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// The limit on open descriptors.
    pub descriptors: Option<u64>,
    /// The size of the range that ephemeral ports come from, without the
    /// ports reserved in it. Other processes draw on the same range.
    pub ports: Option<u64>,
}

impl Budget {
    /// Reads the budget from `/proc`; a part that cannot be read is unknown.
    #[must_use]
    pub fn of_host() -> Self {
        let read = |path| fs::read_to_string(path).ok();
        Self {
            descriptors: read("/proc/self/limits").and_then(|limits| open_files(&limits)),
            ports: read("/proc/sys/net/ipv4/ip_local_port_range").and_then(|range| {
                let reserved = read("/proc/sys/net/ipv4/ip_local_reserved_ports");
                ephemeral_ports(&range, reserved.as_deref().unwrap_or_default())
            }),
        }
    }

    /// The most sessions the budget has room for, and what bounds them.
    fn room(self) -> Option<(u64, Bound)> {
        let descriptors = self.descriptors.map(|limit| {
            (
                limit.saturating_sub(RESERVED_DESCRIPTORS),
                Bound::Descriptors(limit),
            )
        });
        let ports = self.ports.map(|ports| (ports, Bound::Ports(ports)));
        descriptors
            .into_iter()
            .chain(ports)
            .min_by_key(|&(room, _)| room)
    }

    /// Returns the session limit to run with: `requested` if the budget has
    /// room for it, or without a request the default, lowered to what there
    /// is room for; the second value tells what lowered it.
    ///
    /// # Errors
    ///
    /// Fails if `requested` is more than the budget has room for, or if it
    /// has room for no session at all.
    pub fn max_sessions(self, requested: Option<usize>) -> Result<(usize, Option<Bound>), TooMany> {
        let wanted = requested.unwrap_or(DEFAULT_MAX_SESSIONS);
        match self.room() {
            Some((room, bound)) if u64::try_from(wanted).unwrap_or(u64::MAX) > room => {
                if requested.is_some() || room == 0 {
                    return Err(TooMany {
                        wanted,
                        room,
                        bound,
                    });
                }
                // Less than `wanted`, so it fits.
                Ok((usize::try_from(room).unwrap_or(wanted), Some(bound)))
            }
            _ => Ok((wanted, None)),
        }
    }
}

/// What bounds the number of sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    /// The limit on open descriptors, of which [`RESERVED_DESCRIPTORS`] are
    /// kept free.
    Descriptors(u64),
    /// The number of ephemeral ports.
    Ports(u64),
}

impl fmt::Display for Bound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Descriptors(limit) => write!(
                f,
                "the limit on open files is {limit}, and {RESERVED_DESCRIPTORS} are kept free"
            ),
            Self::Ports(ports) => write!(f, "the local port range has {ports} ports"),
        }
    }
}

/// A requested session limit that the host has no room for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooMany {
    wanted: usize,
    room: u64,
    bound: Bound,
}

impl fmt::Display for TooMany {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            wanted,
            room,
            bound,
        } = self;
        if *room == 0 {
            return write!(f, "no room for a session: {bound}");
        }
        write!(f, "no room for {wanted} sessions, only for {room}: {bound}")
    }
}

impl std::error::Error for TooMany {}

/// The soft limit on open files in the text of `/proc/<pid>/limits`;
/// `None` if it is not there or unlimited.
fn open_files(limits: &str) -> Option<u64> {
    limits
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// The number of ports in `range` (`<first> <last>`, as in
/// `ip_local_port_range`) that are not in `reserved` (`<port>` or
/// `<first>-<last>`, separated by commas, as in `ip_local_reserved_ports`).
/// `None` if either cannot be parsed.
fn ephemeral_ports(range: &str, reserved: &str) -> Option<u64> {
    let mut bounds = range.split_whitespace().map(str::parse::<u64>);
    let (first, last) = (bounds.next()?.ok()?, bounds.next()?.ok()?);
    let mut ports = (last + 1).saturating_sub(first);
    for entry in reserved.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let (from, to) = entry.split_once('-').unwrap_or((entry, entry));
        let (from, to): (u64, u64) = (from.parse().ok()?, to.parse().ok()?);
        let (from, to) = (from.max(first), to.min(last));
        ports = ports.saturating_sub((to + 1).saturating_sub(from));
    }
    Some(ports)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: &str = "\
Limit                     Soft Limit           Hard Limit           Units     
Max cpu time              unlimited            unlimited            seconds   
Max open files            1024                 524288               files     
Max locked memory         8388608              8388608              bytes     
";

    #[test]
    fn reads_the_soft_limit_on_open_files() {
        assert_eq!(open_files(LIMITS), Some(1024));
        assert_eq!(open_files(&LIMITS.replace("1024 ", "unlimited")), None);
        assert_eq!(open_files("Max cpu time  1  2  seconds\n"), None);
        assert_eq!(open_files(""), None);
    }

    #[test]
    fn counts_ephemeral_ports_without_reserved_ones() {
        assert_eq!(ephemeral_ports("32768\t60999\n", "\n"), Some(28232));
        assert_eq!(ephemeral_ports("1000 1009", "1005"), Some(9));
        // Ranges are clipped to the ephemeral range; ports outside it do not count.
        assert_eq!(
            ephemeral_ports("1000 1009", "1-1001,1008-2000,5000"),
            Some(6)
        );
        assert_eq!(ephemeral_ports("1000 1009", "900-2000"), Some(0));
        assert_eq!(ephemeral_ports("1000", ""), None);
        assert_eq!(ephemeral_ports("1000 1009", "x"), None);
    }

    #[test]
    fn the_default_is_lowered_to_fit_and_a_request_is_not() {
        let budget = Budget {
            descriptors: Some(1024),
            ports: Some(28232),
        };
        let bound = Bound::Descriptors(1024);
        assert_eq!(budget.max_sessions(None), Ok((960, Some(bound))));
        assert_eq!(budget.max_sessions(Some(960)), Ok((960, None)));
        let err = budget.max_sessions(Some(961)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "no room for 961 sessions, only for 960: \
             the limit on open files is 1024, and 64 are kept free"
        );

        let budget = Budget {
            descriptors: Some(1_048_576),
            ports: Some(100),
        };
        assert_eq!(
            budget.max_sessions(None),
            Ok((100, Some(Bound::Ports(100))))
        );
        let err = budget.max_sessions(Some(4096)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "no room for 4096 sessions, only for 100: the local port range has 100 ports"
        );
    }

    #[test]
    fn an_unknown_budget_checks_nothing() {
        let budget = Budget {
            descriptors: None,
            ports: None,
        };
        assert_eq!(budget.max_sessions(None), Ok((DEFAULT_MAX_SESSIONS, None)));
        assert_eq!(budget.max_sessions(Some(1 << 30)), Ok((1 << 30, None)));
        let budget = Budget {
            descriptors: Some(10),
            ports: None,
        };
        let none = budget.max_sessions(None).unwrap_err();
        assert_eq!(
            none.to_string(),
            "no room for a session: the limit on open files is 10, and 64 are kept free"
        );
    }
}
