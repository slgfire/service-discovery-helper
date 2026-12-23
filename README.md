<div align="center">
  <img src="logo.svg" alt="service-discovery-helper" width="256"/>

  [![Build](https://img.shields.io/github/actions/workflow/status/slgfire/service-discovery-helper/ci.yml?branch=master)](https://github.com/slgfire/service-discovery-helper/actions)
  [![Release](https://img.shields.io/github/v/release/slgfire/service-discovery-helper)](https://github.com/slgfire/service-discovery-helper/releases)
  [![License](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

  **📡 UDP broadcast forwarder that makes game server discovery work across VLANs — built for LAN parties**

  [Releases](https://github.com/slgfire/service-discovery-helper/releases) · [Game Compatibility](GAMES.md)
</div>

---

## Overview

Running a LAN party with hundreds of PCs on one broadcast domain doesn't scale. The solution is VLANs — but then game server discovery breaks, because UDP broadcasts don't cross VLAN boundaries.

**service-discovery-helper** (SDH) fixes this. It listens for UDP broadcasts on whitelisted ports and retransmits them across your network interfaces. Game clients send discovery broadcasts, SDH forwards them to every other VLAN, and servers respond directly via unicast. Your game traffic stays untouched.

## ✨ Features

- **Selective forwarding** — only whitelisted UDP ports are forwarded, no accidental DHCP or SSDP leaks
- **Rate limiting** — optional per-source-IP+port rate limiter prevents broadcast storms and loops
- **Directed broadcast rewriting** — subnet-directed broadcasts (e.g. `10.0.0.255`) are rewritten to the global broadcast address (`255.255.255.255`) on forwarded packets, so they are accepted on VLANs with different subnets
- **64-bit architectures** — pre-built Rust binaries for x86_64 and ARM64 (aarch64, e.g. Raspberry Pi 4/5 with a 64-bit OS); 32-bit ARM is no longer built
- **Auto-detect interfaces** — use `-a` to listen on all available network interfaces
- **Stat logging** — optional packet statistics to file for InfluxDB ingestion
- **Lightweight** — single binary; the prebuilt release needs glibc 2.36+, `libpcap.so.0.8` and `libgcc_s.so.1` at runtime

## 🚀 Quick Start

### Pre-built binaries

Download from the [Releases page](https://github.com/slgfire/service-discovery-helper/releases):

| File | Architecture |
|------|-------------|
| `sdh-proxy-linux-x86_64.tar.gz` | Linux x86_64 (64-bit) |
| `sdh-proxy-linux-aarch64.tar.gz` | Linux ARM64 (Raspberry Pi 4/5, 64-bit OS) |

```bash
tar xzf sdh-proxy-linux-*.tar.gz
sudo ./deploy/install.sh          # guided setup: binary, config, systemd
```

The installer detects your interfaces, lets you pick game ports, generates
`/etc/sdh-proxy.conf` and sets up the systemd service. It installs the
libpcap runtime automatically if it is missing.

Prefer running it manually?

```bash
sudo apt install libpcap0.8 libgcc-s1   # runtime dependencies (Debian/Ubuntu package names)
sudo ./sdh-proxy -p config/ports -i config/interfaces -r
```

### Build from source

The default build is the Rust implementation (binary `sdh-proxy`). It needs a Rust toolchain, a C compiler/linker and the libpcap development package at build time. Prebuilt release binaries are built in `rust:1-bookworm` for 64-bit x86_64 and aarch64 only and are meant for Debian bookworm-compatible systems: glibc 2.36 or newer (a conservative baseline), dynamically linked against `libpcap.so.0.8` and `libgcc_s.so.1` (Debian packages `libpcap0.8` and `libgcc-s1`). Other libpcap builds or sonames are not promised to work; build from source there.

```bash
sudo apt install build-essential libpcap-dev
cargo build --locked --release
cp target/release/sdh-proxy .     # the installer expects ./sdh-proxy
sudo ./deploy/install.sh          # picks up the binary you just built
# — or run it directly:
sudo ./sdh-proxy -p config/ports -i config/interfaces -r
```

Tests: `cargo test --locked --all-targets` (needs libpcap-dev) and
`cargo test --locked --all-targets --no-default-features` (core and reactor logic only, no libpcap linked).

End-to-end test with real packets (Linux, root, needs `iproute2`, `ethtool`, `tcpdump`, `python3`):
`sudo tests/e2e/e2e.sh target/release/sdh-proxy`. It builds a router namespace with three client
subnets on veth pairs (like VLANs) and checks forwarding, port whitelist, broadcast rewrite,
rate limiting, statistics and SIGTERM shutdown. CI runs it on every build.

The original C sources (`src/`, `lib/`, `Makefile`) are kept for history. `make` still builds that C version but is not the default build and is not what CI or releases ship.

## ⚙️ Usage

```
sudo ./sdh-proxy [-p ports-file] [-i interfaces-file] [-a] [-r] [-t ms] [-l] [-d] [-h]
```

| Flag | Description |
|------|-------------|
| `-p <file>` | Port whitelist file (can be specified multiple times) |
| `-i <file>` | Interface list file (can be specified multiple times) |
| `-a` | Auto-detect and use all interfaces |
| `-r` | Enable rate limiting per source IP + destination port |
| `-t <ms>` | Rate limiter timeout in ms (default: 1000, implies `-r`) |
| `-c <file>` | Load configuration from file (auto-loads `/etc/sdh-proxy.conf` if no flags given) |
| `-l` | Enable stat logging to `sdh.stat` |
| `-d` | Debug output |
| `-h` | Show help |

### Configuration files

**`ports`** — one port or port range per line, `#` for comments:

```
# Source Engine (TF2, CS:GO, etc.)
27015-27020

# Warcraft 3
6112
```

**`interfaces`** — one interface name per line:

```
eth0
eth0.100
eth0.101
```

See [GAMES.md](GAMES.md) for a full list of tested games and their discovery ports.

### Example setup

Trunk your VLANs to a dedicated PC, create the sub-interfaces, then run SDH:

```bash
sudo modprobe 8021q
sudo ip link add link eth0 name eth0.100 type vlan id 100
sudo ip link add link eth0 name eth0.101 type vlan id 101
sudo ip link add link eth0 name eth0.102 type vlan id 102
sudo ./sdh-proxy -p ports -a -r -t 750
```

### Advanced: bridging VLANs

If you can't trunk every VLAN to one point, create a bridging VLAN and run multiple SDH instances. For example, with bridging VLAN 100 and user VLANs 101-104:

- Instance 1: VLANs 100, 101, 102
- Instance 2: VLANs 100, 103, 104

Packets broadcast onto VLAN 100 get rebroadcast by the other instance.

## 🛡️ Rate Limiting

Rate limiting is **strongly recommended**. It prevents broadcast storms if a loop forms and throttles spammy applications.

Each packet's source IP + destination port pair is tracked. If the same combination was forwarded within the timeout window, the duplicate is dropped. This means legitimate multi-port discovery (e.g., Steam scanning ports 27015-27020) works fine, while loops or floods are contained.

The default timeout of 1000ms is a safe starting point. DreamHack Germany ran 1,500 users successfully with `-t 750`.

## ⚙️ Configuration File

Instead of passing multiple CLI flags, you can use a single config file:

```bash
sudo ./sdh-proxy -c /etc/sdh-proxy.conf
```

If no flags are given, SDH automatically looks for `/etc/sdh-proxy.conf`.

Command-line flags and list files are processed first, then the config file is applied on top: its `[settings]` values win over the same flags (for example `debug = no` in the file overrides `-d`), and its `[interfaces]` and `[ports]` entries are added to those given on the command line. To enable debug output, set `debug = yes` in the config file (or pass `-d` with a config that does not set `debug`).

The config file uses a simple section-based format (`sdh-proxy.conf.example` is included in releases):

```ini
[interfaces]
# List your network interfaces, one per line
# Use 'auto' to detect all interfaces automatically
eth0.100
eth0.101
eth0.102

[ports]
# List UDP ports or port ranges to forward, one per line
# See GAMES.md for common game discovery ports
27015-27020    # Source Engine (TF2, CS:GO, etc.)
6112           # Warcraft 3

[settings]
# Key = value pairs for runtime options
rate_limit = yes
rate_limit_timeout = 750
rewrite_broadcast = yes
log_stats = no
syslog = no
debug = no
```

The file has three sections:

| Section | Format | Description |
|---------|--------|-------------|
| `[interfaces]` | One entry per line | Network interfaces to listen on, or `auto` |
| `[ports]` | One entry per line | UDP ports/ranges to forward (e.g. `27015` or `27015-27020`) |
| `[settings]` | `key = value` | Runtime settings (`yes`/`no` for booleans, integers for timeouts) |

Lines starting with `#` are comments. The `[interfaces]` and `[ports]` sections are simple lists (one entry per line), while `[settings]` uses `key = value` pairs.

## 🔄 Running as a Service

The release installer (`sudo ./deploy/install.sh`) sets all of this up for you. From source:

```bash
sudo install -D -m 755 sdh-proxy /usr/local/bin/sdh-proxy
sudo install -D -m 644 deploy/sdh-proxy.service /lib/systemd/system/sdh-proxy.service
sudo install -D -m 644 config/sdh-proxy.conf.example /etc/sdh-proxy.conf
# Edit /etc/sdh-proxy.conf to match your setup
sudo systemctl daemon-reload
sudo systemctl enable --now sdh-proxy
```

Check status: `sudo systemctl status sdh-proxy`

View logs: `journalctl -u sdh-proxy -f`

## 📊 Stat Logging

Enable with `-l` to write packet statistics to `sdh.stat`. Use [this script](https://gist.github.com/solariz/29362abbcf45605ab700df6f6e6be141) to ingest the data into InfluxDB.

## 🎮 Tested Games

| Game | Status | Ports |
|------|--------|-------|
| Source Engine (TF2, CS:S, CS:GO) | ✅ Works | 27015-27020 |
| Warcraft 3 / Frozen Throne | ✅ Works | 6112 |
| Trackmania / Shootmania | ✅ Works | 2350-2360 |
| Unreal Tournament 2004 | ✅ Works | 10777 |
| ARMA 2 / DayZ | ✅ Works | 2302-2470 |
| Warsow | ✅ Works | 44400 |
| FlatOut 2 | ✅ Works | 23757 |
| Blur | ✅ Works | 50001 |
| OpenTTD | ❌ Not working | 3979 |

Full details in [GAMES.md](GAMES.md).

## 🦀 Rust Port: Behavior and Limits

Command line, config file and systemd interface are unchanged. Behavior that differs from the C version:

- **Strict validation** — a frame is forwarded only if it is an Ethernet broadcast (destination MAC ff:ff:ff:ff:ff:ff), IPv4 (EtherType 0x0800, so VLAN-tagged frames are dropped), UDP, with consistent IP header length, total length and UDP length, no fragmentation, and a captured length equal to the on-wire length. Anything else is dropped and counted.
- **Snaplen 1540** — captured frames are limited to 1540 bytes.
- **Broadcast rewrite** — with `rewrite_broadcast`, a destination other than `255.255.255.255` is rewritten to it, the IPv4 header checksum is recomputed and the UDP checksum is set to 0. Otherwise the frame is forwarded unchanged.
- **Interfaces** — capture is inbound-only and Ethernet-only; with `-a`/`auto`, only interfaces with an unsupported link type or that cannot be selected for polling are skipped; any other failure (permissions, open, filter, direction, non-blocking mode) is fatal, as is any failure on an explicitly named interface.
- **No GUI** — command-line daemon only.

Evidence limits: unit tests (fake I/O, packet golden vectors, a real-subprocess SIGINT/SIGTERM test) run without network access. Live capture/injection is covered by the network-namespace end-to-end test (`tests/e2e/`), which uses veth pairs, not real VLAN interfaces or NICs; there is no real VLAN end-to-end proof of the Rust build yet. The aarch64 and x86_64 release builds are produced by the GitHub workflows; this repository change does not include a recorded workflow run.

## ⚠️ Important Notes

- Only **one** SDH instance per VLAN. Multiple instances on shared VLANs **will** cause a broadcast loop.
- SDH only forwards broadcasts — your game/application traffic (unicast) routes normally through your existing infrastructure.
- Requires root privileges for packet capture and injection.
- Source IP and MAC addresses are not verified. Use rate limiting in untrusted environments.

## 🔧 Changes from the original

This is a fork of [SirSquidness/service-discovery-helper](https://github.com/SirSquidness/service-discovery-helper). Changes made:

- **Bugfix:** `fclose()` crash when stat log file couldn't be opened
- **Bugfix:** Off-by-one memory allocation when auto-detecting interfaces (`-a`), could cause memory corruption
- **Bugfix:** Filter string buffer dynamically sized instead of hardcoded 10KB — fixes segfault with large port lists
- **Bugfix:** Subnet-directed broadcasts (e.g. `10.0.0.255`) are now rewritten to `255.255.255.255` on forwarded packets (`rewrite_broadcast`, on by default). Previously packets were forwarded unchanged, so hosts on VLANs with different subnets silently dropped them — the long-standing "doesn't work across VLANs" limitation of the original
- **Bugfix:** `install.sh` now writes the generated config to `/etc/sdh-proxy.conf` (like `make install` and the systemd unit expect) instead of leaving it in the source directory
- **CI/CD:** GitHub Actions workflows for automated builds on x86_64 and ARM64
- **Releases:** Pre-built binaries available for download
- **Config file:** Single config file support (`-c` flag) with auto-discovery of `/etc/sdh-proxy.conf`
- **Graceful shutdown:** Signal handler for clean SIGTERM/SIGINT shutdown
- **Thread safety:** Atomic operations for packet counters
- **Centralized logging:** Log levels (ERROR/INFO/DEBUG) with stdout and syslog backends
- **Systemd:** Service file for running as a system daemon
- **Installer:** guided `deploy/install.sh` — installs the pre-built release binary, generates the config and sets up systemd; no compiler toolchain needed on the target machine
- **Makefile:** `make install` / `make uninstall` targets

## 📄 License

[MIT](LICENSE) — (c) Chris "SirSquidness" Holman, 2013

---

<div align="center">
  <sub>⭐ Star this repo if SDH saved your LAN party!</sub>
</div>
