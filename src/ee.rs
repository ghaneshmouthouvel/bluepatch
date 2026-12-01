//! Easy Effects (8.x).
//!
//! With "process all outputs" on, Easy Effects moves every app's audio into
//! its own sink, which overrides our routes. It skips streams whose exact
//! PipeWire node name is in `[StreamOutputs] blocklist` of
//! ~/.config/easyeffects/db/easyeffectsrc, but only reads that list at
//! startup, so changing it means restarting Easy Effects.

use crate::util::{home, run, spawn_detached, status};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

fn config_path() -> PathBuf {
    home().join(".config/easyeffects/db/easyeffectsrc")
}

fn read_lines() -> Vec<String> {
    std::fs::read_to_string(config_path()).map(|t| t.lines().map(String::from).collect()).unwrap_or_default()
}

fn get(lines: &[String], group: &str, key: &str) -> Option<String> {
    let mut cur = "";
    for ln in lines {
        if ln.starts_with('[') && ln.ends_with(']') {
            cur = &ln[1..ln.len() - 1];
        } else if cur == group {
            if let Some((k, v)) = ln.split_once('=') {
                if k == key {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// KConfig string list: comma separated, "\," escapes a comma.
fn split_list(v: &str) -> Vec<String> {
    let (mut items, mut cur, mut esc) = (vec![], String::new(), false);
    for ch in v.chars() {
        if esc {
            cur.push(ch);
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if ch == ',' {
            items.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    items.push(cur);
    items.into_iter().filter(|s| !s.is_empty()).collect()
}

/// PID of the long-running Easy Effects (oldest), not a short "easyeffects -q".
/// Reads /proc directly; no pgrep process.
pub fn pid() -> Option<u32> {
    static CACHE: Mutex<Option<(Instant, Option<u32>)>> = Mutex::new(None);
    let mut c = CACHE.lock().unwrap();
    if let Some((t, p)) = *c {
        if t.elapsed() < Duration::from_secs(2) {
            return p;
        }
    }
    let p = scan_pid();
    *c = Some((Instant::now(), p));
    p
}

fn scan_pid() -> Option<u32> {
    let mut best: Option<(u64, u32)> = None;
    for e in std::fs::read_dir("/proc").ok()?.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        if comm.trim() != "easyeffects" {
            continue;
        }
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        // field 22 (starttime), counted after the ")" that ends the command name
        let start = stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(19)?.parse().ok());
        if let Some(start) = start {
            if best.is_none_or(|(s, _)| start < s) {
                best = Some((start, pid));
            }
        }
    }
    best.map(|(_, p)| p)
}

/// True if Easy Effects is running and grabs all app audio.
pub fn captures_all() -> bool {
    if pid().is_none() {
        return false;
    }
    match get(&read_lines(), "EffectsPipelines", "processAllOutputs") {
        None => true, // default is true
        Some(v) => v.trim().eq_ignore_ascii_case("true"),
    }
}

pub fn blocklist() -> Vec<String> {
    get(&read_lines(), "StreamOutputs", "blocklist").map(|v| split_list(&v)).unwrap_or_default()
}

fn write_blocklist(items: &[String]) -> std::io::Result<()> {
    let value = items.iter().map(|i| i.replace('\\', "\\\\").replace(',', "\\,")).collect::<Vec<_>>().join(",");
    let mut out: Vec<String> = vec![];
    let mut cur = String::new();
    let mut done = items.is_empty(); // empty list: drop the line entirely
    for ln in read_lines() {
        if ln.starts_with('[') && ln.ends_with(']') {
            if cur == "StreamOutputs" && !done {
                out.push(format!("blocklist={value}"));
                done = true;
            }
            cur = ln[1..ln.len() - 1].to_string();
            out.push(ln);
            continue;
        }
        if cur == "StreamOutputs" && ln.split_once('=').is_some_and(|(k, _)| k == "blocklist") {
            if !done {
                out.push(format!("blocklist={value}"));
                done = true;
            }
            continue;
        }
        out.push(ln);
    }
    if !done {
        if cur != "StreamOutputs" {
            if out.last().is_some_and(|l| !l.is_empty()) {
                out.push(String::new());
            }
            out.push("[StreamOutputs]".into());
        }
        out.push(format!("blocklist={value}"));
    }
    let path = config_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("bluepatch-tmp");
    std::fs::write(&tmp, out.join("\n") + "\n")?;
    std::fs::rename(tmp, path)
}

static RESTART_LOCK: Mutex<()> = Mutex::new(());

/// Add (or remove) exact node names, restarting Easy Effects if it runs.
/// Blocking for a second or two: call from a worker thread.
pub fn set_excluded(names: &[String], excluded: bool) -> bool {
    let _guard = RESTART_LOCK.lock().unwrap();
    let current = blocklist();
    let new: Vec<String> = if excluded {
        let mut n = current.clone();
        n.extend(names.iter().filter(|x| !current.contains(x)).cloned());
        n
    } else {
        current.iter().filter(|x| !names.contains(x)).cloned().collect()
    };
    if new == current {
        return true;
    }
    let pid = scan_pid();
    let mut cmdline: Vec<String> = vec![];
    if let Some(pid) = pid {
        cmdline = std::fs::read(format!("/proc/{pid}/cmdline"))
            .map(|b| b.split(|c| *c == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into()).collect())
            .unwrap_or_default();
        run(&["easyeffects", "-q"]);
        let t = Instant::now();
        while scan_pid().is_some() {
            if t.elapsed() > Duration::from_secs(10) {
                status("Easy Effects did not quit; blocklist not changed.");
                return false;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    if let Err(e) = write_blocklist(&new) {
        status(format!("Could not write the Easy Effects settings: {e}"));
        return false;
    }
    if pid.is_some() {
        // Restart it the way it ran, but only if that looks like the background service.
        let service = cmdline.iter().any(|a| a == "--service-mode" || a == "--gapplication-service");
        if !service || cmdline.iter().any(|a| a == "-q" || a == "--quit") {
            cmdline = vec!["easyeffects".into(), "--service-mode".into(), "--hide-window".into()];
        }
        spawn_detached(&cmdline);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn list_escapes() {
        assert_eq!(split_list("a,b\\,c,"), vec!["a", "b,c"]);
        assert!(split_list("").is_empty());
    }
}
