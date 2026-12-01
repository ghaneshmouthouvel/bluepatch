//! Small shared helpers: paths, subprocesses, status messages, events.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};

/// Something happened that may need a redraw or a routing pass.
#[derive(Debug)]
pub enum Event {
    Pw,               // PipeWire graph changed
    Bt,               // BlueZ state changed
    Routes,           // routes.json changed on disk
    Status,           // new status message
    Prompt,           // pairing agent needs a yes/no answer
    Quit,             // SIGTERM / SIGINT
}

pub const OWN_PREFIX: &str = "bluepatch_"; // node names of sinks bluepatch creates
pub const EE_SINK: &str = "easyeffects_sink";

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
}

pub fn config_dir() -> PathBuf {
    std::env::var("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|_| home().join(".config")).join("bluepatch")
}

pub fn routes_file() -> PathBuf {
    config_dir().join("routes.json")
}

pub fn runtime_dir() -> PathBuf {
    std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(format!("/tmp/bluepatch-{}", unsafe { libc::getuid() })))
}

/// "aa_bb:cc..." -> "AA:BB:CC..."
pub fn addr_key(a: &str) -> String {
    a.to_uppercase().replace('_', ":")
}

/// Run a command, return stdout ("" on failure). Never blocks for long.
pub fn run(cmd: &[&str]) -> String {
    Command::new(cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// Start a command in the background, detached from us.
pub fn spawn_detached(cmd: &[String]) {
    use std::os::unix::process::CommandExt;
    let _ = Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
}

/// Debug log, only with BLUEPATCH_DEBUG=1.
pub fn debug_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("BLUEPATCH_DEBUG").is_ok_and(|v| v == "1"))
}

#[macro_export]
macro_rules! dbglog {
    ($($t:tt)*) => { if $crate::util::debug_enabled() { eprintln!("[debug] {}", format!($($t)*)); } };
}

// ---------------------------------------------------------------- status line

struct StatusSink {
    msg: String,
    to_stderr: bool,
    tx: Option<Sender<Event>>,
}

fn sink() -> &'static Mutex<StatusSink> {
    static S: OnceLock<Mutex<StatusSink>> = OnceLock::new();
    S.get_or_init(|| {
        Mutex::new(StatusSink {
            msg: "Ready. Press d to let your phone find this PC, ? for help.".into(),
            to_stderr: false,
            tx: None,
        })
    })
}

/// Where status messages go: stderr (service log) and/or the UI.
pub fn status_init(to_stderr: bool, tx: Option<Sender<Event>>) {
    let mut s = sink().lock().unwrap();
    s.to_stderr = to_stderr;
    s.tx = tx;
}

pub fn status(msg: impl Into<String>) {
    let msg = msg.into();
    let mut s = sink().lock().unwrap();
    if s.to_stderr {
        eprintln!("{msg}");
    }
    s.msg = msg;
    if let Some(tx) = &s.tx {
        let _ = tx.send(Event::Status);
    }
}

pub fn status_text() -> String {
    sink().lock().unwrap().msg.clone()
}
