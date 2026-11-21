//! Legacy `sdh.stat` counters and serialization (pure; runtime does file I/O).
use std::collections::BTreeMap;
use std::fmt::Write;

pub struct Stats {
    rx: u64,
    tx: u64,
    drop: u64,
    ports: BTreeMap<u16, u64>,
    ifaces: Vec<(String, u64)>,
}

impl Stats {
    pub fn new<I: IntoIterator<Item = S>, S: Into<String>>(ifaces: I) -> Self {
        Stats {
            rx: 0,
            tx: 0,
            drop: 0,
            ports: BTreeMap::new(),
            ifaces: ifaces.into_iter().map(|n| (n.into(), 0)).collect(),
        }
    }

    /// Every captured frame.
    pub fn rx(&mut self) {
        self.rx += 1;
    }

    /// One admitted frame successfully fanned out.
    pub fn tx(&mut self) {
        self.tx += 1;
    }

    /// Dropped for validation, whitelist or limiter.
    pub fn drop(&mut self) {
        self.drop += 1;
    }

    /// Selected packet (passed validation and whitelist, which may match only the
    /// source port) counted by its destination port, before the limiter.
    pub fn port(&mut self, port: u16) {
        *self.ports.entry(port).or_insert(0) += 1;
    }

    /// Frame admitted (after limiter) from interface index `i`.
    pub fn iface(&mut self, i: usize) {
        if let Some(e) = self.ifaces.get_mut(i) {
            e.1 += 1;
        }
    }

    /// Exact legacy layout; ports ascending, zero-count ports omitted.
    pub fn render(&self) -> String {
        let mut s = String::new();
        let _ = write!(
            s,
            "## GENERAL\nRX:{}\nTX:{}\nDROP:{}\n## PORT STATS\n",
            self.rx, self.tx, self.drop
        );
        for (p, n) in &self.ports {
            let _ = writeln!(s, "{p}:{n}");
        }
        s.push_str("## IFACE STATS\n");
        for (name, n) in &self.ifaces {
            let _ = writeln!(s, "{name}:{n}");
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_snapshot() {
        let s = Stats::new(["eth0", "eth1"]);
        assert_eq!(
            s.render(),
            "## GENERAL\nRX:0\nTX:0\nDROP:0\n## PORT STATS\n## IFACE STATS\neth0:0\neth1:0\n"
        );
    }

    #[test]
    fn counted_snapshot() {
        let mut s = Stats::new(["eth0", "eth1"]);
        for _ in 0..3 {
            s.rx();
        }
        s.tx();
        s.drop();
        s.drop();
        s.port(9000);
        s.port(137);
        s.port(9000);
        s.iface(1);
        assert_eq!(
            s.render(),
            "## GENERAL\nRX:3\nTX:1\nDROP:2\n## PORT STATS\n137:1\n9000:2\n## IFACE STATS\neth0:0\neth1:1\n"
        );
    }
}
