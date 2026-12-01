//! Command line: list, connect, disconnect, route, volume, delay.
//! Also the output helpers shared with the UI.

use crate::bluez::{short_err, Bluetooth, Device};
use crate::daemon::daemon_running;
use crate::ee;
use crate::pw::{PipeWire, Snapshot};
use crate::router::Router;
use crate::util::{addr_key, EE_SINK, OWN_PREFIX};
use std::sync::Arc;
use std::time::Duration;

/// (label, route value) for every output a device's audio can go to:
/// PipeWire sinks, plus paired Bluetooth speakers that are not connected.
pub fn output_choices(snap: &Snapshot, devs: &[Device], exclude_addr: Option<&str>) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut seen_bt = vec![];
    for s in &snap.sinks {
        if s.name.starts_with(OWN_PREFIX) {
            continue;
        }
        if !s.address.is_empty() {
            if Some(s.address.as_str()) == exclude_addr {
                continue; // can't play a device on itself
            }
            seen_bt.push(s.address.clone());
            out.push((s.desc.clone(), format!("bt:{}", s.address)));
        } else {
            out.push((s.desc.clone(), s.name.clone()));
        }
    }
    for d in devs {
        if d.paired && d.can_play_audio && !seen_bt.contains(&d.address) && Some(d.address.as_str()) != exclude_addr {
            out.push((format!("{} (will connect)", d.name), format!("bt:{}", d.address)));
        }
    }
    out
}

pub fn sink_label(name: &str, snap: &Snapshot, devs: &[Device]) -> String {
    let bt = name.strip_prefix("bt:").map(addr_key);
    if let Some(s) = snap.sinks.iter().find(|s| s.name == name || bt.as_deref() == Some(s.address.as_str())) {
        return s.desc.clone();
    }
    let addr = bt.or_else(|| name.strip_prefix("bluez_output.").map(|r| addr_key(r.split('.').next().unwrap_or(r))));
    match addr {
        Some(a) => format!("{} (not connected)", devs.iter().find(|d| d.address == a).map(|d| d.name.clone()).unwrap_or(a)),
        None => format!("{name} (unavailable)"),
    }
}

/// Case-insensitive exact match first, then a unique substring.
fn find_one<'a, T>(query: &str, items: &'a [(Vec<String>, T)], what: &str, label: impl Fn(&T) -> String) -> Result<&'a T, String> {
    let q = query.to_lowercase();
    let exact: Vec<&T> = items.iter().filter(|(k, _)| k.iter().any(|k| k.to_lowercase() == q)).map(|(_, v)| v).collect();
    if exact.len() == 1 {
        return Ok(exact[0]);
    }
    let part: Vec<&T> = items.iter().filter(|(k, _)| k.iter().any(|k| k.to_lowercase().contains(&q))).map(|(_, v)| v).collect();
    match part.len() {
        1 => Ok(part[0]),
        0 => Err(format!("No {what} matches {query:?}.")),
        _ => Err(format!("{query:?} matches several {what}s: {}", part.iter().map(|v| label(v)).collect::<Vec<_>>().join(", "))),
    }
}

pub fn run(args: &[String]) -> i32 {
    match run_inner(args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn run_inner(args: &[String]) -> Result<(), String> {
    let bt = Bluetooth::new(None, false).map_err(|e| format!("Bluetooth: {e}"))?;
    let pw = Arc::new(PipeWire::start(|| {}));
    pw.wait_ready(Duration::from_secs(3));
    let snap = pw.snapshot();
    let devs = bt.devices();
    let mut router = Router::new(pw.clone(), bt.clone(), daemon_running(), None);
    let cmd = args[0].as_str();

    let dev_items: Vec<(Vec<String>, Device)> = devs.iter().map(|d| (vec![d.name.clone(), d.address.clone()], d.clone())).collect();
    let find_dev = |q: &str| find_one(q, &dev_items, "device", |d: &Device| d.name.clone()).cloned();
    let find_out = |q: &str, d: &Device| -> Result<(String, String), String> {
        let items: Vec<(Vec<String>, (String, String))> = output_choices(&snap, &devs, Some(&d.address))
            .into_iter()
            .map(|(l, v)| (vec![l.clone(), v.clone(), v.trim_start_matches("bt:").to_string()], (l, v)))
            .collect();
        find_one(q, &items, "output", |c: &(String, String)| c.0.clone()).cloned()
    };
    let finish = |router: &mut Router| {
        if router.passive {
            println!("Saved; the bluepatch service applies it now.");
            return;
        }
        let party = router.routes.values().any(|r| r.sinks.len() >= 2);
        router.apply();
        std::thread::sleep(Duration::from_millis(300)); // let PipeWire take the change
        println!("Saved and applied once. To keep routes applied, run: bluepatch --install-service");
        if party {
            println!("Party mode only works while the bluepatch service or UI is running.");
        }
    };

    match (cmd, args.len()) {
        ("list", 1) => {
            println!("Devices:");
            for d in devs.iter().filter(|d| d.paired) {
                let mut extra = vec![];
                if d.connected {
                    extra.push("connected".to_string());
                }
                if let Some(b) = d.battery {
                    extra.push(format!("battery {b}%"));
                }
                println!("  {:<24} {}  {}", d.name, d.address, extra.join(", "));
            }
            println!("Outputs:");
            for (l, v) in output_choices(&snap, &devs, None) {
                println!("  {l:<40} {v}");
            }
            println!("Routes:");
            for (addr, r) in &router.routes {
                let name = devs.iter().find(|d| &d.address == addr).map(|d| d.name.clone()).unwrap_or(addr.clone());
                let outs: Vec<String> = r
                    .sinks
                    .iter()
                    .map(|s| {
                        let l = sink_label(s, &snap, &devs);
                        r.delays.get(s).map(|ms| format!("{l} (+{ms} ms)")).unwrap_or(l)
                    })
                    .collect();
                let outs = if outs.is_empty() { "default output".to_string() } else { outs.join(" + ") };
                let vol = r.volume.map(|v| format!(", volume {}%", (v * 100.0).round())).unwrap_or_default();
                println!("  {name:<24} → {outs}{vol}");
            }
            if !snap.streams.is_empty() {
                println!("Playing now:");
                for s in &snap.streams {
                    let name = devs.iter().find(|d| d.address == s.address).map(|d| d.name.clone()).unwrap_or(s.desc.clone());
                    let to = if s.linked.is_empty() { "nothing".into() } else { s.linked.join(", ") };
                    println!("  {name:<24} → {to}  ({})", s.codec.to_uppercase());
                }
            }
            println!("Service: {}", if router.passive { "running" } else { "off" });
        }
        ("connect" | "disconnect", 2) => {
            let d = find_dev(&args[1])?;
            bt.connect_sync(&d.path, cmd == "connect").map_err(|e| format!("{cmd} {} failed: {}", d.name, short_err(&e)))?;
            println!("{}ed {}.", if cmd == "connect" { "Connect" } else { "Disconnect" }, d.name);
        }
        ("route", n) if n >= 3 => {
            let d = find_dev(&args[1])?;
            if n == 3 && args[2].eq_ignore_ascii_case("default") {
                router.update(&d.address, |r| r.sinks.clear());
                println!("{} → default output.", d.name);
            } else {
                let outs: Vec<(String, String)> = args[2..].iter().map(|q| find_out(q, &d)).collect::<Result<_, _>>()?;
                let sinks: Vec<String> = outs.iter().map(|o| o.1.clone()).collect();
                router.update(&d.address, |r| r.sinks = sinks);
                println!("{} → {}", d.name, outs.iter().map(|o| o.0.as_str()).collect::<Vec<_>>().join(" + "));
                if outs.iter().any(|o| o.1 != EE_SINK) && ee::captures_all() {
                    println!("Note: Easy Effects captures all audio and may override this route.\n      Exclude the device in the UI (key e) if it does.");
                }
            }
            finish(&mut router);
        }
        ("volume", 3) => {
            let d = find_dev(&args[1])?;
            let spec = args[2].trim_end_matches('%');
            let n: f64 = spec.parse().map_err(|_| "Volume must look like 60%, +5% or -5%.".to_string())?;
            let cur = router.route(&d.address).and_then(|r| r.volume).or_else(|| {
                snap.streams.iter().find(|s| s.address == d.address).and_then(|s| s.volume)
            });
            let cur = cur.unwrap_or(1.0);
            let vol = if spec.starts_with(['+', '-']) { cur + n / 100.0 } else { n / 100.0 };
            let vol = (vol.clamp(0.0, 1.5) * 1000.0).round() / 1000.0;
            router.update(&d.address, |r| r.volume = Some(vol));
            println!("{} volume {}%.", d.name, (vol * 100.0).round());
            finish(&mut router);
        }
        ("delay", 4) => {
            let d = find_dev(&args[1])?;
            let r = router.route(&d.address).cloned().filter(|r| r.sinks.len() >= 2).ok_or_else(|| {
                format!("{} is not in party mode. Route it to two or more outputs first.", d.name)
            })?;
            let (label, value) = find_out(&args[2], &d)?;
            if !r.sinks.contains(&value) {
                return Err(format!("{label} is not one of {}'s outputs.", d.name));
            }
            let ms: u32 = args[3]
                .trim_end_matches("ms")
                .parse()
                .map_err(|_| "Delay must be a number of milliseconds, 0 to 2000.".to_string())?;
            let ms = ms.min(2000);
            router.update(&d.address, |r| {
                r.delays.insert(value.clone(), ms);
            });
            println!("{}: {label} delayed by {ms} ms.", d.name);
            finish(&mut router);
        }
        _ => return Err(crate::USAGE.to_string()),
    }
    router.shutdown(); // never leave a party helper behind without a manager
    Ok(())
}
