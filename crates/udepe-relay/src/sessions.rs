//! The session table: which flow (client, and the local address it sent to)
//! each session belongs to, which slot it occupies, whether there is room for
//! another one, overall and for the client's source, and when one has gone
//! long enough without a datagram from its client to close.
//!
//! This is bookkeeping only. It opens no sockets, never reads the clock and
//! logs nothing: the caller passes the current time in and acts on what the
//! table reports, so the table can be driven by any loop, or by a test with a
//! simulated clock.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use crate::prefix::network;
use crate::{
    DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_SESSIONS, DEFAULT_UNANSWERED_TIMEOUT, SOURCE_PREFIX_V4,
    SOURCE_PREFIX_V6,
};

/// Idle sessions are swept this many times per shorter timeout, so a session
/// outlives its timeout by at most that fraction of it.
const SWEEPS_PER_TIMEOUT: u32 = 4;

/// Keeps the sweep from spinning when the idle timeout is tiny.
const MIN_SWEEP_INTERVAL: Duration = Duration::from_millis(1);

/// One token of a source's bucket, in the units the bucket counts: with
/// `rate` tokens a second, it gains exactly `rate` units a nanosecond.
const TOKEN: u64 = 1_000_000_000;

/// Index of a session in the table. Reused after the session closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Slot(usize);

impl Slot {
    /// Returns the position of the slot in its table, counting from 0. The
    /// table only grows past its highest index when no lower slot is free.
    #[must_use]
    pub fn index(self) -> usize {
        self.0
    }
}

/// Bounds on the sessions of a table.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// How long a session that has had a reply may go without a datagram
    /// from its client before it is closed.
    pub idle_timeout: Duration,
    /// How many sessions may be open at once. Zero refuses every new one.
    pub max_sessions: usize,
    /// How long a session that has never had a reply may go without a
    /// datagram from its client before it is closed. Longer than
    /// `idle_timeout`, it has no effect.
    pub unanswered_timeout: Duration,
    /// How many sessions the clients of one source (see
    /// [`SOURCE_PREFIX_V4`] and [`SOURCE_PREFIX_V6`]) may hold at once;
    /// `None` for no bound besides `max_sessions`. Zero refuses every new
    /// session.
    pub source_sessions: Option<usize>,
    /// How many sessions the clients of one source may open per second;
    /// `None` for no bound. Each source has a bucket of at most this many
    /// tokens, so up to a second's worth may open at once; it starts full,
    /// refills continuously at this rate, and opening a session takes one
    /// token. Zero refuses every new session.
    ///
    /// The bucket is kept only while its source holds at least one session,
    /// which bounds the table's memory by `max_sessions`: a source whose
    /// sessions have all closed starts again with a full bucket.
    pub source_open_rate: Option<u32>,
}

impl Default for Limits {
    /// [`DEFAULT_IDLE_TIMEOUT`], [`DEFAULT_MAX_SESSIONS`] and
    /// [`DEFAULT_UNANSWERED_TIMEOUT`], and no bound per source.
    fn default() -> Self {
        Self {
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_sessions: DEFAULT_MAX_SESSIONS,
            unanswered_timeout: DEFAULT_UNANSWERED_TIMEOUT,
            source_sessions: None,
            source_open_rate: None,
        }
    }
}

impl Limits {
    /// The timeout of sessions that have never had a reply.
    fn unanswered(&self) -> Duration {
        self.unanswered_timeout.min(self.idle_timeout)
    }
}

/// Who sent a datagram, and to which of the relay's addresses: what a
/// session belongs to. One client socket that sends to two local addresses
/// has two sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Flow {
    /// Who sent the datagram.
    pub client: SocketAddr,
    /// The local address it was sent to; `None` where the platform does not
    /// report it. Replies leave from it, so the client sees them come from
    /// the address it contacted.
    pub local: Option<IpAddr>,
}

/// Where a datagram from a client goes, as decided by [`Sessions::route`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// The client already has a session.
    Existing(Slot),
    /// A session was opened for the client; the caller now opens its socket, or calls `abort`.
    Opened(Slot),
    /// The client has no session and none was opened; the datagram is dropped.
    Refused(Refusal),
}

/// Why [`Sessions::route`] opened no session for a new client. Where several
/// apply, the first listed here is reported.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The client's source holds [`Limits::source_sessions`] sessions.
    SourceSessions,
    /// The client's source has opened sessions faster than
    /// [`Limits::source_open_rate`] allows.
    SourceRate,
    /// The table holds [`Limits::max_sessions`] sessions.
    Full,
}

/// Sessions by [`Flow`] and by slot, at most [`Limits::max_sessions`] of
/// them, with idle expiry on a sweep schedule.
///
/// Only datagrams from the client ([`Sessions::route`]) mark a session
/// active; a reply ([`Sessions::reply`]) marks it answered. A session that
/// has never been answered closes after the shorter of
/// [`Limits::unanswered_timeout`] and [`Limits::idle_timeout`] without a
/// datagram from its client, an answered one after `idle_timeout`. So an
/// upstream that keeps sending cannot hold open the session of a client that
/// has gone, and a client that never gets an answer frees its slot early.
///
/// A session whose timeout has passed is closed by the first sweep at or
/// after that point, so it outlives its timeout by at most one sweep interval
/// (a quarter of the shorter timeout, at least 1 ms). Sweeps run on a fixed
/// grid that starts one interval after the table goes from empty to
/// non-empty, provided the caller calls [`Sessions::expire`] by
/// [`Sessions::next_deadline`].
pub struct Sessions {
    limits: Limits,
    sweep_interval: Duration,
    /// Slot of each flow's session; holds exactly the flows in `slots`.
    clients: HashMap<Flow, usize>,
    /// Sessions by slot index. An empty entry is listed in `free`.
    slots: Vec<Option<Session>>,
    /// Empty entries of `slots`, most recently freed last; reused before
    /// `slots` grows.
    free: Vec<usize>,
    /// What each source holds; exactly the sources of the flows in
    /// `clients`.
    sources: HashMap<IpAddr, Source>,
    /// When the last sweep ran, or when the table last became non-empty.
    /// Kept as a past instant so no time arithmetic can overflow.
    last_sweep: Instant,
}

struct Session {
    flow: Flow,
    /// When the client last sent a datagram.
    last_active: Instant,
    /// Whether a reply has arrived.
    answered: bool,
}

/// The sessions of one source and its bucket for opening more.
struct Source {
    /// Open sessions; at least 1.
    sessions: usize,
    /// Tokens left, in units of [`TOKEN`]; used only with a
    /// [`Limits::source_open_rate`].
    credit: u64,
    /// The time `credit` is up to date with.
    refilled: Instant,
}

impl Source {
    /// Adds what `rate` tokens a second earn from the last refill to `now`,
    /// up to a full bucket, and returns the credit.
    fn refill(&mut self, rate: u32, now: Instant) -> u64 {
        let elapsed = now.saturating_duration_since(self.refilled).as_nanos();
        let credit =
            u128::from(self.credit).saturating_add(elapsed.saturating_mul(u128::from(rate)));
        self.credit = u64::try_from(credit).unwrap_or(u64::MAX).min(bucket(rate));
        self.refilled = self.refilled.max(now);
        self.credit
    }
}

/// A full bucket for `rate` tokens a second, in units of [`TOKEN`].
fn bucket(rate: u32) -> u64 {
    u64::from(rate).saturating_mul(TOKEN)
}

/// The source of a client: its IPv4 address, or the IPv6 network its address
/// is in, as [`SOURCE_PREFIX_V4`] and [`SOURCE_PREFIX_V6`] set.
fn source(client: IpAddr) -> IpAddr {
    let client = client.to_canonical();
    let len = match client {
        IpAddr::V4(_) => SOURCE_PREFIX_V4,
        IpAddr::V6(_) => SOURCE_PREFIX_V6,
    };
    network(client, len)
}

/// Gives a closed session of `client` back to its source, dropping the
/// source once it holds none.
fn release(sources: &mut HashMap<IpAddr, Source>, client: IpAddr) {
    if let Entry::Occupied(mut entry) = sources.entry(source(client)) {
        let held = &mut entry.get_mut().sessions;
        *held = held.saturating_sub(1);
        if *held == 0 {
            entry.remove();
        }
    }
}

impl Sessions {
    /// Creates an empty table bounded by `limits`. `now` is the caller's
    /// current time.
    #[must_use]
    pub fn new(limits: Limits, now: Instant) -> Self {
        Self {
            limits,
            sweep_interval: (limits.unanswered() / SWEEPS_PER_TIMEOUT).max(MIN_SWEEP_INTERVAL),
            clients: HashMap::new(),
            slots: Vec::new(),
            free: Vec::new(),
            sources: HashMap::new(),
            last_sweep: now,
        }
    }

    /// Finds or opens the session for `flow` and marks it active at `now`.
    ///
    /// A flow that has a session always finds it, whatever the limits. A
    /// new one is refused, before anything is opened and in this order of
    /// precedence, while its source holds [`Limits::source_sessions`]
    /// sessions, while its source's bucket for [`Limits::source_open_rate`]
    /// holds less than a token, and while the table holds `max_sessions`
    /// sessions. A refusal takes no token. A session closed by expiry or
    /// `abort` makes room again. A new session takes the most recently freed
    /// slot, or a new one when none is free. Opening the first session of an
    /// empty table schedules the next sweep one interval after `now`.
    pub fn route(&mut self, flow: Flow, now: Instant) -> Route {
        if let Some(&index) = self.clients.get(&flow) {
            if let Some(Some(session)) = self.slots.get_mut(index) {
                session.last_active = now;
            }
            return Route::Existing(Slot(index));
        }
        let source = source(flow.client.ip());
        if let Some(refusal) = self.refusal(source, now) {
            return Route::Refused(refusal);
        }
        let open = self.clients.len();
        let session = Some(Session {
            flow,
            last_active: now,
            answered: false,
        });
        // Every index in `free` is in range of `slots`.
        let reused = self.free.pop().filter(|&index| index < self.slots.len());
        let index = reused.unwrap_or(self.slots.len());
        match self.slots.get_mut(index) {
            Some(slot) => *slot = session,
            None => self.slots.push(session),
        }
        self.clients.insert(flow, index);
        let cost = if self.limits.source_open_rate.is_some() {
            TOKEN
        } else {
            0
        };
        let held = self.sources.entry(source).or_insert(Source {
            sessions: 0,
            credit: self.limits.source_open_rate.map_or(0, bucket),
            refilled: now,
        });
        held.sessions += 1;
        held.credit = held.credit.saturating_sub(cost);
        if open == 0 {
            self.last_sweep = now;
        }
        Route::Opened(Slot(index))
    }

    /// Why a new session of `source` would be refused at `now`, if it would.
    /// Brings the source's bucket up to date without taking from it.
    fn refusal(&mut self, source: IpAddr, now: Instant) -> Option<Refusal> {
        let mut held = self.sources.get_mut(&source);
        let sessions = held.as_ref().map_or(0, |held| held.sessions);
        if self
            .limits
            .source_sessions
            .is_some_and(|limit| sessions >= limit)
        {
            return Some(Refusal::SourceSessions);
        }
        if let Some(rate) = self.limits.source_open_rate {
            let credit = match held.as_mut() {
                Some(held) => held.refill(rate, now),
                None => bucket(rate),
            };
            if credit < TOKEN {
                return Some(Refusal::SourceRate);
            }
        }
        (self.clients.len() >= self.limits.max_sessions).then_some(Refusal::Full)
    }

    /// Closes a session whose socket could not be opened, as if it never existed.
    ///
    /// The slot is free again and the next session opened takes it, and the
    /// session no longer counts towards its source; `expire` never reports
    /// the session. Also closes a session whose socket failed later on. A
    /// no-op when the slot holds no session.
    pub fn abort(&mut self, slot: Slot) {
        if let Some(session) = self.slots.get_mut(slot.0).and_then(Option::take) {
            self.clients.remove(&session.flow);
            release(&mut self.sources, session.flow.client.ip());
            self.free.push(slot.0);
        }
    }

    /// The flow to send a reply on, marking the session answered; None when the slot
    /// holds no session (a late event for a closed one).
    /// A reply does not postpone expiry.
    pub fn reply(&mut self, slot: Slot) -> Option<Flow> {
        let session = self.slots.get_mut(slot.0)?.as_mut()?;
        session.answered = true;
        Some(session.flow)
    }

    /// The flow of the session in `slot`, without marking it answered;
    /// None when the slot holds no session.
    pub(crate) fn flow(&self, slot: Slot) -> Option<Flow> {
        Some(self.slots.get(slot.0)?.as_ref()?.flow)
    }

    /// Closes sessions idle for at least their timeout, calling `closed` for each. Cheap to call
    /// on every turn: scans at most once per sweep interval (a quarter of the shorter timeout, at
    /// least 1 ms).
    ///
    /// Each closed session is reported exactly once, with the slot it held
    /// and its flow, in slot order. Its slot is free, and it no longer
    /// counts towards its source, once `closed` is called. Between sweeps,
    /// and while the table is empty, this does nothing.
    pub fn expire(&mut self, now: Instant, mut closed: impl FnMut(Slot, Flow)) {
        if self.clients.is_empty()
            || now.saturating_duration_since(self.last_sweep) < self.sweep_interval
        {
            return;
        }
        self.last_sweep = now;
        let (answered, unanswered) = (self.limits.idle_timeout, self.limits.unanswered());
        for (index, entry) in self.slots.iter_mut().enumerate() {
            let idle = entry.as_ref().is_some_and(|session| {
                let timeout = if session.answered {
                    answered
                } else {
                    unanswered
                };
                now.saturating_duration_since(session.last_active) >= timeout
            });
            if idle && let Some(session) = entry.take() {
                self.clients.remove(&session.flow);
                release(&mut self.sources, session.flow.client.ip());
                self.free.push(index);
                closed(Slot(index), session.flow);
            }
        }
    }

    /// How long the caller may wait before calling `expire` again; None while there are no sessions.
    ///
    /// Never more than the sweep interval; zero once a sweep is due.
    #[must_use]
    pub fn next_deadline(&self, now: Instant) -> Option<Duration> {
        let elapsed = now.saturating_duration_since(self.last_sweep);
        (!self.clients.is_empty()).then(|| self.sweep_interval.saturating_sub(elapsed))
    }

    /// Returns the number of open sessions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.clients.len()
    }

    /// Returns whether no session is open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.clients.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    /// Gives a sweep interval of 100 ms.
    const TIMEOUT: Duration = Duration::from_millis(400);

    /// `idle_timeout` for every session, answered or not, and no cap that a
    /// test reaches.
    fn limits(idle_timeout: Duration) -> Limits {
        Limits {
            idle_timeout,
            max_sessions: usize::MAX,
            unanswered_timeout: Duration::MAX,
            source_sessions: None,
            source_open_rate: None,
        }
    }
    const SWEEP: Duration = Duration::from_millis(100);

    const NOTHING: [(Slot, Flow); 0] = [];
    const NOTHING_DRIVEN: [(u64, Slot, Flow); 0] = [];

    /// The flow of a client on `port` on a platform that does not report
    /// local addresses.
    fn client(port: u16) -> Flow {
        Flow {
            client: (Ipv4Addr::LOCALHOST, port).into(),
            local: None,
        }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn opened(route: Route) -> Slot {
        match route {
            Route::Opened(slot) => slot,
            other => panic!("expected a new session, got {other:?}"),
        }
    }

    fn expired(sessions: &mut Sessions, now: Instant) -> Vec<(Slot, Flow)> {
        let mut closed = Vec::new();
        sessions.expire(now, |slot, client| closed.push((slot, client)));
        closed
    }

    /// Calls `expire` every millisecond from `from` to `to` ms after `base`
    /// inclusive, and returns each closed session with the offset it closed at.
    fn drive(sessions: &mut Sessions, base: Instant, from: u64, to: u64) -> Vec<(u64, Slot, Flow)> {
        let mut closed = Vec::new();
        for t in from..=to {
            sessions.expire(base + ms(t), |slot, client| closed.push((t, slot, client)));
        }
        closed
    }

    #[test]
    fn first_datagram_opens_and_later_ones_find_the_session() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        assert!(sessions.is_empty());

        let slot = opened(sessions.route(client(1), base));
        assert_eq!(
            sessions.route(client(1), base + ms(1)),
            Route::Existing(slot)
        );
        assert_eq!(sessions.len(), 1);
        assert!(!sessions.is_empty());
    }

    #[test]
    fn a_client_sending_to_two_local_addresses_has_two_sessions() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        let to = |local: IpAddr| Flow {
            local: Some(local),
            ..client(1)
        };
        let (one, two) = (
            to(Ipv4Addr::new(127, 0, 0, 2).into()),
            to(Ipv6Addr::LOCALHOST.into()),
        );

        let a = opened(sessions.route(one, base));
        let b = opened(sessions.route(two, base));
        assert_ne!(a, b);
        assert_eq!(sessions.route(two, base), Route::Existing(b));
        assert_eq!(sessions.len(), 2);

        assert_eq!(sessions.reply(a), Some(one));
        assert_eq!(sessions.reply(b), Some(two));
        assert_eq!(expired(&mut sessions, base + TIMEOUT), [(a, one), (b, two)]);
    }

    #[test]
    fn clients_get_different_slots() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);

        let a = opened(sessions.route(client(1), base));
        let b = opened(sessions.route(client(2), base));
        assert_ne!(a, b);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions.reply(a), Some(client(1)));
        assert_eq!(sessions.reply(b), Some(client(2)));
    }

    #[test]
    fn reply_returns_the_client_without_postponing_expiry() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        let slot = opened(sessions.route(client(1), base));

        assert_eq!(drive(&mut sessions, base, 0, 299), NOTHING_DRIVEN);
        assert_eq!(sessions.reply(slot), Some(client(1)));
        let closed = drive(&mut sessions, base, 300, 1000);
        assert_eq!(closed, [(400, slot, client(1))]);
        assert_eq!(sessions.reply(slot), None);
    }

    #[test]
    fn client_lookup_does_not_mark_the_session_answered() {
        let base = Instant::now();
        let mut sessions = Sessions::new(two_timeouts(), base);
        let slot = opened(sessions.route(client(1), base));

        assert_eq!(drive(&mut sessions, base, 0, 99), NOTHING_DRIVEN);
        assert_eq!(sessions.flow(slot), Some(client(1)));
        let closed = drive(&mut sessions, base, 100, 1000);
        assert_eq!(closed, [(200, slot, client(1))]);
        assert_eq!(sessions.flow(slot), None);
    }

    /// Sessions that never had a reply close after 200 ms without a
    /// datagram from their client, answered ones after 800 ms; sweeps run
    /// every 50 ms.
    fn two_timeouts() -> Limits {
        Limits {
            unanswered_timeout: ms(200),
            ..limits(ms(800))
        }
    }

    #[test]
    fn the_sweep_interval_follows_the_shorter_timeout() {
        let base = Instant::now();
        for (limits, sweep) in [
            (two_timeouts(), ms(50)),
            (
                Limits {
                    unanswered_timeout: ms(800),
                    ..limits(ms(200))
                },
                ms(50),
            ),
            (
                Limits {
                    unanswered_timeout: Duration::ZERO,
                    ..limits(ms(800))
                },
                ms(1),
            ),
        ] {
            let mut sessions = Sessions::new(limits, base);
            sessions.route(client(1), base);
            assert_eq!(sessions.next_deadline(base), Some(sweep), "{limits:?}");
        }
    }

    #[test]
    fn unanswered_sessions_close_at_the_short_timeout() {
        let base = Instant::now();
        let mut sessions = Sessions::new(two_timeouts(), base);
        let slot = opened(sessions.route(client(1), base));
        assert_eq!(
            drive(&mut sessions, base, 0, 1000),
            [(200, slot, client(1))]
        );
    }

    #[test]
    fn answered_sessions_close_at_the_long_timeout() {
        let base = Instant::now();
        let mut sessions = Sessions::new(two_timeouts(), base);
        let slot = opened(sessions.route(client(1), base));
        assert_eq!(drive(&mut sessions, base, 0, 9), NOTHING_DRIVEN);
        assert_eq!(sessions.reply(slot), Some(client(1)));
        let closed = drive(&mut sessions, base, 10, 1000);
        assert_eq!(closed, [(800, slot, client(1))]);
    }

    #[test]
    fn a_last_moment_reply_keeps_the_session_to_the_long_timeout() {
        let base = Instant::now();
        let mut sessions = Sessions::new(two_timeouts(), base);
        let slot = opened(sessions.route(client(1), base));
        assert_eq!(drive(&mut sessions, base, 0, 99), NOTHING_DRIVEN);
        sessions.route(client(1), base + ms(100));
        assert_eq!(drive(&mut sessions, base, 100, 298), NOTHING_DRIVEN);

        // Unanswered, it would close at 300 ms; answered, the long timeout
        // counts from the client's datagram at 100 ms.
        sessions.reply(slot);
        let closed = drive(&mut sessions, base, 299, 2000);
        assert_eq!(closed, [(900, slot, client(1))]);
    }

    #[test]
    fn replies_alone_never_postpone_expiry() {
        let base = Instant::now();
        let mut sessions = Sessions::new(two_timeouts(), base);
        let slot = opened(sessions.route(client(1), base));

        let mut closed_at = None;
        for t in 0..=2000 {
            let now = base + ms(t);
            sessions.reply(slot);
            sessions.expire(now, |_, _| closed_at = closed_at.or(Some(t)));
        }
        assert_eq!(closed_at, Some(800));
    }

    #[test]
    fn a_long_unanswered_timeout_behaves_as_the_idle_timeout() {
        let base = Instant::now();
        let limits = Limits {
            unanswered_timeout: Duration::from_secs(10),
            ..limits(TIMEOUT)
        };
        let mut sessions = Sessions::new(limits, base);
        let slot = opened(sessions.route(client(1), base));
        assert_eq!(sessions.next_deadline(base), Some(SWEEP));
        assert_eq!(
            drive(&mut sessions, base, 0, 1000),
            [(400, slot, client(1))]
        );
    }

    #[test]
    fn a_full_table_refuses_new_clients_only() {
        let base = Instant::now();
        let limits = Limits {
            max_sessions: 2,
            ..limits(TIMEOUT)
        };
        let mut sessions = Sessions::new(limits, base);
        let a = opened(sessions.route(client(1), base));
        assert_eq!(sessions.route(client(1), base), Route::Existing(a));
        let b = opened(sessions.route(client(2), base + ms(100)));

        for t in [100, 110, 120] {
            let now = base + ms(t);
            assert_eq!(
                sessions.route(client(3), now),
                Route::Refused(Refusal::Full)
            );
            assert_eq!(sessions.route(client(2), now), Route::Existing(b));
            assert_eq!(sessions.len(), 2);
        }

        // Expiry makes room: `a` closes at 400 ms, `b` is still open.
        assert_eq!(expired(&mut sessions, base + ms(400)), [(a, client(1))]);
        assert_eq!(sessions.route(client(3), base + ms(400)), Route::Opened(a));
        assert_eq!(
            sessions.route(client(4), base + ms(400)),
            Route::Refused(Refusal::Full)
        );

        // So does an abort.
        sessions.abort(a);
        assert_eq!(sessions.route(client(4), base + ms(401)), Route::Opened(a));
        assert_eq!(sessions.len(), 2);
    }

    #[test]
    fn a_table_without_room_refuses_everyone() {
        let base = Instant::now();
        let limits = Limits {
            max_sessions: 0,
            ..limits(TIMEOUT)
        };
        let mut sessions = Sessions::new(limits, base);
        assert_eq!(
            sessions.route(client(1), base),
            Route::Refused(Refusal::Full)
        );
        assert!(sessions.is_empty());
        assert_eq!(sessions.next_deadline(base), None);
    }

    #[test]
    fn default_limits_use_the_crate_defaults() {
        let limits = Limits::default();
        assert_eq!(limits.idle_timeout, DEFAULT_IDLE_TIMEOUT);
        assert_eq!(limits.max_sessions, DEFAULT_MAX_SESSIONS);
        assert_eq!(limits.unanswered_timeout, DEFAULT_UNANSWERED_TIMEOUT);
    }

    #[test]
    fn slots_without_a_session_are_ignored() {
        let base = Instant::now();
        let mut other = Sessions::new(limits(TIMEOUT), base);
        for port in 1..=3 {
            other.route(client(port), base);
        }
        let out_of_range = opened(other.route(client(4), base));

        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        let slot = opened(sessions.route(client(1), base));
        assert_eq!(sessions.reply(out_of_range), None);
        sessions.abort(out_of_range);
        assert_eq!(sessions.len(), 1);

        sessions.abort(slot);
        assert_eq!(sessions.reply(slot), None);
        sessions.abort(slot);
        assert!(sessions.is_empty());
    }

    #[test]
    fn sessions_expire_at_the_first_sweep_after_the_timeout() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        // Sweeps run at 100, 200, ... ms: one interval after the first open.
        let a = opened(sessions.route(client(1), base));
        let mut closed = drive(&mut sessions, base, 0, 29);
        let b = opened(sessions.route(client(2), base + ms(30)));
        // `b` reaches its timeout at 430 ms, between two sweeps.
        closed.extend(drive(&mut sessions, base, 30, 1000));
        assert_eq!(closed, [(400, a, client(1)), (500, b, client(2))]);
    }

    #[test]
    fn sessions_never_outlive_the_timeout_by_more_than_one_sweep() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        let mut opened_at = HashMap::new();
        let mut closed = Vec::new();
        for (port, t) in (1..).zip(0..1000) {
            let now = base + ms(t);
            if t < 200 && t % 7 == 0 {
                opened(sessions.route(client(port), now));
                opened_at.insert(client(port), t);
            }
            sessions.expire(now, |_, client| closed.push((t, client)));
        }

        assert_eq!(closed.len(), opened_at.len());
        for (t, client) in closed {
            let idle = ms(t - opened_at[&client]);
            assert!(idle >= TIMEOUT, "{client:?} closed after {idle:?}");
            assert!(idle <= TIMEOUT + SWEEP, "{client:?} closed after {idle:?}");
        }
    }

    #[test]
    fn only_client_datagrams_postpone_expiry() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        let from_client = opened(sessions.route(client(1), base));
        let to_client = opened(sessions.route(client(2), base));

        assert_eq!(drive(&mut sessions, base, 0, 349), NOTHING_DRIVEN);
        let now = base + ms(350);
        assert_eq!(sessions.route(client(1), now), Route::Existing(from_client));
        assert_eq!(sessions.reply(to_client), Some(client(2)));
        let closed = drive(&mut sessions, base, 350, 1000);
        assert_eq!(
            closed,
            [(400, to_client, client(2)), (800, from_client, client(1))]
        );
    }

    #[test]
    fn expire_reports_each_session_once_and_does_nothing_between_sweeps() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        let a = opened(sessions.route(client(1), base));
        let b = opened(sessions.route(client(2), base + ms(20)));

        assert_eq!(expired(&mut sessions, base + ms(400)), [(a, client(1))]);
        assert_eq!(expired(&mut sessions, base + ms(400)), NOTHING);
        // `b` is past its timeout, but the next sweep is not due until 500 ms.
        assert_eq!(expired(&mut sessions, base + ms(450)), NOTHING);
        assert_eq!(sessions.len(), 1);
        assert_eq!(expired(&mut sessions, base + ms(500)), [(b, client(2))]);
        assert_eq!(expired(&mut sessions, base + ms(5000)), NOTHING);
        assert!(sessions.is_empty());
    }

    #[test]
    fn next_deadline_counts_down_to_the_next_sweep() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        assert_eq!(sessions.next_deadline(base), None);

        sessions.route(client(1), base);
        assert_eq!(sessions.next_deadline(base), Some(SWEEP));
        assert_eq!(sessions.next_deadline(base + ms(30)), Some(ms(70)));
        assert_eq!(sessions.next_deadline(base + ms(100)), Some(Duration::ZERO));
        assert_eq!(sessions.next_deadline(base + ms(250)), Some(Duration::ZERO));
        sessions.expire(base + ms(250), |_, _| {});
        assert_eq!(sessions.next_deadline(base + ms(250)), Some(SWEEP));

        for t in 250..=700 {
            let deadline = sessions.next_deadline(base + ms(t));
            assert!(
                deadline.is_none_or(|d| d <= SWEEP),
                "{deadline:?} at {t} ms"
            );
            sessions.expire(base + ms(t), |_, _| {});
        }
        assert_eq!(sessions.next_deadline(base + ms(700)), None);
    }

    #[test]
    fn first_sweep_is_one_interval_after_the_table_fills() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        let long_after = base + Duration::from_secs(3600);

        sessions.route(client(1), long_after);
        assert_eq!(sessions.next_deadline(long_after), Some(SWEEP));
        assert_eq!(expired(&mut sessions, long_after + ms(99)), NOTHING);
        assert_eq!(sessions.next_deadline(long_after + ms(99)), Some(ms(1)));

        // Empty again after an expiry, then refilled much later.
        assert_eq!(expired(&mut sessions, long_after + TIMEOUT).len(), 1);
        let refill = long_after + Duration::from_secs(60);
        sessions.route(client(2), refill);
        assert_eq!(sessions.next_deadline(refill), Some(SWEEP));
        assert_eq!(expired(&mut sessions, refill + ms(99)), NOTHING);
    }

    #[test]
    fn freed_slots_are_reused_most_recent_first() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        let slots: Vec<Slot> = (1..=3)
            .map(|port| opened(sessions.route(client(port), base)))
            .collect();
        assert_eq!(
            slots.iter().map(|s| s.index()).collect::<Vec<_>>(),
            [0, 1, 2]
        );

        // Slots 1 and 2 close at 400 ms, slot 0 later at 500 ms.
        sessions.route(client(1), base + ms(50));
        assert_eq!(expired(&mut sessions, base + ms(400)).len(), 2);
        assert_eq!(expired(&mut sessions, base + ms(500)).len(), 1);

        let reused: Vec<usize> = (4..=7)
            .map(|port| opened(sessions.route(client(port), base + ms(600))).index())
            .collect();
        assert_eq!(reused, [0, 2, 1, 3]);
    }

    #[test]
    fn abort_removes_a_new_session_completely() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        let kept = opened(sessions.route(client(1), base));

        let aborted = opened(sessions.route(client(2), base));
        sessions.abort(aborted);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions.reply(aborted), None);
        let now = base + ms(10);
        assert_eq!(sessions.route(client(2), now), Route::Opened(aborted));
        sessions.abort(aborted);
        assert_eq!(opened(sessions.route(client(3), now)), aborted);
        sessions.abort(aborted);

        let closed = drive(&mut sessions, base, 10, 1000);
        assert_eq!(closed, [(400, kept, client(1))]);
    }

    #[test]
    fn abort_of_the_only_session_empties_the_table() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        let slot = opened(sessions.route(client(1), base));
        sessions.abort(slot);

        assert!(sessions.is_empty());
        assert_eq!(sessions.next_deadline(base), None);
        assert_eq!(drive(&mut sessions, base, 0, 1000), NOTHING_DRIVEN);
        assert_eq!(opened(sessions.route(client(1), base + ms(1001))), slot);
    }

    #[test]
    fn tiny_timeouts_sweep_at_most_once_per_millisecond() {
        let cases = [
            (Duration::ZERO, 1),
            (Duration::from_nanos(1), 1),
            (ms(1), 1),
            (ms(3), 3),
        ];
        for (timeout, closes_at) in cases {
            let base = Instant::now();
            let mut sessions = Sessions::new(limits(timeout), base);
            let slot = opened(sessions.route(client(1), base));

            assert_eq!(sessions.next_deadline(base), Some(ms(1)), "{timeout:?}");
            assert_eq!(expired(&mut sessions, base), NOTHING, "{timeout:?}");
            let half = base + Duration::from_micros(500);
            assert_eq!(expired(&mut sessions, half), NOTHING, "{timeout:?}");
            let closed = drive(&mut sessions, base, 1, 10);
            assert_eq!(closed, [(closes_at, slot, client(1))], "{timeout:?}");
        }
    }

    #[test]
    fn huge_timeouts_do_not_overflow() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(Duration::MAX), base);
        let slot = opened(sessions.route(client(1), base));

        let elapsed = Duration::from_secs(1_000_000);
        let later = base + elapsed;
        let deadline = (Duration::MAX / SWEEPS_PER_TIMEOUT).saturating_sub(elapsed);
        assert_eq!(sessions.next_deadline(later), Some(deadline));
        assert_eq!(expired(&mut sessions, later), NOTHING);
        assert_eq!(sessions.reply(slot), Some(client(1)));
    }

    #[test]
    fn a_client_returning_after_expiry_gets_a_new_session() {
        let base = Instant::now();
        let mut sessions = Sessions::new(limits(TIMEOUT), base);
        opened(sessions.route(client(1), base));
        assert_eq!(expired(&mut sessions, base + TIMEOUT).len(), 1);

        assert!(matches!(
            sessions.route(client(1), base + TIMEOUT + ms(1)),
            Route::Opened(_)
        ));
        assert_eq!(sessions.len(), 1);
    }

    /// The flow of a client at `addr` on `port`.
    fn from(addr: &str, port: u16) -> Flow {
        let addr: IpAddr = addr.parse().unwrap_or_else(|err| panic!("{addr}: {err}"));
        Flow {
            client: (addr, port).into(),
            local: None,
        }
    }

    /// At most `cap` sessions per source, and no other bound a test reaches.
    fn per_source(cap: Option<usize>, rate: Option<u32>) -> Limits {
        Limits {
            source_sessions: cap,
            source_open_rate: rate,
            ..limits(TIMEOUT)
        }
    }

    fn refused(refusal: Refusal) -> Route {
        Route::Refused(refusal)
    }

    #[test]
    fn the_source_cap_counts_sessions_per_source_not_per_flow() {
        let base = Instant::now();
        let mut sessions = Sessions::new(per_source(Some(2), None), base);
        let at = |sessions: &mut Sessions, addr, port| sessions.route(from(addr, port), base);

        // Two ports of one IPv4 address share it; another address does not.
        opened(at(&mut sessions, "192.0.2.1", 1));
        opened(at(&mut sessions, "192.0.2.1", 2));
        assert_eq!(
            at(&mut sessions, "192.0.2.1", 3),
            refused(Refusal::SourceSessions)
        );
        opened(at(&mut sessions, "192.0.2.2", 1));
        // So do the same client contacting another local address, and the
        // address mapped into IPv6.
        let elsewhere = Flow {
            local: Some(Ipv4Addr::new(198, 51, 100, 1).into()),
            ..from("192.0.2.1", 1)
        };
        assert_eq!(
            sessions.route(elsewhere, base),
            refused(Refusal::SourceSessions)
        );
        assert_eq!(
            at(&mut sessions, "::ffff:192.0.2.1", 4),
            refused(Refusal::SourceSessions)
        );

        // Two addresses of one IPv6 /64 share it; the neighbouring /64s do not.
        opened(at(&mut sessions, "2001:db8:0:1::1", 1));
        opened(at(&mut sessions, "2001:db8:0:1:ffff:ffff:ffff:ffff", 1));
        assert_eq!(
            at(&mut sessions, "2001:db8:0:1::2", 1),
            refused(Refusal::SourceSessions)
        );
        opened(at(&mut sessions, "2001:db8:0:0:ffff:ffff:ffff:ffff", 1));
        opened(at(&mut sessions, "2001:db8:0:2::", 1));
        assert_eq!(sessions.len(), 7);
    }

    #[test]
    fn a_source_reuses_what_expiry_or_abort_frees() {
        let base = Instant::now();
        let mut sessions = Sessions::new(per_source(Some(1), None), base);
        let a = opened(sessions.route(client(1), base));
        assert_eq!(
            sessions.route(client(2), base),
            refused(Refusal::SourceSessions)
        );

        sessions.abort(a);
        let b = opened(sessions.route(client(2), base));
        assert_eq!(
            sessions.route(client(1), base),
            refused(Refusal::SourceSessions)
        );

        assert_eq!(expired(&mut sessions, base + TIMEOUT), [(b, client(2))]);
        opened(sessions.route(client(1), base + TIMEOUT));
    }

    #[test]
    fn the_open_rate_lets_a_second_s_worth_through_then_one_per_interval() {
        let base = Instant::now();
        let mut sessions = Sessions::new(per_source(None, Some(4)), base);
        let mut port = 0;
        let mut open = |sessions: &mut Sessions, now: Instant| {
            port += 1;
            sessions.route(client(port), now)
        };

        for _ in 0..4 {
            opened(open(&mut sessions, base));
        }
        assert_eq!(open(&mut sessions, base), refused(Refusal::SourceRate));

        let interval = ms(250);
        let just_before = base + Duration::from_nanos(249_999_999);
        assert_eq!(
            open(&mut sessions, just_before),
            refused(Refusal::SourceRate)
        );
        opened(open(&mut sessions, base + interval));
        assert_eq!(
            open(&mut sessions, base + interval),
            refused(Refusal::SourceRate)
        );

        // A long quiet period banks a second's worth, no more.
        let later = base + Duration::from_secs(3600);
        for _ in 0..4 {
            opened(open(&mut sessions, later));
        }
        assert_eq!(open(&mut sessions, later), refused(Refusal::SourceRate));
        assert_eq!(sessions.len(), 9);
    }

    #[test]
    fn refusals_take_no_token() {
        let base = Instant::now();

        // Refused while the bucket refills: the refill still counts.
        let mut sessions = Sessions::new(per_source(None, Some(1)), base);
        opened(sessions.route(client(1), base));
        for t in [100, 500, 999] {
            assert_eq!(
                sessions.route(client(2), base + ms(t)),
                refused(Refusal::SourceRate)
            );
        }
        opened(sessions.route(client(2), base + ms(1000)));

        // Refused for a full table: the token stays.
        let limits = Limits {
            max_sessions: 2,
            ..per_source(None, Some(2))
        };
        let mut sessions = Sessions::new(limits, base);
        opened(sessions.route(client(1), base));
        let other = opened(sessions.route(from("192.0.2.1", 1), base));
        for _ in 0..3 {
            assert_eq!(sessions.route(client(2), base), refused(Refusal::Full));
        }
        sessions.abort(other);
        opened(sessions.route(client(2), base));

        // Refused for the cap: the tokens stay.
        let mut sessions = Sessions::new(per_source(Some(2), Some(3)), base);
        opened(sessions.route(client(1), base));
        let b = opened(sessions.route(client(2), base));
        let later = base + Duration::from_secs(1);
        for _ in 0..3 {
            assert_eq!(
                sessions.route(client(3), later),
                refused(Refusal::SourceSessions)
            );
        }
        sessions.abort(b);
        opened(sessions.route(client(3), later));
    }

    #[test]
    fn the_most_specific_refusal_wins() {
        let base = Instant::now();
        let limits = |cap| Limits {
            max_sessions: 2,
            ..per_source(Some(cap), Some(1))
        };

        // Over the cap, out of tokens and full: the cap is reported.
        let mut sessions = Sessions::new(limits(1), base);
        opened(sessions.route(client(1), base));
        opened(sessions.route(from("192.0.2.1", 1), base));
        assert_eq!(
            sessions.route(client(2), base),
            refused(Refusal::SourceSessions)
        );

        // Out of tokens and full: the rate.
        let mut sessions = Sessions::new(limits(2), base);
        opened(sessions.route(client(1), base));
        opened(sessions.route(from("192.0.2.1", 1), base));
        assert_eq!(
            sessions.route(client(2), base),
            refused(Refusal::SourceRate)
        );

        // Only full: the table.
        assert_eq!(
            sessions.route(from("192.0.2.2", 1), base),
            refused(Refusal::Full)
        );
        assert_eq!(
            sessions.route(client(2), base + ms(1000)),
            refused(Refusal::Full)
        );
    }

    #[test]
    fn existing_flows_route_whatever_the_limits() {
        let base = Instant::now();
        let mut sessions = Sessions::new(per_source(Some(1), Some(1)), base);
        let a = opened(sessions.route(client(1), base));
        assert_eq!(
            sessions.route(client(2), base),
            refused(Refusal::SourceSessions)
        );
        for t in 0..5 {
            assert_eq!(sessions.route(client(1), base + ms(t)), Route::Existing(a));
        }

        let mut sessions = Sessions::new(per_source(Some(2), Some(1)), base);
        let a = opened(sessions.route(client(1), base));
        assert_eq!(
            sessions.route(client(2), base),
            refused(Refusal::SourceRate)
        );
        for t in 0..5 {
            assert_eq!(sessions.route(client(1), base + ms(t)), Route::Existing(a));
        }
    }

    #[test]
    fn a_source_without_sessions_starts_with_a_full_bucket() {
        let base = Instant::now();
        let mut sessions = Sessions::new(per_source(None, Some(2)), base);
        let a = opened(sessions.route(client(1), base));
        let b = opened(sessions.route(client(2), base));
        assert_eq!(
            sessions.route(client(3), base),
            refused(Refusal::SourceRate)
        );

        // Closed by abort, the source is forgotten: two opens at once again.
        sessions.abort(a);
        sessions.abort(b);
        assert!(sessions.sources.is_empty());
        opened(sessions.route(client(3), base));
        opened(sessions.route(client(4), base));
        assert_eq!(
            sessions.route(client(5), base),
            refused(Refusal::SourceRate)
        );

        // Closed by expiry, likewise, although 400 ms of refill would only
        // have earned 0.8 of a token.
        assert_eq!(expired(&mut sessions, base + TIMEOUT).len(), 2);
        assert!(sessions.sources.is_empty());
        opened(sessions.route(client(5), base + TIMEOUT));
        opened(sessions.route(client(6), base + TIMEOUT));
        assert_eq!(
            sessions.route(client(7), base + TIMEOUT),
            refused(Refusal::SourceRate)
        );
    }

    #[test]
    fn zero_per_source_refuses_every_new_session() {
        let base = Instant::now();
        for (limits, refusal) in [
            (per_source(Some(0), None), Refusal::SourceSessions),
            (per_source(None, Some(0)), Refusal::SourceRate),
        ] {
            let mut sessions = Sessions::new(limits, base);
            assert_eq!(sessions.route(client(1), base), refused(refusal));
            assert_eq!(
                sessions.route(client(1), base + Duration::from_secs(3600)),
                refused(refusal)
            );
            assert!(sessions.is_empty());
            assert!(sessions.sources.is_empty());
        }
    }

    #[test]
    fn default_limits_bound_no_source() {
        let limits = Limits::default();
        assert_eq!(
            (limits.source_sessions, limits.source_open_rate),
            (None, None)
        );
    }
}
