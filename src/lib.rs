#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-printer-discovery: real printer discovery backends.
//!
//! - `lpinfo -v` device-URI enumeration (CUPS).
//! - `avahi-browse -rt _ipp._tcp` mDNS/IPPS service discovery with TXT
//!   capability records (URF, pdl, UUID, ...).
//! - `hp-probe -bnet|-busb` bounded HP discovery (hplip).
//!
//! Env overrides: `SIGMAOS_LPINFO`, `SIGMAOS_AVAHI_BROWSE`,
//! `SIGMAOS_HP_PROBE`, `SIGMAOS_AVAHI_RESOLVE`.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn bin(env: &str, default: &str) -> PathBuf {
    std::env::var(env)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(default))
}

/// Run a short-lived command, return stdout.
fn run(env: &str, default: &str, args: &[&str]) -> io::Result<String> {
    let out = Command::new(bin(env, default))
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "{default} {} failed",
            args.join(" ")
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Spawn a long-running command; caller kills via `finish_bounded`.
fn spawn(env: &str, default: &str, args: &[&str]) -> io::Result<Child> {
    Command::new(bin(env, default))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

/// Wait up to `dur` for `child`, then SIGTERM; returns collected stdout.
fn finish_bounded(mut child: Child, dur: Duration) -> io::Result<String> {
    let deadline = Instant::now() + dur;
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut out = String::new();
    use std::io::Read;
    if let Some(mut so) = child.stdout.take() {
        so.read_to_string(&mut out)?;
    }
    Ok(out)
}

// ---------- lpinfo -v ----------

/// A device URI reported by `lpinfo -v`.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceUri {
    /// Transport class: `network`, `direct`, `serial`, ...
    pub class: String,
    /// Scheme inside the URI (`ipp`, `ipps`, `lpd`, `socket`, `usb`, ...).
    pub scheme: String,
    /// Full URI/target string as printed.
    pub uri: String,
}

/// Parse `lpinfo -v` output:
/// `network ipp://192.168.1.5/ipp/print`
/// `direct usb://Canon/MF240?serial=...`
pub fn parse_lpinfo_v(text: &str) -> Vec<DeviceUri> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let mut it = line.splitn(2, char::is_whitespace);
        let (Some(class), Some(rest)) = (it.next(), it.next()) else {
            continue;
        };
        let rest = rest.trim();
        if rest.is_empty() {
            continue;
        }
        let scheme = rest
            .split("://")
            .next()
            .or_else(|| rest.split(':').next())
            .unwrap_or("")
            .to_string();
        // dnssd://Canon%20MF240._ipp._tcp.local/?uuid=... — extract the
        // `_<type>._tcp` service token.
        let scheme = if scheme == "dnssd" {
            dnssd_service(rest).unwrap_or_else(|| "dnssd".to_string())
        } else {
            scheme
        };
        out.push(DeviceUri {
            class: class.to_string(),
            scheme,
            uri: rest.to_string(),
        });
    }
    out
}

/// Extract `_<type>._tcp` (or `_udp`) service token from a dnssd:// URI.
fn dnssd_service(uri: &str) -> Option<String> {
    let after = uri.split("://").nth(1)?;
    for suffix in ["._tcp", "._udp"] {
        if let Some(pos) = after.find(suffix) {
            // service starts at the '_' before the last '.' preceding pos
            let before = &after[..pos + suffix.len()];
            if let Some(dot) = before[..pos].rfind('.') {
                return Some(before[dot + 1..].to_string());
            }
        }
    }
    None
}

/// Enumerate CUPS device URIs via `lpinfo -v`.
pub fn cups_devices() -> io::Result<Vec<DeviceUri>> {
    Ok(parse_lpinfo_v(&run("SIGMAOS_LPINFO", "lpinfo", &["-v"])?))
}

// ---------- avahi-browse -rt _ipp._tcp ----------

/// A discovered IPP printer service.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DiscoveredPrinter {
    /// mDNS instance name (e.g. `Canon MF240`).
    pub name: String,
    /// Interface the browse ran on.
    pub interface: String,
    /// Address family (IPv4/IPv6).
    pub proto: String,
    /// Hostname (`hostname = [x.local]`).
    pub hostname: Option<String>,
    /// IP address.
    pub address: Option<String>,
    /// Service port.
    pub port: Option<u16>,
    /// TXT record key/value pairs.
    pub txt: BTreeMap<String, String>,
}

/// Parse `avahi-browse -rt _ipp._tcp` output. Handles `+`/`=`/`-`/`~`
/// event lines and indented `key = [value]` attribute lines that follow
/// a `=` (found) event.
pub fn parse_avahi_browse(text: &str) -> Vec<DiscoveredPrinter> {
    let mut printers: Vec<DiscoveredPrinter> = Vec::new();
    // index of the printer currently receiving attribute lines
    let mut cur: Option<usize> = None;
    for line in text.lines() {
        if line.starts_with('=') || line.starts_with('+') {
            // `= iface proto name service domain` — service may be two
            // words ("Internet Printer") in -r mode or one token
            // ("_ipp._tcp") in -t mode; name may contain spaces.
            let toks: Vec<&str> = line[1..].split_whitespace().collect();
            // Determine how many trailing tokens are service+domain.
            let trail = if toks.len() >= 2 && toks[toks.len() - 2].contains("_tcp") {
                2 // -t browse: name _ipp._tcp domain
            } else {
                3 // -r resolve: name "Internet Printer" domain
            };
            if toks.len() > trail + 1 {
                let name = toks[2..toks.len() - trail].join(" ");
                if line.starts_with('=') {
                    // Resolve event — update existing or append.
                    if let Some(i) = printers.iter().position(|p| p.name == name) {
                        cur = Some(i);
                    } else {
                        printers.push(DiscoveredPrinter {
                            name,
                            interface: toks[0].to_string(),
                            proto: toks[1].to_string(),
                            ..Default::default()
                        });
                        cur = Some(printers.len() - 1);
                    }
                } else {
                    cur = None;
                }
            }
            continue;
        }
        if line.starts_with('-') || line.starts_with('~') {
            cur = None;
            continue;
        }
        // Indented `key = [value]` attribute lines.
        let t = line.trim();
        if let Some((k, v)) = t.split_once(" = [") {
            if let Some(i) = cur {
                let key = k.trim().to_string();
                let value = v.trim_end_matches(']').trim().to_string();
                let p = &mut printers[i];
                match key.as_str() {
                    "hostname" => p.hostname = Some(value),
                    "address" => p.address = Some(value),
                    "port" => p.port = value.parse().ok(),
                    "txt" => {
                        // txt = ["k=v" "k2=v2"] — quoted pairs
                        for pair in value.split("\" \"") {
                            let pair = pair.trim_matches('"');
                            if let Some((tk, tv)) = pair.split_once('=') {
                                p.txt.insert(tk.to_string(), tv.to_string());
                            }
                        }
                    }
                    _ => {
                        p.txt.insert(key, value);
                    }
                }
            }
        }
    }
    printers
}

/// Browse `_ipp._tcp` for `dur` seconds (avahi-browse runs until killed).
pub fn discover_ipp(dur: Duration) -> io::Result<Vec<DiscoveredPrinter>> {
    let child = spawn(
        "SIGMAOS_AVAHI_BROWSE",
        "avahi-browse",
        &["-rt", "_ipp._tcp"],
    )?;
    let out = finish_bounded(child, dur)?;
    Ok(parse_avahi_browse(&out))
}

/// Resolve an mDNS hostname via `avahi-resolve -n`.
pub fn resolve_host(name: &str) -> io::Result<Vec<String>> {
    let out = run("SIGMAOS_AVAHI_RESOLVE", "avahi-resolve", &["-n", name])?;
    // `name.local	192.168.1.91` possibly multiple lines
    Ok(out
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1).map(|s| s.to_string()))
        .collect())
}

// ---------- hp-probe ----------

/// Strip ANSI escape sequences from hp-probe output.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // CSI: ESC '[' params final-byte(@-~). Other ESC forms: skip
            // the single following byte.
            if let Some('[') = chars.next() {
                for c2 in chars.by_ref() {
                    if ('@'..='~').contains(&c2) {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Run `hp-probe` bounded. `busb`/`bnet` selects the bus.
pub fn hp_probe(bus: &str, dur: Duration) -> io::Result<String> {
    let flag = match bus {
        "usb" => "-busb",
        "net" => "-bnet",
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bus must be usb|net",
            ))
        }
    };
    let child = spawn("SIGMAOS_HP_PROBE", "hp-probe", &[flag])?;
    let out = finish_bounded(child, dur)?;
    Ok(strip_ansi(&out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_lpinfo() {
        let text = "network http\nnetwork beh\nnetwork socket\ndirect hp\nnetwork ipps\n\
                    direct usb://Canon/MF240?serial=XYZ\n\
                    network dnssd://Canon%20MF240._ipp._tcp.local/?uuid=abc\n";
        let devs = parse_lpinfo_v(text);
        assert_eq!(devs.len(), 7);
        assert_eq!(devs[0].class, "network");
        assert_eq!(devs[0].scheme, "http");
        assert_eq!(devs[5].class, "direct");
        assert_eq!(devs[5].scheme, "usb");
        assert_eq!(devs[6].scheme, "_ipp._tcp"); // dnssd service token
    }

    #[test]
    fn parse_avahi_real_shape() {
        let text = "+ wlp0s20f3 IPv4 Canon MF240                                   Internet Printer     local\n\
                    = wlp0s20f3 IPv4 Canon MF240                                   Internet Printer     local\n\
                    \t hostname = [Canonc76deb.local]\n\
                    \t address = [192.168.1.91]\n\
                    \t port = [631]\n\
                    \t txt = [\"kind=document\" \"URF=V1.5,W8\" \"pdl=application/pdf\" \"ty=Canon MF240 Series\" \"note=\"]\n";
        let ps = parse_avahi_browse(text);
        assert_eq!(ps.len(), 1);
        let p = &ps[0];
        assert_eq!(p.name, "Canon MF240");
        assert_eq!(p.interface, "wlp0s20f3");
        assert_eq!(p.proto, "IPv4");
        assert_eq!(p.hostname.as_deref(), Some("Canonc76deb.local"));
        assert_eq!(p.address.as_deref(), Some("192.168.1.91"));
        assert_eq!(p.port, Some(631));
        assert_eq!(p.txt.get("URF").map(|s| s.as_str()), Some("V1.5,W8"));
        assert_eq!(
            p.txt.get("pdl").map(|s| s.as_str()),
            Some("application/pdf")
        );
        assert_eq!(p.txt.get("note").map(|s| s.as_str()), Some(""));
    }

    #[test]
    fn avahi_removal_clears_cur() {
        let text = "= eth0 IPv4 Printer One _ipp._tcp local\n\
                    \t address = [10.0.0.5]\n\
                    - eth0 IPv4 Printer One _ipp._tcp local\n\
                    \t address = [10.0.0.9]\n";
        let ps = parse_avahi_browse(text);
        // attr line after '-' must not attach to printer one
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].address.as_deref(), Some("10.0.0.5"));
    }

    #[test]
    fn strip_ansi_works() {
        let s = strip_ansi("\u{1b}[01mHello\u{1b}[0m world");
        assert_eq!(s, "Hello world");
    }
}
