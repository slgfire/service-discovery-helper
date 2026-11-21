//! libpcap-backed `Io`: interface setup, nonblocking reads, injection, poll, signals.
use crate::config::{Config, MAX_IFACES};
use crate::log::{Level, Logger};
use crate::runtime::{self, Frame, Io};
use pcap::{Active, Capture, Device, Direction, Error, Linktype};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::io;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

const STAT_FILE: &str = "sdh.stat";
/// Approved capture snap length (matches the C implementation).
const SNAPLEN: i32 = 1540;
const READ_TIMEOUT_MS: i32 = 100;
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

// The pcap crate (linked already) hides the raw bindings for these; declare just what we need.
extern "C" {
    fn pcap_get_selectable_fd(p: *mut c_void) -> c_int;
    fn pcap_inject(p: *mut c_void, buf: *const c_void, len: usize) -> c_int;
    fn pcap_geterr(p: *mut c_void) -> *const c_char;
}

extern "C" fn on_signal(_: c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

/// No SA_RESTART: a blocked poll() must return EINTR so shutdown is noticed.
pub(crate) fn install_signals() -> Result<(), String> {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as extern "C" fn(c_int) as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in [libc::SIGINT, libc::SIGTERM] {
            if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
                return Err(format!("sigaction failed: {}", io::Error::last_os_error()));
            }
        }
    }
    Ok(())
}

/// Setup failure: `Unsupported` (wrong link type / not selectable) may be skipped in
/// auto mode; everything else is fatal.
#[derive(Debug, PartialEq, Eq)]
enum OpenError {
    Unsupported(String),
    Fatal(String),
}

fn fd_result(fd: c_int) -> Result<RawFd, String> {
    if fd < 0 {
        Err("capture handle has no selectable file descriptor".into())
    } else {
        Ok(fd)
    }
}

/// pcap_inject returns bytes written or a negative error; short counts are preserved
/// so the runtime can reject them.
fn inject_result(r: c_int, err: impl FnOnce() -> String) -> Result<usize, String> {
    if r < 0 {
        Err(err())
    } else {
        Ok(r as usize)
    }
}

struct Opened {
    cap: Capture<Active>,
    fd: RawFd,
}

fn open_one(name: &str, bpf: &str) -> Result<Opened, OpenError> {
    let fatal = |what: &'static str| move |e: Error| OpenError::Fatal(format!("{what}: {e}"));
    let cap = Capture::from_device(name)
        .map_err(fatal("create"))?
        .promisc(true)
        .snaplen(SNAPLEN)
        .immediate_mode(true)
        .timeout(READ_TIMEOUT_MS)
        .open()
        .map_err(fatal("open"))?;
    if cap.get_datalink() != Linktype::ETHERNET {
        return Err(OpenError::Unsupported(format!(
            "unsupported link type {:?} (need Ethernet)",
            cap.get_datalink()
        )));
    }
    let mut cap = cap.setnonblock().map_err(fatal("set nonblocking"))?;
    let fd = fd_result(unsafe { pcap_get_selectable_fd(cap.as_ptr() as *mut c_void) })
        .map_err(OpenError::Unsupported)?;
    cap.direction(Direction::In)
        .map_err(fatal("set direction"))?;
    cap.filter(bpf, true).map_err(fatal("set filter"))?;
    Ok(Opened { cap, fd })
}

/// Auto selection: drop "any"/"usb", dedup (stable), reject >MAX_IFACES instead of
/// truncating, skip only `Unsupported`, empty result is an error.
fn select_auto<T>(
    devs: Vec<String>,
    mut open: impl FnMut(&str) -> Result<T, OpenError>,
    log: &mut dyn FnMut(Level, &str),
) -> Result<(Vec<String>, Vec<T>), String> {
    let mut cand: Vec<String> = Vec::new();
    for d in devs {
        if !d.contains("any") && !d.contains("usb") && !cand.contains(&d) {
            cand.push(d);
        }
    }
    if cand.len() > MAX_IFACES {
        return Err(format!(
            "{} interfaces found, limit is {MAX_IFACES}",
            cand.len()
        ));
    }
    let (mut names, mut opened) = (Vec::new(), Vec::new());
    for n in cand {
        match open(&n) {
            Ok(o) => {
                names.push(n);
                opened.push(o);
            }
            Err(OpenError::Unsupported(e)) => {
                log(Level::Notice, &format!("skipping interface {n}: {e}"))
            }
            Err(OpenError::Fatal(e)) => return Err(format!("interface {n}: {e}")),
        }
    }
    if names.is_empty() {
        return Err("no usable interfaces".into());
    }
    Ok((names, opened))
}

/// Explicit selection: every failure, including unsupported, is fatal.
fn select_explicit<T>(
    names: &[String],
    mut open: impl FnMut(&str) -> Result<T, OpenError>,
) -> Result<(Vec<String>, Vec<T>), String> {
    let mut opened = Vec::new();
    for n in names {
        match open(n) {
            Ok(o) => opened.push(o),
            Err(OpenError::Unsupported(e) | OpenError::Fatal(e)) => {
                return Err(format!("interface {n}: {e}"))
            }
        }
    }
    if opened.is_empty() {
        return Err("no interfaces configured".into());
    }
    Ok((names.to_vec(), opened))
}

pub fn run(cfg: &Config, log: &mut Logger) -> Result<(), String> {
    let bpf = format!("ether broadcast and ip and udp and ({})", cfg.ports.bpf());
    log.log(Level::Debug, &format!("Using filter:{bpf}"));
    // All interfaces are opened and configured before any processing starts.
    let (names, opened) = if cfg.use_all_interfaces {
        let devs = Device::list().map_err(|e| format!("cannot list interfaces: {e}"))?;
        let devs = devs.into_iter().map(|d| d.name).collect();
        select_auto(devs, |n| open_one(n, &bpf), &mut |l, m| log.log(l, m))?
    } else {
        select_explicit(&cfg.interfaces, |n| open_one(n, &bpf))?
    };
    install_signals()?;
    let fds = opened
        .iter()
        .map(|o| libc::pollfd {
            fd: o.fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let caps = opened.into_iter().map(|o| o.cap).collect();
    log.log(
        Level::Info,
        &format!("forwarding between: {}", names.join(", ")),
    );
    let mut io = PcapIo {
        caps,
        fds,
        names: names.clone(),
        log,
    };
    runtime::run(cfg, &names, &mut io)
}

struct PcapIo<'a> {
    caps: Vec<Capture<Active>>,
    fds: Vec<libc::pollfd>,
    names: Vec<String>,
    log: &'a mut Logger,
}

/// Poll via `sys`, then fail on POLLERR/POLLHUP/POLLNVAL even when combined with POLLIN.
/// Readiness itself is ignored: libpcap may hold buffered frames, so every iface is read.
fn do_poll(
    fds: &mut [libc::pollfd],
    names: &[String],
    timeout_ms: i32,
    sys: impl FnOnce(&mut [libc::pollfd], i32) -> io::Result<usize>,
) -> io::Result<()> {
    sys(fds, timeout_ms)?;
    for (f, n) in fds.iter().zip(names) {
        let bad = f.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL);
        if bad != 0 {
            return Err(io::Error::other(format!(
                "interface {n}: poll error flags {bad:#x}"
            )));
        }
    }
    Ok(())
}

fn sys_poll(fds: &mut [libc::pollfd], timeout_ms: i32) -> io::Result<usize> {
    let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r as usize)
    }
}

impl Io for PcapIo<'_> {
    fn poll(&mut self, timeout_ms: i32) -> io::Result<()> {
        do_poll(&mut self.fds, &self.names, timeout_ms, sys_poll)
    }

    fn read(&mut self, i: usize) -> Result<Option<Frame>, String> {
        match self.caps[i].next_packet() {
            Ok(p) => Ok(Some(Frame {
                data: p.data.to_vec(),
                wire_len: p.header.len,
            })),
            Err(Error::TimeoutExpired) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn inject(&mut self, i: usize, frame: &[u8]) -> Result<usize, String> {
        let p = self.caps[i].as_ptr() as *mut c_void;
        let r = unsafe { pcap_inject(p, frame.as_ptr() as *const c_void, frame.len()) };
        inject_result(r, || unsafe {
            let e = pcap_geterr(p);
            if e.is_null() {
                "pcap_inject failed".into()
            } else {
                CStr::from_ptr(e).to_string_lossy().into_owned()
            }
        })
    }

    fn now(&mut self) -> Instant {
        Instant::now()
    }

    fn shutdown(&self) -> bool {
        SHUTDOWN.load(Ordering::SeqCst)
    }

    fn write_stats(&mut self, text: &str) -> io::Result<()> {
        std::fs::write(STAT_FILE, text)
    }

    fn log(&mut self, level: Level, msg: &str) {
        self.log.log(level, msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{load, Command};
    use std::io::{BufRead, BufReader};
    use std::process::{Command as Proc, Stdio};
    use std::time::Duration;

    fn pfd(revents: i16) -> libc::pollfd {
        libc::pollfd {
            fd: 3,
            events: libc::POLLIN,
            revents,
        }
    }

    fn names() -> Vec<String> {
        vec!["a".into(), "b".into()]
    }

    #[test]
    fn inject_conversion() {
        assert_eq!(inject_result(60, || unreachable!()), Ok(60));
        assert_eq!(inject_result(10, || unreachable!()), Ok(10)); // short preserved
        assert_eq!(inject_result(0, || unreachable!()), Ok(0));
        assert_eq!(inject_result(-1, || "boom".into()), Err("boom".into()));
    }

    #[test]
    fn selectable_fd_conversion() {
        assert_eq!(fd_result(7), Ok(7));
        assert!(fd_result(-1).is_err());
    }

    #[test]
    fn poll_flags() {
        let mut fds = [pfd(libc::POLLIN), pfd(0)];
        assert!(do_poll(&mut fds, &names(), 100, |_, t| {
            assert_eq!(t, 100);
            Ok(1)
        })
        .is_ok());
        for flag in [libc::POLLERR, libc::POLLHUP, libc::POLLNVAL] {
            for ready in [0, libc::POLLIN] {
                let mut fds = [pfd(0), pfd(flag | ready)];
                let e = do_poll(&mut fds, &names(), 0, |_, _| Ok(1)).unwrap_err();
                assert!(e.to_string().contains("interface b"), "{e}");
            }
        }
    }

    #[test]
    fn poll_timeout_and_eintr() {
        let mut fds = [pfd(0), pfd(0)];
        assert!(do_poll(&mut fds, &names(), 5, |_, _| Ok(0)).is_ok()); // timeout
        let e = do_poll(&mut fds, &names(), 5, |_, _| {
            Err(io::Error::from(io::ErrorKind::Interrupted))
        })
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    }

    fn devs(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn auto_rejects_more_than_256() {
        let many: Vec<String> = (0..257).map(|i| format!("if{i}")).collect();
        let e = select_auto(many, |_| Ok(()), &mut |_, _| {}).unwrap_err();
        assert!(e.contains("257"), "{e}");
        let ok: Vec<String> = (0..256).map(|i| format!("if{i}")).collect();
        assert_eq!(
            select_auto(ok, |_| Ok(()), &mut |_, _| {}).unwrap().0.len(),
            256
        );
    }

    #[test]
    fn auto_dedup_stable_and_filters() {
        let (n, _) = select_auto(
            devs(&["eth1", "any", "usbmon1", "eth0", "eth1", "eth0"]),
            |_| Ok(()),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(n, ["eth1", "eth0"]);
    }

    #[test]
    fn auto_skips_unsupported_only() {
        let mut notes = Vec::new();
        let (n, _) = select_auto(
            devs(&["lo", "eth0"]),
            |n| {
                if n == "lo" {
                    Err(OpenError::Unsupported("dlt".into()))
                } else {
                    Ok(())
                }
            },
            &mut |l, m| notes.push((l, m.to_string())),
        )
        .unwrap();
        assert_eq!(n, ["eth0"]);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].0, Level::Notice);

        let e = select_auto(
            devs(&["eth0", "eth1"]),
            |n| {
                if n == "eth1" {
                    Err(OpenError::Fatal("permission denied".into()))
                } else {
                    Ok(())
                }
            },
            &mut |_, _| {},
        )
        .unwrap_err();
        assert!(
            e.contains("interface eth1") && e.contains("permission denied"),
            "{e}"
        );
    }

    #[test]
    fn auto_empty_and_all_unsupported_fail() {
        assert!(select_auto(devs(&[]), |_| Ok(()), &mut |_, _| {}).is_err());
        assert!(select_auto(devs(&["any"]), |_| Ok(()), &mut |_, _| {}).is_err());
        assert!(select_auto(
            devs(&["lo"]),
            |_| -> Result<(), _> { Err(OpenError::Unsupported("x".into())) },
            &mut |_, _| {}
        )
        .is_err());
    }

    #[test]
    fn explicit_all_failures_fatal() {
        let e = select_explicit(&devs(&["eth0"]), |_| -> Result<(), _> {
            Err(OpenError::Unsupported("dlt".into()))
        })
        .unwrap_err();
        assert!(e.contains("interface eth0"), "{e}");
        assert!(select_explicit(&devs(&[]), |_| Ok(())).is_err());
        assert_eq!(
            select_explicit(&devs(&["a", "b"]), |_| Ok(())).unwrap().0,
            ["a", "b"]
        );
    }

    /// Idle `Io` using the real installed signal handler and a real (empty) poll().
    struct IdleIo;
    impl Io for IdleIo {
        fn poll(&mut self, t: i32) -> io::Result<()> {
            do_poll(&mut [], &[], t, sys_poll)
        }
        fn read(&mut self, _: usize) -> Result<Option<Frame>, String> {
            Ok(None)
        }
        fn inject(&mut self, _: usize, f: &[u8]) -> Result<usize, String> {
            Ok(f.len())
        }
        fn now(&mut self) -> Instant {
            Instant::now()
        }
        fn shutdown(&self) -> bool {
            SHUTDOWN.load(Ordering::SeqCst)
        }
        fn write_stats(&mut self, _: &str) -> io::Result<()> {
            Ok(())
        }
        fn log(&mut self, _: Level, _: &str) {}
    }

    /// Child half: only active when spawned by `signal_shutdown` (no-op otherwise).
    #[test]
    fn signal_child() {
        if std::env::var_os("SDH_SIGNAL_CHILD").is_none() {
            return;
        }
        let Ok(Command::Run(cfg)) = load(&[
            "-p".into(),
            std::env::var("SDH_PORTS").unwrap(),
            "-a".into(),
        ]) else {
            panic!("load")
        };
        install_signals().unwrap();
        println!("READY");
        runtime::run(&cfg, &["x".to_string(), "y".to_string()], &mut IdleIo).unwrap();
    }

    #[test]
    fn signal_shutdown() {
        let ports = std::env::temp_dir().join(format!("sdh-sig-{}", std::process::id()));
        std::fs::write(&ports, "9999\n").unwrap();
        for sig in [libc::SIGINT, libc::SIGTERM] {
            let mut child = Proc::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "capture::tests::signal_child",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("SDH_SIGNAL_CHILD", "1")
                .env("SDH_PORTS", &ports)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let out = child.stdout.take().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                for l in BufReader::new(out).lines().map_while(Result::ok) {
                    // libtest prefixes "test name ... " on the same line, so match by substring
                    if l.contains("READY") {
                        tx.send(()).ok();
                    }
                }
            });
            if rx.recv_timeout(Duration::from_secs(10)).is_err() {
                child.kill().ok();
                child.wait().ok();
                panic!("signal {sig}: child never became READY");
            }
            unsafe { libc::kill(child.id() as i32, sig) };
            let start = Instant::now();
            let status = loop {
                if let Some(s) = child.try_wait().unwrap() {
                    break s;
                }
                if start.elapsed() > Duration::from_secs(5) {
                    child.kill().ok();
                    child.wait().ok();
                    panic!("signal {sig}: child did not exit");
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            assert!(status.success(), "signal {sig}: {status:?}");
        }
        std::fs::remove_file(ports).ok();
    }
}
