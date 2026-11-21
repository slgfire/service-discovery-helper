//! Single-thread reactor core. All I/O goes through `Io`, so it is testable
//! without libpcap, devices or signals.
use crate::config::Config;
use crate::limiter::Limiter;
use crate::log::Level;
use crate::packet::validate;
use crate::stats::Stats;
use std::io;
use std::time::{Duration, Instant};

pub const POLL_MS: i32 = 100;
pub const BATCH: usize = 32;
const EXPIRE_EVERY: Duration = Duration::from_secs(1);
const STATS_EVERY: Duration = Duration::from_secs(10);

pub struct Frame {
    pub data: Vec<u8>,
    pub wire_len: u32,
}

pub trait Io {
    /// Wait at most `timeout_ms` for any interface to become readable.
    fn poll(&mut self, timeout_ms: i32) -> io::Result<()>;
    /// Nonblocking read; `Ok(None)` when nothing is pending.
    fn read(&mut self, iface: usize) -> Result<Option<Frame>, String>;
    /// Returns bytes injected.
    fn inject(&mut self, iface: usize, frame: &[u8]) -> Result<usize, String>;
    fn now(&mut self) -> Instant;
    fn shutdown(&self) -> bool;
    fn write_stats(&mut self, text: &str) -> io::Result<()>;
    fn log(&mut self, level: Level, msg: &str);
}

struct State<'a> {
    cfg: &'a Config,
    names: &'a [String],
    limiter: Limiter,
    stats: Stats,
}

/// Run until shutdown or fatal error. Final stats flush is always attempted.
pub fn run(cfg: &Config, names: &[String], io: &mut dyn Io) -> Result<(), String> {
    let mut st = State {
        cfg,
        names,
        limiter: Limiter::new(cfg.timeout),
        stats: Stats::new(names.iter().cloned()),
    };
    let res = run_loop(&mut st, io);
    if cfg.log_stats {
        flush(&st.stats, io);
    }
    res
}

fn flush(stats: &Stats, io: &mut dyn Io) {
    if let Err(e) = io.write_stats(&stats.render()) {
        io.log(Level::Error, &format!("cannot write stats: {e}"));
    }
}

fn run_loop(st: &mut State, io: &mut dyn Io) -> Result<(), String> {
    let n = st.names.len();
    let mut start = 0;
    let mut more = false;
    let t0 = io.now();
    let (mut last_expire, mut last_stats) = (t0, t0);
    while !io.shutdown() {
        match io.poll(if more { 0 } else { POLL_MS }) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue, // loop re-checks shutdown
            Err(e) => return Err(format!("poll failed: {e}")),
        }
        more = false;
        for k in 0..n {
            let i = (start + k) % n;
            for count in 0.. {
                if io.shutdown() {
                    return Ok(());
                }
                if count == BATCH {
                    more = true;
                    break;
                }
                let f = io
                    .read(i)
                    .map_err(|e| format!("capture on {} failed: {e}", st.names[i]))?;
                match f {
                    Some(f) => process(st, io, i, &f)?,
                    None => break,
                }
            }
        }
        start = (start + 1) % n;
        let now = io.now();
        if st.cfg.rate_limit && now.saturating_duration_since(last_expire) >= EXPIRE_EVERY {
            st.limiter.expire(now);
            last_expire = now;
        }
        if st.cfg.log_stats && now.saturating_duration_since(last_stats) >= STATS_EVERY {
            flush(&st.stats, io);
            last_stats = now;
        }
    }
    Ok(())
}

fn process(st: &mut State, io: &mut dyn Io, i: usize, f: &Frame) -> Result<(), String> {
    st.stats.rx();
    let Ok(p) = validate(&f.data, f.wire_len) else {
        st.stats.drop();
        return Ok(());
    };
    let (sp, dp) = (p.source_port(), p.destination_port());
    // BPF `port` matches source OR destination; mirror that in software
    if !(st.cfg.ports.contains(sp) || st.cfg.ports.contains(dp)) {
        st.stats.drop();
        return Ok(());
    }
    st.stats.port(dp);
    if st.cfg.rate_limit {
        let now = io.now();
        if !st.limiter.admit((p.source_ip(), dp), now) {
            st.stats.drop();
            return Ok(());
        }
    }
    st.stats.iface(i);
    let out = p.forwarding_bytes(st.cfg.rewrite_broadcast);
    for j in (0..st.names.len()).filter(|&j| j != i) {
        match io.inject(j, &out) {
            Ok(n) if n == out.len() => {}
            Ok(n) => {
                return Err(format!(
                    "short injection on {}: {n} of {} bytes",
                    st.names[j],
                    out.len()
                ))
            }
            Err(e) => return Err(format!("injection on {} failed: {e}", st.names[j])),
        }
    }
    st.stats.tx();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{load, Command};
    use std::collections::VecDeque;

    #[derive(Default)]
    struct Fake {
        base: Option<Instant>,
        queues: Vec<VecDeque<Result<Frame, String>>>,
        polls: VecDeque<io::Result<()>>,
        poll_log: Vec<i32>,
        inject_res: VecDeque<Result<usize, String>>,
        injected: Vec<(usize, Vec<u8>)>,
        reads: usize,
        shutdown_after_reads: Option<usize>,
        shutdown_after_polls: Option<usize>,
        stats: Vec<String>,
        fail_stats: bool,
        /// Virtual time added on every poll (0 = frozen clock).
        poll_advance: Duration,
        clock: Duration,
        stats_at_poll: Vec<usize>,
    }

    impl Io for Fake {
        fn poll(&mut self, t: i32) -> io::Result<()> {
            self.poll_log.push(t);
            self.clock += self.poll_advance;
            self.polls.pop_front().unwrap_or(Ok(()))
        }
        fn read(&mut self, i: usize) -> Result<Option<Frame>, String> {
            match self.queues[i].pop_front() {
                None => Ok(None),
                Some(r) => {
                    self.reads += 1;
                    r.map(Some)
                }
            }
        }
        fn inject(&mut self, i: usize, f: &[u8]) -> Result<usize, String> {
            self.injected.push((i, f.to_vec()));
            self.inject_res.pop_front().unwrap_or(Ok(f.len()))
        }
        fn now(&mut self) -> Instant {
            *self.base.get_or_insert_with(Instant::now) + self.clock
        }
        fn shutdown(&self) -> bool {
            self.shutdown_after_reads.is_some_and(|n| self.reads >= n)
                || self.shutdown_after_polls.is_some_and(|n| {
                    self.poll_log.len() >= n && self.queues.iter().all(|q| q.is_empty())
                })
        }
        fn write_stats(&mut self, t: &str) -> io::Result<()> {
            self.stats.push(t.to_string());
            self.stats_at_poll.push(self.poll_log.len());
            if self.fail_stats {
                Err(io::Error::other("disk"))
            } else {
                Ok(())
            }
        }
        fn log(&mut self, _: Level, _: &str) {}
    }

    fn fake(n: usize) -> Fake {
        Fake {
            queues: (0..n).map(|_| VecDeque::new()).collect(),
            shutdown_after_polls: Some(1),
            ..Default::default()
        }
    }

    fn frame(sport: u16, dport: u16) -> Frame {
        let mut f = vec![0xff; 6];
        f.extend([2, 0, 0, 0, 0, 1, 8, 0]);
        f.extend([0x45, 0, 0, 32, 0x12, 0x34, 0x40, 0, 64, 17, 0xaa, 0xbb]);
        f.extend([192, 168, 1, 10, 192, 168, 1, 255]);
        f.extend(sport.to_be_bytes());
        f.extend(dport.to_be_bytes());
        f.extend([0, 12, 0xde, 0xad, 1, 2, 3, 4]);
        let wire_len = f.len() as u32;
        Frame { data: f, wire_len }
    }

    /// Config whitelisting only `port`, stats on.
    fn cfg(port: u16, rate_limit: bool) -> Config {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let k = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("sdh-rt-{}-{k}", std::process::id()));
        std::fs::write(&p, format!("{port}\n")).unwrap();
        let args = [
            "-p".to_string(),
            p.to_str().unwrap().to_string(),
            "-a".to_string(),
        ];
        let r = load(&args);
        let Ok(Command::Run(mut c)) = r else {
            panic!("load: {r:?}")
        };
        std::fs::remove_file(p).ok();
        c.rate_limit = rate_limit;
        c.log_stats = true;
        c
    }

    fn names(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("if{i}")).collect()
    }

    fn last_stats(io: &Fake) -> &str {
        io.stats.last().unwrap()
    }

    #[test]
    fn ingress_excluded_once_per_other_iface_tx_per_frame() {
        let mut io = fake(3);
        io.queues[1].push_back(Ok(frame(1111, 8080)));
        run(&cfg(8080, false), &names(3), &mut io).unwrap();
        let ifs: Vec<usize> = io.injected.iter().map(|x| x.0).collect();
        assert_eq!(ifs, vec![0, 2]);
        let s = last_stats(&io);
        assert!(s.contains("RX:1\nTX:1\nDROP:0\n"), "{s}");
        assert!(s.contains("if1:1\n") && s.contains("if0:0\n"), "{s}");
    }

    #[test]
    fn source_only_whitelist_counts_destination_port_limiter_off() {
        let mut io = fake(2);
        io.queues[0].push_back(Ok(frame(8080, 5353)));
        io.queues[0].push_back(Ok(frame(8080, 5353)));
        run(&cfg(8080, false), &names(2), &mut io).unwrap();
        assert_eq!(io.injected.len(), 2);
        assert!(last_stats(&io).contains("## PORT STATS\n5353:2\n"));
    }

    #[test]
    fn rejects_do_not_inject() {
        let mut io = fake(2);
        io.queues[0].push_back(Ok(frame(1, 2))); // not whitelisted
        let mut bad = frame(8080, 8080);
        bad.wire_len += 1; // wire/capture mismatch
        io.queues[0].push_back(Ok(bad));
        let mut short = frame(8080, 8080);
        short.data.truncate(20);
        short.wire_len = 20;
        io.queues[0].push_back(Ok(short));
        run(&cfg(8080, false), &names(2), &mut io).unwrap();
        assert!(io.injected.is_empty());
        let s = last_stats(&io);
        assert!(s.contains("RX:3\nTX:0\nDROP:3\n"), "{s}");
        assert!(
            !s.contains("1:") || s.contains("## PORT STATS\n## IFACE"),
            "{s}"
        );
    }

    #[test]
    fn limiter_denies_second_frame() {
        let mut io = fake(2);
        io.queues[0].push_back(Ok(frame(1, 8080)));
        io.queues[0].push_back(Ok(frame(1, 8080)));
        run(&cfg(8080, true), &names(2), &mut io).unwrap();
        assert_eq!(io.injected.len(), 1);
        let s = last_stats(&io);
        assert!(
            s.contains("RX:2\nTX:1\nDROP:1\n") && s.contains("8080:2\n"),
            "{s}"
        );
    }

    #[test]
    fn short_and_failed_injection_fatal_tx_after_all_outputs() {
        let mut io = fake(3);
        io.queues[0].push_back(Ok(frame(1, 8080)));
        io.inject_res.push_back(Ok(10));
        let e = run(&cfg(8080, false), &names(3), &mut io).unwrap_err();
        assert!(e.contains("short injection on if1"), "{e}");
        assert_eq!(io.injected.len(), 1); // stops at first failure
        assert!(last_stats(&io).contains("TX:0\n")); // final flush on error, no TX

        let mut io = fake(3);
        io.queues[0].push_back(Ok(frame(1, 8080)));
        io.inject_res.push_back(Ok(46));
        io.inject_res.push_back(Err("boom".into()));
        let e = run(&cfg(8080, false), &names(3), &mut io).unwrap_err();
        assert!(e.contains("injection on if2 failed: boom"), "{e}");
        assert!(last_stats(&io).contains("TX:0\n"));
    }

    #[test]
    fn capture_and_poll_errors_fatal_interrupt_retried() {
        let mut io = fake(2);
        io.queues[1].push_back(Err("gone".into()));
        let e = run(&cfg(8080, false), &names(2), &mut io).unwrap_err();
        assert!(e.contains("capture on if1 failed: gone"), "{e}");

        let mut io = fake(2);
        io.polls
            .push_back(Err(io::Error::from(io::ErrorKind::PermissionDenied)));
        let e = run(&cfg(8080, false), &names(2), &mut io).unwrap_err();
        assert!(e.contains("poll failed"), "{e}");
        assert_eq!(io.stats.len(), 1);

        // EINTR is retried: second poll proceeds, then shutdown
        let mut io = fake(2);
        io.shutdown_after_polls = Some(2);
        io.polls
            .push_back(Err(io::Error::from(io::ErrorKind::Interrupted)));
        run(&cfg(8080, false), &names(2), &mut io).unwrap();
        assert_eq!(io.poll_log.len(), 2);

        // EINTR with shutdown requested exits cleanly
        let mut io = fake(2);
        io.polls
            .push_back(Err(io::Error::from(io::ErrorKind::Interrupted)));
        run(&cfg(8080, false), &names(2), &mut io).unwrap();
    }

    #[test]
    fn idle_shutdown_bounded_poll() {
        let mut io = fake(2);
        io.shutdown_after_polls = Some(3);
        run(&cfg(8080, false), &names(2), &mut io).unwrap();
        assert_eq!(io.poll_log, vec![POLL_MS; 3]);
    }

    #[test]
    fn busy_shutdown_stops_mid_batch() {
        let mut io = fake(2);
        io.shutdown_after_polls = None;
        io.shutdown_after_reads = Some(5);
        for _ in 0..100 {
            io.queues[0].push_back(Ok(frame(1, 8080)));
        }
        run(&cfg(8080, false), &names(2), &mut io).unwrap();
        assert_eq!(io.reads, 5);
        assert!(last_stats(&io).contains("RX:5\n"));
    }

    #[test]
    fn batch_limited_and_fair_rotation() {
        let mut io = fake(2);
        io.shutdown_after_polls = Some(2);
        for _ in 0..40 {
            io.queues[0].push_back(Ok(frame(1, 8080)));
        }
        io.queues[1].push_back(Ok(frame(1, 8080)));
        run(&cfg(8080, false), &names(2), &mut io).unwrap();
        // round 1: 32 from if0 + 1 from if1; backlog flagged -> poll(0); round 2 drains rest
        assert_eq!(io.poll_log, vec![POLL_MS, 0]);
        assert!(last_stats(&io).contains("RX:41\n"));
    }

    #[test]
    fn stats_write_failure_not_fatal() {
        let mut io = fake(2);
        io.fail_stats = true;
        run(&cfg(8080, false), &names(2), &mut io).unwrap();
        assert_eq!(io.stats.len(), 1);
    }

    /// Drive `run_loop` directly so the limiter can be inspected afterwards.
    fn run_inspect(cfg: &Config, io: &mut Fake) -> Limiter {
        let n = names(2);
        let mut st = State {
            cfg,
            names: &n,
            limiter: Limiter::new(cfg.timeout),
            stats: Stats::new(n.iter().cloned()),
        };
        run_loop(&mut st, io).unwrap();
        st.limiter
    }

    #[test]
    fn idle_expiry_removes_entry_after_timeout() {
        let c = cfg(8080, true); // limiter timeout 1s, sweep every 1s
        for (polls, len, sweeps) in [(3, 1, 1), (5, 0, 2)] {
            let mut io = fake(2);
            io.poll_advance = Duration::from_millis(500);
            io.shutdown_after_polls = Some(polls);
            io.queues[0].push_back(Ok(frame(1, 8080)));
            let l = run_inspect(&c, &mut io);
            // last round exits at its first shutdown check; t=1.0s sweep keeps the 0.5s-old entry; t=2.0s sweep removes it
            assert_eq!((l.len(), l.sweeps()), (len, sweeps), "polls={polls}");
        }
    }

    #[test]
    fn periodic_stats_written_at_10s_separate_from_final_flush() {
        let mut io = fake(2);
        io.poll_advance = Duration::from_secs(5);
        io.shutdown_after_polls = Some(3); // now = 5s, 10s, 15s
        run(&cfg(8080, false), &names(2), &mut io).unwrap();
        // periodic write after poll 2 (10s), none at 15s, final flush after poll 3
        assert_eq!(io.stats_at_poll, vec![2, 3]);

        let mut io = fake(2);
        io.poll_advance = Duration::from_secs(5);
        io.shutdown_after_polls = Some(1); // 5s: final flush only
        run(&cfg(8080, false), &names(2), &mut io).unwrap();
        assert_eq!(io.stats_at_poll, vec![1]);
    }
}
