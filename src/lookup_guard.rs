//! Keeps unknown usernames and lookup floods from reaching the hooks backend.

use std::{
    net::{IpAddr, Ipv6Addr},
    time::{Duration, Instant},
};

use ahash::HashMap;
use parking_lot::Mutex;

use crate::codec::message::attributes::PasswordAlgorithm;

// Attacker-chosen usernames and addresses must not grow the tables without bound.
const MAX_ENTRIES: usize = 10_000;

const WINDOW: Duration = Duration::from_secs(1);

// A host owns its whole IPv6 /64, so the address alone would let it dodge the limit. An IPv4
// address that a dual-stack socket reports as IPv6 keeps counting as IPv4.
fn rate_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) => Ipv6Addr::from(u128::from(ip) & (u128::MAX << 64)).into(),
        ip => ip,
    }
}

#[derive(Default)]
struct Unknown {
    md5: Option<Instant>,
    sha256: Option<Instant>,
}

impl Unknown {
    fn slot(&mut self, algorithm: PasswordAlgorithm) -> &mut Option<Instant> {
        match algorithm {
            PasswordAlgorithm::Md5 => &mut self.md5,
            PasswordAlgorithm::Sha256 => &mut self.sha256,
        }
    }

    fn live(&self, now: Instant) -> bool {
        [self.md5, self.sha256]
            .into_iter()
            .flatten()
            .any(|until| until > now)
    }
}

#[derive(Default)]
struct State {
    // Until when a username the backend refused is not asked about again.
    unknown: HashMap<String, Unknown>,
    // Lookups an address has made in its current one-second window.
    rates: HashMap<IpAddr, (Instant, u32)>,
    // A full table is swept for expired entries at most once per window, so a flood of new keys
    // cannot make every request scan it.
    unknown_swept: Option<Instant>,
    rates_swept: Option<Instant>,
}

fn sweep_due(swept: &mut Option<Instant>, now: Instant) -> bool {
    if swept.is_some_and(|it| now < it + WINDOW) {
        return false;
    }

    *swept = Some(now);
    true
}

pub struct LookupGuard {
    unknown_ttl: Duration,
    max_per_ip: u32,
    capacity: usize,
    state: Mutex<State>,
}

impl LookupGuard {
    /// A zero `unknown_ttl_secs` remembers nothing and a zero `max_per_ip` limits nothing.
    pub fn new(unknown_ttl_secs: u32, max_per_ip: u32) -> Self {
        Self::with_capacity(unknown_ttl_secs, max_per_ip, MAX_ENTRIES)
    }

    fn with_capacity(unknown_ttl_secs: u32, max_per_ip: u32, capacity: usize) -> Self {
        Self {
            unknown_ttl: Duration::from_secs(unknown_ttl_secs as u64),
            state: Mutex::default(),
            max_per_ip,
            capacity,
        }
    }

    /// Whether the backend may be asked. A username it recently refused costs no budget.
    pub fn admit(
        &self,
        ip: IpAddr,
        username: &str,
        algorithm: PasswordAlgorithm,
        now: Instant,
    ) -> bool {
        let mut state = self.state.lock();

        if !self.unknown_ttl.is_zero()
            && state
                .unknown
                .get_mut(username)
                .and_then(|it| *it.slot(algorithm))
                .is_some_and(|until| until > now)
        {
            return false;
        }

        if self.max_per_ip == 0 {
            return true;
        }

        let ip = rate_key(ip);

        if state.rates.len() >= self.capacity && !state.rates.contains_key(&ip) {
            if sweep_due(&mut state.rates_swept, now) {
                state.rates.retain(|_, (start, _)| now < *start + WINDOW);
            }

            // Too many live addresses to track: let this one through unmetered.
            if state.rates.len() >= self.capacity {
                return true;
            }
        }

        let (start, count) = state.rates.entry(ip).or_insert((now, 0));

        if now >= *start + WINDOW {
            (*start, *count) = (now, 0);
        }

        *count += 1;

        *count <= self.max_per_ip
    }

    /// The backend refused `username`: skip asking again for the TTL.
    pub fn remember_unknown(&self, username: &str, algorithm: PasswordAlgorithm, now: Instant) {
        if self.unknown_ttl.is_zero() {
            return;
        }

        let mut state = self.state.lock();

        if state.unknown.len() >= self.capacity && !state.unknown.contains_key(username) {
            if sweep_due(&mut state.unknown_swept, now) {
                state.unknown.retain(|_, it| it.live(now));
            }

            // Full of live entries: not remembering this one costs only a repeated lookup.
            if state.unknown.len() >= self.capacity {
                return;
            }
        }

        *state
            .unknown
            .entry(username.to_string())
            .or_default()
            .slot(algorithm) = Some(now + self.unknown_ttl);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MD5: PasswordAlgorithm = PasswordAlgorithm::Md5;
    const SHA256: PasswordAlgorithm = PasswordAlgorithm::Sha256;

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, last])
    }

    fn after(now: Instant, secs: u64) -> Instant {
        now + Duration::from_secs(secs)
    }

    #[test]
    fn an_unknown_username_is_not_asked_about_until_the_ttl_ends() {
        let guard = LookupGuard::new(30, 0);
        let now = Instant::now();

        assert!(guard.admit(ip(1), "ghost", MD5, now));
        guard.remember_unknown("ghost", MD5, now);

        assert!(!guard.admit(ip(1), "ghost", MD5, after(now, 29)));
        // Whoever asks, not only the address that triggered it.
        assert!(!guard.admit(ip(2), "ghost", MD5, after(now, 29)));
        assert!(guard.admit(ip(1), "ghost", MD5, after(now, 30)));
        // Other users and the other algorithm are asked as usual.
        assert!(guard.admit(ip(1), "alice", MD5, after(now, 1)));
        assert!(guard.admit(ip(1), "ghost", SHA256, after(now, 1)));
    }

    #[test]
    fn nothing_is_remembered_or_limited_by_default() {
        let guard = LookupGuard::new(0, 0);
        let now = Instant::now();

        guard.remember_unknown("ghost", MD5, now);

        for _ in 0..1000 {
            assert!(guard.admit(ip(1), "ghost", MD5, now));
        }
    }

    #[test]
    fn an_address_gets_its_lookups_per_second() {
        let guard = LookupGuard::new(0, 3);
        let now = Instant::now();

        for _ in 0..3 {
            assert!(guard.admit(ip(1), "a", MD5, now));
        }
        assert!(!guard.admit(ip(1), "b", MD5, now));
        assert!(!guard.admit(ip(1), "c", MD5, after(now, 0)));

        // Another address has its own budget; the window then starts over.
        assert!(guard.admit(ip(2), "a", MD5, now));
        assert!(guard.admit(ip(1), "a", MD5, after(now, 1)));
    }

    #[test]
    fn an_ipv6_prefix_shares_one_budget() {
        let guard = LookupGuard::new(0, 2);
        let now = Instant::now();
        let host = |last: u16| IpAddr::from([0x2001, 0xdb8, 1, 2, 0, 0, 0, last]);
        let other_prefix = IpAddr::from([0x2001, 0xdb8, 1, 3, 0, 0, 0, 1]);

        assert!(guard.admit(host(1), "a", MD5, now));
        assert!(guard.admit(host(2), "a", MD5, now));
        assert!(!guard.admit(host(3), "a", MD5, now));
        assert!(guard.admit(other_prefix, "a", MD5, now));
    }

    #[test]
    fn ipv4_clients_of_a_dual_stack_socket_keep_their_own_budget() {
        let guard = LookupGuard::new(0, 1);
        let now = Instant::now();
        let mapped = |last: u8| IpAddr::from([0, 0, 0, 0, 0, 0xffff, 0x0a00, last as u16]);

        assert!(guard.admit(mapped(1), "a", MD5, now));
        assert!(guard.admit(mapped(2), "a", MD5, now));
        assert!(!guard.admit(mapped(1), "a", MD5, now));
        // The same client, however the socket reports it.
        assert!(!guard.admit(IpAddr::from([10, 0, 0, 1]), "a", MD5, now));
    }

    #[test]
    fn a_full_table_is_swept_once_per_window() {
        let guard = LookupGuard::with_capacity(0, 1, 1);
        let now = Instant::now();
        let at = |millis: u64| now + Duration::from_millis(millis);

        assert!(guard.admit(ip(1), "a", MD5, now));
        // Full: the first miss sweeps, finds nothing expired, and goes unmetered.
        assert!(guard.admit(ip(2), "a", MD5, at(900)));

        // The first address has expired, but the sweep ran 200 ms ago, so the table stays
        // full and this address is not tracked: its second lookup is unmetered as well.
        assert!(guard.admit(ip(3), "a", MD5, at(1100)));
        assert!(guard.admit(ip(3), "a", MD5, at(1100)));

        // A window after the last sweep it is swept, and the address is tracked.
        assert!(guard.admit(ip(4), "a", MD5, at(2000)));
        assert!(!guard.admit(ip(4), "a", MD5, at(2000)));
    }

    #[test]
    fn a_remembered_refusal_costs_no_lookup_budget() {
        let guard = LookupGuard::new(30, 2);
        let now = Instant::now();

        guard.remember_unknown("ghost", MD5, now);

        for _ in 0..10 {
            assert!(!guard.admit(ip(1), "ghost", MD5, now));
        }

        assert!(guard.admit(ip(1), "alice", MD5, now));
        assert!(guard.admit(ip(1), "alice", MD5, now));
        assert!(!guard.admit(ip(1), "alice", MD5, now));
    }

    #[test]
    fn the_tables_stay_bounded() {
        let guard = LookupGuard::with_capacity(30, 1, 2);
        let now = Instant::now();

        for name in ["a", "b", "c"] {
            guard.remember_unknown(name, MD5, now);
        }

        // The third did not fit, so it is asked about again.
        assert!(!guard.admit(ip(1), "a", MD5, now));
        assert!(guard.admit(ip(2), "c", MD5, now));

        // Past the capacity of live addresses a new one goes unmetered.
        assert!(guard.admit(ip(3), "x", MD5, now));
        assert!(guard.admit(ip(4), "x", MD5, now));
        assert!(guard.admit(ip(4), "x", MD5, now));

        // Expired entries make room.
        guard.remember_unknown("d", MD5, after(now, 31));
        assert!(!guard.admit(ip(5), "d", MD5, after(now, 31)));
    }
}
