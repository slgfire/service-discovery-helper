//! Per (source IPv4, UDP destination port) rate limiter. Pure, no I/O.
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub type Key = ([u8; 4], u16);

const CAPACITY: usize = 65536;

pub struct Limiter {
    timeout: Duration,
    last: HashMap<Key, Instant>,
    /// Lower bound on the oldest admit time in `last` (may be stale-early after a
    /// refresh, never late), so a full table is swept only when something could expire.
    earliest: Option<Instant>,
    sweeps: u64,
}

impl Limiter {
    pub fn new(timeout: Duration) -> Self {
        Limiter {
            timeout,
            last: HashMap::new(),
            earliest: None,
            sweeps: 0,
        }
    }

    /// First sight or elapsed >= timeout since last admit: admit and record.
    /// Denied attempts never extend the window. Active keys are never evicted;
    /// a new key at capacity is refused (O(1) unless an entry could have expired).
    pub fn admit(&mut self, key: Key, now: Instant) -> bool {
        if let Some(&t) = self.last.get(&key) {
            if now.saturating_duration_since(t) < self.timeout {
                return false;
            }
            self.last.insert(key, now); // `earliest` stays a valid lower bound
            return true;
        }
        if self.last.len() >= CAPACITY {
            let may_expire = self
                .earliest
                .is_some_and(|e| now.saturating_duration_since(e) >= self.timeout);
            if !may_expire {
                return false;
            }
            self.expire(now);
            if self.last.len() >= CAPACITY {
                return false;
            }
        }
        self.earliest = Some(self.earliest.map_or(now, |e| e.min(now)));
        self.last.insert(key, now);
        true
    }

    /// Remove entries whose window has elapsed and recompute the earliest bound.
    pub fn expire(&mut self, now: Instant) {
        self.sweeps += 1;
        let timeout = self.timeout;
        self.last
            .retain(|_, t| now.saturating_duration_since(*t) < timeout);
        self.earliest = self.last.values().min().copied();
    }

    pub fn len(&self) -> usize {
        self.last.len()
    }

    pub fn is_empty(&self) -> bool {
        self.last.is_empty()
    }

    /// Number of full-table sweeps performed (for tests/diagnostics).
    pub fn sweeps(&self) -> u64 {
        self.sweeps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn boundary_and_nonextension() {
        let t0 = Instant::now();
        let mut l = Limiter::new(S);
        let k = ([1, 2, 3, 4], 5);
        assert!(l.admit(k, t0));
        assert!(!l.admit(k, t0 + S / 2));
        assert!(!l.admit(k, t0 + S - Duration::from_nanos(1)));
        // denied above must not have extended window
        assert!(l.admit(k, t0 + S));
        assert!(!l.admit(k, t0 + S + S / 2));
        assert!(l.admit(k, t0 + S * 2));
    }

    #[test]
    fn independent_keys() {
        let t0 = Instant::now();
        let mut l = Limiter::new(S);
        assert!(l.admit(([1, 1, 1, 1], 1), t0));
        assert!(l.admit(([1, 1, 1, 1], 2), t0));
        assert!(l.admit(([1, 1, 1, 2], 1), t0));
        assert!(!l.admit(([1, 1, 1, 1], 1), t0));
    }

    #[test]
    fn expire_removes_only_elapsed() {
        let t0 = Instant::now();
        let mut l = Limiter::new(S);
        l.admit(([0; 4], 1), t0);
        l.admit(([0; 4], 2), t0 + S / 2);
        l.expire(t0 + S);
        assert_eq!(l.len(), 1);
        l.expire(t0 + S + S / 2);
        assert!(l.is_empty());
    }

    #[test]
    fn capacity() {
        let t0 = Instant::now();
        let mut l = Limiter::new(S);
        for i in 0..CAPACITY as u32 {
            assert!(l.admit((i.to_be_bytes(), 0), t0));
        }
        // full of active keys: new key refused, nothing evicted
        assert!(!l.admit(([255, 255, 255, 255], 9), t0 + S / 2));
        assert_eq!(l.len(), CAPACITY);
        assert!(!l.admit((0u32.to_be_bytes(), 0), t0 + S / 2));
        // after expiry, purge makes room
        assert!(l.admit(([255, 255, 255, 255], 9), t0 + S));
        assert_eq!(l.len(), 1);
    }

    fn full(l: &mut Limiter, t0: Instant) {
        for i in 0..CAPACITY as u32 {
            assert!(l.admit((i.to_be_bytes(), 0), t0));
        }
    }

    #[test]
    fn full_table_unknown_keys_do_not_sweep_before_expiry() {
        let t0 = Instant::now();
        let mut l = Limiter::new(S);
        full(&mut l, t0);
        for i in 0..1000u16 {
            assert!(!l.admit(([9, 9, 9, 9], i), t0 + S - Duration::from_nanos(1)));
        }
        assert_eq!(l.sweeps(), 0);
        assert_eq!(l.len(), CAPACITY);
    }

    #[test]
    fn earliest_expiry_reclaims_and_retains_active() {
        let t0 = Instant::now();
        let mut l = Limiter::new(S);
        for i in 1..CAPACITY as u32 {
            assert!(l.admit((i.to_be_bytes(), 0), t0 + S / 2));
        }
        assert!(l.admit((0u32.to_be_bytes(), 0), t0)); // oldest, fills table
        assert!(!l.admit(([9; 4], 1), t0 + S - Duration::from_nanos(1)));
        assert_eq!(l.sweeps(), 0);
        assert!(l.admit(([9; 4], 1), t0 + S)); // only oldest expired
        assert_eq!(l.sweeps(), 1);
        assert_eq!(l.len(), CAPACITY);
        // active keys retained: still denied
        assert!(!l.admit((1u32.to_be_bytes(), 0), t0 + S));
        // table full again, next expiry is t0+S/2+S: no early sweep
        assert!(!l.admit(([9; 4], 2), t0 + S + S / 4));
        assert_eq!(l.sweeps(), 1);
    }

    #[test]
    fn refreshed_earliest_no_premature_admit_no_stale_denial() {
        let t0 = Instant::now();
        let mut l = Limiter::new(S);
        let first = (0u32.to_be_bytes(), 0);
        full(&mut l, t0);
        assert!(l.admit(first, t0 + S)); // refresh the earliest key; all others expire
                                         // everyone but `first` expired at t0+S: first unknown key triggers one sweep
        assert!(l.admit(([9; 4], 1), t0 + S));
        assert_eq!(l.sweeps(), 1);
        assert_eq!(l.len(), 2);
        // refresh-only scenario: fill at t0, refresh key0 at t0+S/2? denied, so stale bound
        let mut l = Limiter::new(S);
        full(&mut l, t0);
        assert!(!l.admit(first, t0 + S / 2));
        assert!(!l.admit(([9; 4], 1), t0 + S - Duration::from_nanos(1)));
        assert_eq!(l.sweeps(), 0);
        assert!(l.admit(([9; 4], 1), t0 + S)); // actual expiry: no stale denial
    }
}
