//! Configuration: CLI + INI parsing (port of src/config.c and the CLI in sdh-proxy.c).
//!
//! Args convention: `load` takes `argv[1..]` (program name excluded).
//! Precedence: CLI flags/list files are applied in order, then the config file
//! (`-c`, last wins, or `/etc/sdh-proxy.conf` when no ports/interfaces/`-a` were
//! given) is applied on top: its scalar settings override CLI, its lists append.
//! `use_all_interfaces` supersedes explicit interfaces at runtime (not here).
//! `-h` returns `Command::Help` immediately, ignoring the rest of the args.

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

pub const MAX_IFACES: usize = 256;
pub const MAX_PORTS: usize = 2048;
pub const DEFAULT_CONFIG_PATH: &str = "/etc/sdh-proxy.conf";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Run(Config),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Explicit interfaces, deduplicated, first-seen order.
    pub interfaces: Vec<String>,
    /// Validated ports/ranges to forward.
    pub ports: PortSet,
    /// `-a` / `auto`: runtime autodetects and ignores `interfaces`.
    pub use_all_interfaces: bool,
    /// Per source IP + destination port rate limiter (`-r`, `-t`).
    pub rate_limit: bool,
    pub timeout: Duration,
    pub rewrite_broadcast: bool,
    pub log_stats: bool,
    pub syslog: bool,
    pub debug: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            interfaces: Vec::new(),
            ports: PortSet::default(),
            use_all_interfaces: false,
            rate_limit: false,
            timeout: Duration::from_millis(1000),
            rewrite_broadcast: true,
            log_stats: false,
            syslog: false,
            debug: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    Single(u16),
    Range(u16, u16),
}

/// Set of single ports and inclusive ranges (max `MAX_PORTS` entries).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortSet {
    entries: Vec<Entry>,
}

impl PortSet {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn contains(&self, port: u16) -> bool {
        self.entries.iter().any(|e| match *e {
            Entry::Single(p) => p == port,
            Entry::Range(a, b) => a <= port && port <= b,
        })
    }

    /// libpcap expression `port N or portrange A-B or ...` (no outer parens;
    /// empty string when empty). libpcap `port`/`portrange` match source OR dest.
    pub fn bpf(&self) -> String {
        self.entries
            .iter()
            .map(|e| match *e {
                Entry::Single(p) => format!("port {p}"),
                Entry::Range(a, b) => format!("portrange {a}-{b}"),
            })
            .collect::<Vec<_>>()
            .join(" or ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    MissingValue(String),
    UnknownArgument(String),
    InvalidTimeout { location: String, value: String },
    Io { path: String, message: String },
    InvalidPort { location: String, value: String },
    InvalidInterface { location: String, value: String },
    TooManyPorts { location: String },
    TooManyInterfaces { location: String },
    Syntax { location: String, message: String },
    MissingPorts,
    MissingInterfaces,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use ConfigError::*;
        match self {
            MissingValue(flag) => write!(f, "{flag} specified, but no argument given"),
            UnknownArgument(a) => write!(f, "unknown argument: {a}"),
            InvalidTimeout { location, value } => {
                write!(
                    f,
                    "{location}: timeout must be a positive integer of ms (got {value:?})"
                )
            }
            Io { path, message } => write!(f, "cannot read {path}: {message}"),
            InvalidPort { location, value } => write!(
                f,
                "{location}: invalid port entry {value:?} (expected N or N-M, 0-65535, N<=M)"
            ),
            InvalidInterface { location, value } => {
                write!(f, "{location}: invalid interface name {value:?}")
            }
            TooManyPorts { location } => write!(f, "{location}: too many ports (max {MAX_PORTS})"),
            TooManyInterfaces { location } => {
                write!(f, "{location}: too many interfaces (max {MAX_IFACES})")
            }
            Syntax { location, message } => write!(f, "{location}: {message}"),
            MissingPorts => write!(
                f,
                "no ports specified; refusing to run to avoid a network flood"
            ),
            MissingInterfaces => write!(f, "no interfaces specified (use -i, [interfaces], or -a)"),
        }
    }
}

impl Error for ConfigError {}

/// Parse `argv[1..]` and any config file into a `Command`.
pub fn load(args: &[String]) -> Result<Command, ConfigError> {
    load_with(args, Path::new(DEFAULT_CONFIG_PATH))
}

fn load_with(args: &[String], default_path: &Path) -> Result<Command, ConfigError> {
    let mut cfg = Config::default();
    let mut config_file: Option<String> = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" => return Ok(Command::Help),
            "-p" => {
                let path = value(&mut it, "-p")?;
                let text = read(path)?;
                for (n, line) in text.lines().enumerate() {
                    add_port(&mut cfg, &format!("{path}:{}", n + 1), clean(line))?;
                }
            }
            "-i" => {
                let path = value(&mut it, "-i")?;
                let text = read(path)?;
                for (n, line) in text.lines().enumerate() {
                    add_iface(&mut cfg, &format!("{path}:{}", n + 1), clean(line))?;
                }
            }
            "-c" => config_file = Some(value(&mut it, "-c")?.clone()),
            "-t" => {
                let v = value(&mut it, "-t")?;
                cfg.timeout = parse_ms("-t", v)?;
                cfg.rate_limit = true;
            }
            "-r" => cfg.rate_limit = true,
            "-d" => cfg.debug = true,
            "-l" => cfg.log_stats = true,
            "-a" => cfg.use_all_interfaces = true,
            other => return Err(ConfigError::UnknownArgument(other.to_string())),
        }
    }

    if config_file.is_none()
        && cfg.ports.is_empty()
        && cfg.interfaces.is_empty()
        && !cfg.use_all_interfaces
    {
        match fs::metadata(default_path) {
            Ok(_) => config_file = Some(default_path.to_string_lossy().into_owned()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_err(&default_path.to_string_lossy(), e)),
        }
    }
    if let Some(path) = config_file {
        let text = read(&path)?;
        parse_ini(&mut cfg, &path, &text)?;
    }

    if cfg.ports.is_empty() {
        return Err(ConfigError::MissingPorts);
    }
    if cfg.interfaces.is_empty() && !cfg.use_all_interfaces {
        return Err(ConfigError::MissingInterfaces);
    }
    Ok(Command::Run(cfg))
}

fn value<'a>(it: &mut std::slice::Iter<'a, String>, flag: &str) -> Result<&'a String, ConfigError> {
    it.next()
        .ok_or_else(|| ConfigError::MissingValue(flag.to_string()))
}

fn io_err(path: &str, e: io::Error) -> ConfigError {
    ConfigError::Io {
        path: path.to_string(),
        message: e.to_string(),
    }
}

fn read(path: &str) -> Result<String, ConfigError> {
    fs::read_to_string(path).map_err(|e| io_err(path, e))
}

/// Strip `#` comment and surrounding whitespace.
fn clean(line: &str) -> &str {
    line.split('#').next().unwrap_or("").trim()
}

fn parse_ms(what: &str, v: &str) -> Result<Duration, ConfigError> {
    let bad = || ConfigError::InvalidTimeout {
        location: what.to_string(),
        value: v.to_string(),
    };
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    match v.parse::<u32>() {
        Ok(ms) if ms > 0 => Ok(Duration::from_millis(ms as u64)),
        _ => Err(bad()),
    }
}

fn parse_port(s: &str) -> Option<u16> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn add_port(cfg: &mut Config, loc: &str, s: &str) -> Result<(), ConfigError> {
    if s.is_empty() {
        return Ok(());
    }
    let bad = || ConfigError::InvalidPort {
        location: loc.to_string(),
        value: s.to_string(),
    };
    let entry = match s.split_once('-') {
        None => Entry::Single(parse_port(s).ok_or_else(bad)?),
        Some((a, b)) => {
            let (a, b) = (
                parse_port(a).ok_or_else(bad)?,
                parse_port(b).ok_or_else(bad)?,
            );
            if a > b {
                return Err(bad());
            }
            Entry::Range(a, b)
        }
    };
    if cfg.ports.entries.len() >= MAX_PORTS {
        return Err(ConfigError::TooManyPorts {
            location: loc.to_string(),
        });
    }
    cfg.ports.entries.push(entry);
    Ok(())
}

fn add_iface(cfg: &mut Config, loc: &str, s: &str) -> Result<(), ConfigError> {
    if s.is_empty() {
        return Ok(());
    }
    if s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ConfigError::InvalidInterface {
            location: loc.to_string(),
            value: s.to_string(),
        });
    }
    if cfg.interfaces.iter().any(|i| i == s) {
        return Ok(());
    }
    if cfg.interfaces.len() >= MAX_IFACES {
        return Err(ConfigError::TooManyInterfaces {
            location: loc.to_string(),
        });
    }
    cfg.interfaces.push(s.to_string());
    Ok(())
}

fn yes_no(loc: &str, key: &str, v: &str) -> Result<bool, ConfigError> {
    match v {
        "yes" => Ok(true),
        "no" => Ok(false),
        _ => Err(ConfigError::Syntax {
            location: loc.to_string(),
            message: format!("{key} expects yes/no"),
        }),
    }
}

fn parse_ini(cfg: &mut Config, path: &str, text: &str) -> Result<(), ConfigError> {
    #[derive(PartialEq)]
    enum Section {
        None,
        Interfaces,
        Ports,
        Settings,
    }
    let mut section = Section::None;
    for (n, raw) in text.lines().enumerate() {
        let loc = format!("{path}:{}", n + 1);
        let syn = |m: String| ConfigError::Syntax {
            location: loc.clone(),
            message: m,
        };
        let line = clean(raw);
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            section = match line {
                "[interfaces]" => Section::Interfaces,
                "[ports]" => Section::Ports,
                "[settings]" => Section::Settings,
                _ => return Err(syn(format!("unknown section: {line}"))),
            };
            continue;
        }
        match section {
            Section::None => return Err(syn(format!("data outside of section: {line}"))),
            Section::Interfaces if line == "auto" => cfg.use_all_interfaces = true,
            Section::Interfaces => add_iface(cfg, &loc, line)?,
            Section::Ports => add_port(cfg, &loc, line)?,
            Section::Settings => {
                let (key, val) = line
                    .split_once('=')
                    .map(|(k, v)| (k.trim(), v.trim()))
                    .ok_or_else(|| syn("expected key=value in [settings]".into()))?;
                match key {
                    "rate_limit" => cfg.rate_limit = yes_no(&loc, key, val)?,
                    "rate_limit_timeout" => {
                        cfg.timeout = parse_ms(&loc, val)?;
                        cfg.rate_limit = true;
                    }
                    "rewrite_broadcast" => cfg.rewrite_broadcast = yes_no(&loc, key, val)?,
                    "log_stats" => cfg.log_stats = yes_no(&loc, key, val)?,
                    "syslog" => cfg.syslog = yes_no(&loc, key, val)?,
                    "debug" => cfg.debug = yes_no(&loc, key, val)?,
                    _ => return Err(syn(format!("unknown setting: {key}"))),
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    /// Write a unique temp file, return its path.
    fn tmp(content: &str) -> String {
        let p = std::env::temp_dir().join(format!(
            "sdh-config-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        fs::write(&p, content).unwrap();
        p.to_string_lossy().into_owned()
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// Run with a nonexistent discovery path so the host /etc is never read.
    fn run(args: &[&str]) -> Result<Command, ConfigError> {
        load_with(&s(args), Path::new("/nonexistent/sdh-test.conf"))
    }

    fn cfg(args: &[&str]) -> Config {
        match run(args).unwrap() {
            Command::Run(c) => c,
            Command::Help => panic!("help"),
        }
    }

    #[test]
    fn defaults() {
        let p = tmp("80\n");
        let c = cfg(&["-p", &p, "-a"]);
        assert!(!c.rate_limit && !c.log_stats && !c.syslog && !c.debug);
        assert!(c.rewrite_broadcast);
        assert_eq!(c.timeout, Duration::from_millis(1000));
        assert!(c.use_all_interfaces && c.interfaces.is_empty());
    }

    #[test]
    fn help_immediate() {
        assert_eq!(run(&["-h"]).unwrap(), Command::Help);
        assert_eq!(run(&["-h", "--bogus"]).unwrap(), Command::Help);
        assert_eq!(run(&["-d", "-h", "-p"]).unwrap(), Command::Help);
        assert!(run(&["--bogus", "-h"]).is_err());
    }

    #[test]
    fn all_flags() {
        let p = tmp("1-3\n80 # c\n");
        let i = tmp("eth0\neth1\n");
        let c = cfg(&["-p", &p, "-i", &i, "-r", "-d", "-l", "-a"]);
        assert!(c.rate_limit && c.debug && c.log_stats && c.use_all_interfaces);
        assert_eq!(c.interfaces, s(&["eth0", "eth1"]));
        assert!(c.ports.contains(2) && c.ports.contains(80) && !c.ports.contains(4));
        assert_eq!(c.ports.bpf(), "portrange 1-3 or port 80");
    }

    #[test]
    fn timeout_flag() {
        let p = tmp("80\n");
        let c = cfg(&["-p", &p, "-a", "-t", "250"]);
        assert!(c.rate_limit);
        assert_eq!(c.timeout, Duration::from_millis(250));
        for bad in ["0", "-1", "1x", "", "99999999999", "1.5", "+5"] {
            assert!(
                matches!(
                    run(&["-p", &p, "-a", "-t", bad]),
                    Err(ConfigError::InvalidTimeout { .. })
                ),
                "{bad}"
            );
        }
        assert!(matches!(run(&["-t"]), Err(ConfigError::MissingValue(_))));
    }

    #[test]
    fn missing_values_and_unknown() {
        for f in ["-p", "-i", "-c"] {
            assert!(matches!(run(&[f]), Err(ConfigError::MissingValue(_))));
        }
        assert!(matches!(run(&["-z"]), Err(ConfigError::UnknownArgument(_))));
        assert!(matches!(
            run(&["-p", "/nonexistent/x"]),
            Err(ConfigError::Io { .. })
        ));
    }

    #[test]
    fn missing_ports_or_interfaces() {
        let p = tmp("80\n");
        let i = tmp("eth0\n");
        assert_eq!(run(&[]), Err(ConfigError::MissingPorts));
        assert_eq!(run(&["-a"]), Err(ConfigError::MissingPorts));
        assert_eq!(run(&["-i", &i]), Err(ConfigError::MissingPorts));
        assert_eq!(run(&["-p", &p]), Err(ConfigError::MissingInterfaces));
        assert!(run(&["-p", &p, "-a"]).is_ok());
    }

    #[test]
    fn lists_append_and_dedup_order() {
        let p1 = tmp("80\n");
        let p2 = tmp("81\n80\n");
        let i1 = tmp("b\na\n");
        let i2 = tmp("a\nc\nb\n");
        let c = cfg(&["-p", &p1, "-p", &p2, "-i", &i1, "-i", &i2]);
        assert_eq!(c.interfaces, s(&["b", "a", "c"]));
        assert_eq!(c.ports.len(), 3); // ports are not deduplicated
        assert_eq!(c.ports.bpf(), "port 80 or port 81 or port 80");
    }

    #[test]
    fn ini_precedence_and_append() {
        let p = tmp("80\n");
        let i = tmp("eth0\n");
        let conf = tmp(
            "[interfaces]\neth0\neth1\n[ports]\n443\n5000-5010\n\
             [settings]\nrate_limit = no\nrewrite_broadcast=no\nlog_stats=yes\nsyslog=yes\ndebug=yes\n",
        );
        // INI scalars override CLI; lists append after CLI entries.
        let c = cfg(&["-p", &p, "-i", &i, "-r", "-c", &conf]);
        assert!(!c.rate_limit);
        assert!(!c.rewrite_broadcast && c.log_stats && c.syslog && c.debug);
        assert_eq!(c.interfaces, s(&["eth0", "eth1"]));
        assert_eq!(c.ports.bpf(), "port 80 or port 443 or portrange 5000-5010");
    }

    #[test]
    fn ini_scalar_file_order() {
        let p = tmp("80\n");
        let conf = tmp(
            "[settings]\nrate_limit_timeout=500\nrate_limit=no\nsyslog=yes\nsyslog=no\ndebug=no\n",
        );
        let c = cfg(&["-p", &p, "-a", "-d", "-c", &conf]);
        assert!(!c.rate_limit); // later rate_limit=no wins
        assert_eq!(c.timeout, Duration::from_millis(500));
        assert!(!c.syslog && !c.debug);
        let conf = tmp("[settings]\nrate_limit=no\nrate_limit_timeout=700\n");
        let c = cfg(&["-p", &p, "-a", "-c", &conf]);
        assert!(c.rate_limit);
        assert_eq!(c.timeout, Duration::from_millis(700));
    }

    #[test]
    fn ini_auto() {
        let conf = tmp("[interfaces]\nauto\n[ports]\n80\n");
        let c = cfg(&["-c", &conf]);
        assert!(c.use_all_interfaces);
    }

    #[test]
    fn ini_errors() {
        // Valid prefix so a missing ports/interfaces error cannot mask the real one.
        let ok = "[ports]\n80\n[interfaces]\nauto\n";
        // (content, is_syntax, is_port, is_iface)
        let syntax = [
            "eth0\n",                       // data before section
            "[bogus]\n",                    // unknown section
            "[Ports]\n",                    // case sensitive
            "[settings]\nfoo=yes\n",        // unknown key
            "[settings]\nrate_limit=YES\n", // not lowercase
            "[settings]\nrate_limit\n",     // no '='
        ];
        for b in syntax {
            let content = if b == "eth0\n" {
                b.to_string()
            } else {
                format!("{ok}{b}")
            };
            let conf = tmp(&content);
            assert!(
                matches!(run(&["-c", &conf]), Err(ConfigError::Syntax { .. })),
                "{b:?}"
            );
        }
        for b in [
            "[settings]\nrate_limit_timeout=0\n",
            "[settings]\nrate_limit_timeout=10ms\n",
        ] {
            let conf = tmp(&format!("{ok}{b}"));
            assert!(
                matches!(run(&["-c", &conf]), Err(ConfigError::InvalidTimeout { .. })),
                "{b:?}"
            );
        }
        let conf = tmp(&format!("{ok}[ports]\n80 81\n"));
        assert!(matches!(
            run(&["-c", &conf]),
            Err(ConfigError::InvalidPort { .. })
        ));
        let conf = tmp(&format!("{ok}[interfaces]\neth0 eth1\n"));
        assert!(matches!(
            run(&["-c", &conf]),
            Err(ConfigError::InvalidInterface { .. })
        ));
    }

    #[test]
    fn cli_max_ports_plus_ini_port_rejected() {
        let many: String = (0..MAX_PORTS).map(|n| format!("{n}\n")).collect();
        let p = tmp(&many);
        let conf = tmp("[interfaces]\nauto\n[ports]\n1\n");
        assert!(matches!(
            run(&["-p", &p, "-c", &conf]),
            Err(ConfigError::TooManyPorts { .. })
        ));
    }

    #[test]
    fn repeated_c_last_wins() {
        let first = tmp("[interfaces]\nauto\n[ports]\n11\n");
        let last = tmp("[interfaces]\nauto\n[ports]\n22\n");
        let c = cfg(&["-c", &first, "-c", &last]);
        assert!(c.ports.contains(22) && !c.ports.contains(11));
    }

    #[test]
    fn long_lines_not_truncated() {
        let long = "a".repeat(600);
        let conf = tmp(&format!("[ports]\n80\n[interfaces]\n{long}\n"));
        let c = cfg(&["-c", &conf]);
        assert_eq!(c.interfaces[0].len(), 600);
    }

    #[test]
    fn port_validation() {
        let ok = |t: &str| {
            let p = tmp(t);
            run(&["-p", &p, "-a"])
        };
        assert!(ok("0\n").is_ok());
        assert!(ok("65535\n0-65535\n7-7\n").is_ok());
        for bad in [
            "65536",
            "99999999999999999999",
            "-5",
            "5-",
            "10-5",
            "1-2-3",
            "abc",
            "80 or port 1",
            "0x50",
            "+80",
            "8 0",
            "1-65536",
            "80;",
        ] {
            assert!(
                matches!(
                    ok(&format!("{bad}\n")),
                    Err(ConfigError::InvalidPort { .. })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn caps() {
        let many: String = (0..MAX_PORTS).map(|n| format!("{n}\n")).collect();
        let p = tmp(&many);
        assert_eq!(cfg(&["-p", &p, "-a"]).ports.len(), MAX_PORTS);
        let p2 = tmp(&format!("{many}1\n"));
        assert!(matches!(
            run(&["-p", &p2, "-a"]),
            Err(ConfigError::TooManyPorts { .. })
        ));
        // cap applies across files
        let one = tmp("1\n");
        assert!(matches!(
            run(&["-p", &p, "-p", &one, "-a"]),
            Err(ConfigError::TooManyPorts { .. })
        ));

        let port = tmp("80\n");
        let ifs: String = (0..MAX_IFACES).map(|n| format!("if{n}\n")).collect();
        let i = tmp(&ifs);
        assert_eq!(cfg(&["-p", &port, "-i", &i]).interfaces.len(), MAX_IFACES);
        // dups do not count toward the cap
        let dup = tmp("if0\n");
        assert!(run(&["-p", &port, "-i", &i, "-i", &dup]).is_ok());
        let extra = tmp("extra\n");
        assert!(matches!(
            run(&["-p", &port, "-i", &i, "-i", &extra]),
            Err(ConfigError::TooManyInterfaces { .. })
        ));
        // combined cap across CLI + INI
        let conf = tmp("[interfaces]\nextra\n");
        assert!(matches!(
            run(&["-p", &port, "-i", &i, "-c", &conf]),
            Err(ConfigError::TooManyInterfaces { .. })
        ));
    }

    #[test]
    fn interface_validation() {
        let port = tmp("80\n");
        let i = tmp("eth0 extra\n");
        assert!(matches!(
            run(&["-p", &port, "-i", &i]),
            Err(ConfigError::InvalidInterface { .. })
        ));
    }

    #[test]
    fn portset_semantics() {
        let mut ps = PortSet::default();
        assert_eq!(ps.bpf(), "");
        assert!(!ps.contains(0));
        ps.entries.push(Entry::Single(0));
        ps.entries.push(Entry::Range(10, 20));
        assert!(ps.contains(0) && ps.contains(10) && ps.contains(20) && !ps.contains(21));
        // `port`/`portrange` in libpcap match either source or destination.
        assert_eq!(ps.bpf(), "port 0 or portrange 10-20");
    }

    #[test]
    fn discovery() {
        let conf = tmp("[interfaces]\nauto\n[ports]\n80\n");
        let d = Path::new(&conf);
        // scalar flags alone still trigger discovery
        let c = match load_with(&s(&["-d", "-r"]), d).unwrap() {
            Command::Run(c) => c,
            _ => panic!(),
        };
        assert!(c.debug && c.rate_limit && c.ports.contains(80));
        // ports given: no discovery -> missing interfaces
        let p = tmp("81\n");
        assert_eq!(
            load_with(&s(&["-p", &p]), d),
            Err(ConfigError::MissingInterfaces)
        );
        // -a suppresses discovery
        assert_eq!(load_with(&s(&["-a"]), d), Err(ConfigError::MissingPorts));
        // explicit -c wins over discovery
        let other = tmp("[interfaces]\nauto\n[ports]\n99\n");
        match load_with(&s(&["-c", &other]), d).unwrap() {
            Command::Run(c) => assert!(c.ports.contains(99) && !c.ports.contains(80)),
            _ => panic!(),
        }
        // absent discovery file -> nothing configured
        assert_eq!(run(&["-d"]), Err(ConfigError::MissingPorts));
    }

    #[test]
    fn errors_display() {
        let e: Box<dyn Error> = Box::new(ConfigError::MissingPorts);
        assert!(!e.to_string().is_empty());
    }
}
