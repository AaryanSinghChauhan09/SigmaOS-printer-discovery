#![forbid(unsafe_code)]
//! SigmaOS-printer-discovery — CLI over real discovery backends.
//!
//! Commands:
//!   devices                 CUPS device URIs (lpinfo -v)
//!   discover [secs]         mDNS IPP browse (avahi-browse, default 5s)
//!   resolve <name>          resolve mDNS hostname (avahi-resolve -n)
//!   hp <usb|net> [secs]     hp-probe bounded (default 15s)

use std::process::ExitCode;
use std::time::Duration;

use printer_discovery::{cups_devices, discover_ipp, hp_probe, resolve_host};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-printer-discovery: {msg}");
    ExitCode::from(1)
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: sigmaos-printer-discovery <devices|discover [secs]|resolve <name>|hp <usb|net> [secs]>"
    );
    ExitCode::from(2)
}

fn secs_arg(args: &[String], idx: usize, default: u64) -> Duration {
    Duration::from_secs(
        args.get(idx)
            .and_then(|s| s.parse().ok())
            .unwrap_or(default),
    )
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        return usage();
    };
    match cmd.as_str() {
        "devices" => match cups_devices() {
            Ok(devs) => {
                for d in devs {
                    println!("{:<8} {:<10} {}", d.class, d.scheme, d.uri);
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail(format!("lpinfo -v failed: {e}")),
        },
        "discover" => match discover_ipp(secs_arg(&args, 1, 5)) {
            Ok(ps) => {
                if ps.is_empty() {
                    println!("(no IPP printers discovered)");
                }
                for p in ps {
                    println!(
                        "{} [{} {}] host={} addr={} port={}",
                        p.name,
                        p.interface,
                        p.proto,
                        p.hostname.as_deref().unwrap_or("-"),
                        p.address.as_deref().unwrap_or("-"),
                        p.port.map(|v| v.to_string()).unwrap_or_else(|| "-".into())
                    );
                    if !p.txt.is_empty() {
                        let caps: Vec<String> = p
                            .txt
                            .iter()
                            .filter(|(k, _)| {
                                matches!(k.as_str(), "ty" | "mfg" | "mdl" | "URF" | "pdl" | "UUID")
                            })
                            .map(|(k, v)| format!("{k}={v}"))
                            .collect();
                        if !caps.is_empty() {
                            println!("    {}", caps.join(" "));
                        }
                    }
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail(format!("avahi-browse failed: {e}")),
        },
        "resolve" => {
            let Some(name) = args.get(1) else {
                return usage();
            };
            match resolve_host(name) {
                Ok(addrs) => {
                    for a in addrs {
                        println!("{a}");
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => fail(format!("avahi-resolve failed: {e}")),
            }
        }
        "hp" => {
            let Some(bus) = args.get(1) else {
                return usage();
            };
            match hp_probe(bus, secs_arg(&args, 2, 15)) {
                Ok(out) => {
                    print!("{out}");
                    ExitCode::SUCCESS
                }
                Err(e) => fail(format!("hp-probe failed: {e}")),
            }
        }
        _ => usage(),
    }
}
