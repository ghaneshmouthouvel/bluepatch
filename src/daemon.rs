//! Background service: applies routes with no UI. Event-driven: it sleeps
//! until PipeWire, BlueZ, routes.json or a signal wakes it. The only timer
//! runs while music plays (no-sleep lock grace period and auto-lock).

use crate::bluez::Bluetooth;
use crate::pw::PipeWire;
use crate::router::Router;
use crate::util::{config_dir, routes_file, runtime_dir, status_init, Event};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- single instance

/// The open, locked lock file if we are the service; None if one already runs.
pub fn daemon_lock() -> Option<File> {
    let dir = runtime_dir();
    let _ = std::fs::create_dir_all(&dir);
    let f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("bluepatch-daemon.lock")).ok()?;
    (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(f)
}

pub fn daemon_running() -> bool {
    daemon_lock().is_none()
}

// ---------------------------------------------------------------- signals (self-pipe)

static SIG_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_: libc::c_int) {
    let fd = SIG_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        unsafe { libc::write(fd, b"x".as_ptr().cast(), 1) };
    }
}

fn watch_signals(tx: Sender<Event>) {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return;
    }
    SIG_FD.store(fds[1], Ordering::Relaxed);
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
    std::thread::spawn(move || {
        let mut b = [0u8; 1];
        while unsafe { libc::read(fds[0], b.as_mut_ptr().cast(), 1) } != 1 {}
        let _ = tx.send(Event::Quit);
    });
}

// ---------------------------------------------------------------- routes.json watch (inotify)

pub fn watch_routes(tx: Sender<Event>) {
    let dir = config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
    if fd < 0 {
        return;
    }
    let path = std::ffi::CString::new(dir.to_string_lossy().as_bytes()).unwrap();
    // saves are atomic renames (IN_MOVED_TO); hand edits are IN_CLOSE_WRITE
    let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_DELETE;
    if unsafe { libc::inotify_add_watch(fd, path.as_ptr(), mask) } < 0 {
        return;
    }
    let want = routes_file().file_name().unwrap().to_string_lossy().into_owned();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                return;
            }
            let (mut off, mut hit) = (0usize, false);
            while off + 16 <= n as usize {
                let len = u32::from_ne_bytes(buf[off + 12..off + 16].try_into().unwrap()) as usize;
                let name = &buf[off + 16..off + 16 + len];
                let name = String::from_utf8_lossy(name.split(|c| *c == 0).next().unwrap_or(&[]));
                hit |= name == want;
                off += 16 + len;
            }
            if hit && tx.send(Event::Routes).is_err() {
                return;
            }
        }
    });
}

// ---------------------------------------------------------------- main loop

pub fn run_daemon() -> i32 {
    let Some(_lock) = daemon_lock() else {
        eprintln!("bluepatch daemon is already running.");
        return 1;
    };
    status_init(true, None);
    let (tx, rx) = mpsc::channel();
    watch_signals(tx.clone());
    watch_routes(tx.clone());
    let pw = {
        let tx = tx.clone();
        Arc::new(PipeWire::start(move || {
            let _ = tx.send(Event::Pw);
        }))
    };
    let bt = match Bluetooth::new(Some(tx.clone()), true) {
        Ok(bt) if bt.has_adapter() => bt,
        _ => {
            eprintln!("No Bluetooth adapter found.");
            return 1;
        }
    };
    let mut router = Router::new(pw, bt.clone(), false, Some(tx.clone()));
    eprintln!("bluepatch daemon started; routes: {}", routes_file().display());

    loop {
        // sleep until something happens; tick every 5 s only while music plays
        let first = if router.sleep.held() {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(e) => Some(e),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(e) => Some(e),
                Err(_) => break,
            }
        };
        let mut quit = matches!(first, Some(Event::Quit));
        // coalesce a burst of events into one pass
        let until = Instant::now() + Duration::from_millis(150);
        while !quit {
            match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(Event::Quit) => quit = true,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        if quit {
            break;
        }
        if router.reload_if_changed() {
            eprintln!("routes reloaded");
        }
        router.apply();
    }
    router.shutdown();
    bt.shutdown();
    0
}

// ---------------------------------------------------------------- systemd user service

fn service_file() -> std::path::PathBuf {
    crate::util::home().join(".config/systemd/user/bluepatch.service")
}

/// Path we were started as, keeping symlinks (so a rebuilt binary is picked up).
fn exe_path() -> String {
    let a0 = std::env::args().next().unwrap_or_default();
    if a0.contains('/') {
        return std::fs::canonicalize(std::path::Path::new(&a0).parent().unwrap_or(std::path::Path::new(".")))
            .map(|d| d.join(std::path::Path::new(&a0).file_name().unwrap()).to_string_lossy().into_owned())
            .unwrap_or(a0);
    }
    for dir in std::env::var("PATH").unwrap_or_default().split(':') {
        let p = std::path::Path::new(dir).join(&a0);
        if p.is_file() {
            return p.to_string_lossy().into_owned();
        }
    }
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or(a0)
}

pub fn install_service() -> i32 {
    let unit = format!(
        "[Unit]
Description=bluepatch: route Bluetooth phone audio to chosen outputs
After=pipewire.service wireplumber.service bluetooth.target
Wants=wireplumber.service

[Service]
ExecStart={} --daemon
Restart=on-failure
RestartSec=3
# light background job: low CPU/IO priority, soft memory cap (party-mode
# helper processes run in the same group, so this is not a hard limit)
Nice=10
CPUWeight=20
IOSchedulingClass=idle
MemoryHigh=64M
TasksMax=64

[Install]
WantedBy=default.target
",
        exe_path()
    );
    let path = service_file();
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Err(e) = std::fs::write(&path, unit) {
        eprintln!("cannot write {}: {e}", path.display());
        return 1;
    }
    for args in [vec!["--user", "daemon-reload"], vec!["--user", "enable", "--now", "bluepatch.service"]] {
        let ok = std::process::Command::new("systemctl").args(&args).status().is_ok_and(|s| s.success());
        if !ok {
            eprintln!("failed: systemctl {}", args.join(" "));
            return 1;
        }
    }
    println!("Installed {} and started it.\nLogs: journalctl --user -u bluepatch -f", path.display());
    0
}

pub fn remove_service() -> i32 {
    let _ = std::process::Command::new("systemctl").args(["--user", "disable", "--now", "bluepatch.service"]).status();
    let _ = std::fs::remove_file(service_file());
    let _ = std::process::Command::new("systemctl").args(["--user", "daemon-reload"]).status();
    println!("Removed bluepatch service.");
    0
}
