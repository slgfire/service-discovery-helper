use sdh_proxy::capture;
use sdh_proxy::config::{self, Command};
use sdh_proxy::log::{Level, Logger};
use std::process::ExitCode;

const HELP: &str = "\nService Discovery Helper (Rust)\n\n\
Usage:\n  sudo ./sdh-proxy [-p ports-file -i interfaces-file [-d]] [-h]\n\n\
  Must run with packet capture+inject privileges (typically root)\n\n\
  -p ports-file: ports (ranges with hyphen, eg 10-50), one per line\n\
  -i interfaces-file: interface names, one per line\n\
  -c config-file: load configuration (auto-loads /etc/sdh-proxy.conf without flags)\n\
  -a : use all interfaces (ignores interface files)\n\
  -r : rate limit per source IP + destination UDP port\n\
  -t nnn : rate limiter window in ms (default 1000; implies -r)\n\
  -d : debug\n\
  -l : write RX/TX statistics to sdh.stat\n\
  -h : this help\n\n";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = match config::load(&args) {
        Ok(Command::Help) => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Ok(Command::Run(c)) => c,
        Err(e) => {
            eprintln!("sdh-proxy: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut log = Logger::new(cfg.syslog, cfg.debug);
    match capture::run(&cfg, &mut log) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log.log(Level::Error, &e);
            ExitCode::FAILURE
        }
    }
}
