//! Keep the PC awake while a phone is playing.
//!
//! Uses GNOME's session inhibitor. Normally only the "suspend" flag, so the
//! screen still blanks and locks on its normal timeout. When the music plays
//! on a monitor's speakers (HDMI/DisplayPort) it also sets "idle": a sleeping
//! monitor drops its speakers and the audio would jump to the laptop. GNOME
//! locks the screen at the moment it blanks it, so then we lock the screen
//! ourselves after the user's idle time, and switch the monitor back on if
//! GNOME turns it off anyway. Manual suspend (menu, lid) always still works.
//! Without GNOME: a logind sleep inhibitor.

use crate::util::{run, status};
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};
use zbus::blocking::Connection;
use zbus::zvariant::Value;

const GRACE: Duration = Duration::from_secs(30); // pauses between songs
const SUSPEND: u32 = 4; // GsmInhibitorFlag
const IDLE: u32 = 8;

#[derive(Default)]
pub struct SleepGuard {
    session: Option<Connection>,
    cookie: Option<u32>,
    fd: Option<OwnedFd>,
    flags: u32,
    last_active: Option<Instant>,
    reason: String,
    lock_settings: Option<(Instant, u64, bool)>, // (read at, idle-delay s, lock-enabled)
}

impl SleepGuard {
    pub fn held(&self) -> bool {
        self.cookie.is_some() || self.fd.is_some()
    }

    pub fn keeps_screen_on(&self) -> bool {
        self.held() && self.flags & IDLE != 0
    }

    fn session(&mut self) -> Option<&Connection> {
        if self.session.is_none() {
            self.session = Connection::session().ok();
        }
        self.session.as_ref()
    }

    pub fn update(&mut self, playing: &[String], keep_screen_on: bool) {
        let now = Instant::now();
        let flags = if playing.is_empty() {
            self.flags // grace period: keep what we have
        } else {
            self.last_active = Some(now);
            self.reason = format!("Playing Bluetooth audio from {}", playing.join(", "));
            SUSPEND | if keep_screen_on { IDLE } else { 0 }
        };
        let in_grace = self.last_active.is_some_and(|t| now - t < GRACE);
        let want = !playing.is_empty() || (self.held() && in_grace);
        if want && self.held() && flags != self.flags && self.cookie.is_some() {
            self.release(true); // music moved to / from monitor speakers
        }
        if want && !self.held() {
            self.take(flags);
        } else if !want && self.held() {
            self.release(false);
        }
    }

    fn take(&mut self, flags: u32) {
        let reason = self.reason.clone();
        let cookie = self.session().and_then(|c| {
            c.call_method(
                Some("org.gnome.SessionManager"),
                "/org/gnome/SessionManager",
                Some("org.gnome.SessionManager"),
                "Inhibit",
                &("bluepatch", 0u32, reason.as_str(), flags),
            )
            .ok()?
            .body()
            .deserialize::<u32>()
            .ok()
        });
        if let Some(c) = cookie {
            self.cookie = Some(c);
            self.flags = flags;
        } else {
            // no GNOME: logind sleep inhibitor (held as long as we keep the fd)
            let fd = Connection::system().ok().and_then(|c| {
                c.call_method(
                    Some("org.freedesktop.login1"),
                    "/org/freedesktop/login1",
                    Some("org.freedesktop.login1.Manager"),
                    "Inhibit",
                    &("sleep", "bluepatch", reason.as_str(), "block"),
                )
                .ok()?
                .body()
                .deserialize::<zbus::zvariant::OwnedFd>()
                .ok()
            });
            match fd {
                Some(fd) => {
                    self.fd = Some(fd.into());
                    self.flags = SUSPEND;
                }
                None => {
                    status("Could not stop the PC from sleeping (no inhibitor service).");
                    return;
                }
            }
        }
        if self.keeps_screen_on() {
            status(format!(
                "{} on monitor speakers: the monitor stays on and the PC stays awake; the screen still locks when idle.",
                self.reason
            ));
        } else {
            status(format!("{}: the PC will not sleep by itself (screen can still lock).", self.reason));
        }
    }

    pub fn release(&mut self, quiet: bool) {
        if let Some(cookie) = self.cookie.take() {
            if let Some(c) = self.session() {
                let _ = c.call_method(
                    Some("org.gnome.SessionManager"),
                    "/org/gnome/SessionManager",
                    Some("org.gnome.SessionManager"),
                    "Uninhibit",
                    &(cookie,),
                );
            }
        }
        self.fd = None;
        self.flags = 0;
        if !quiet {
            status("Bluetooth audio stopped: normal sleep and screen settings apply again.");
        }
    }

    /// (idle-delay seconds, lock-enabled), re-read once a minute.
    fn lock_settings(&mut self) -> (u64, bool) {
        if let Some((t, d, e)) = self.lock_settings {
            if t.elapsed() < Duration::from_secs(60) {
                return (d, e);
            }
        }
        let delay = run(&["gsettings", "get", "org.gnome.desktop.session", "idle-delay"])
            .split_whitespace()
            .last()
            .and_then(|x| x.parse().ok())
            .unwrap_or(0);
        let enabled = run(&["gsettings", "get", "org.gnome.desktop.screensaver", "lock-enabled"]).trim() == "true";
        self.lock_settings = Some((Instant::now(), delay, enabled));
        (delay, enabled)
    }

    /// While we keep the screen on, lock it after the usual idle time and keep
    /// the monitor powered. Called every few seconds while music plays.
    pub fn auto_lock(&mut self) {
        if !self.keeps_screen_on() {
            return;
        }
        let (delay, enabled) = self.lock_settings();
        let Some(c) = self.session().cloned() else { return };
        // safety net: GNOME turned the monitor off anyway (e.g. lock screen)
        let props = Some("org.freedesktop.DBus.Properties");
        let dc = ("org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig");
        let mode = c
            .call_method(Some(dc.0), dc.1, props, "Get", &(dc.0, "PowerSaveMode"))
            .ok()
            .and_then(|m| m.body().deserialize::<zbus::zvariant::OwnedValue>().ok())
            .and_then(|v| i32::try_from(&*v).ok());
        if mode.is_some_and(|m| m != 0) {
            let _ = c.call_method(Some(dc.0), dc.1, props, "Set", &(dc.0, "PowerSaveMode", Value::from(0i32)));
            status("Turned the monitor back on so its speakers keep playing.");
        }
        let saver = ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver");
        let call = |m: &str| c.call_method(Some(saver.0), saver.1, Some(saver.0), m, &());
        let locked = call("GetActive").ok().and_then(|m| m.body().deserialize::<bool>().ok()).unwrap_or(false);
        if locked {
            // GNOME blanks the lock screen (monitor off, speakers gone): keep it lit.
            // This only wakes the display; the screen stays locked.
            let _ = call("WakeUpScreen");
            return;
        }
        if delay == 0 || !enabled {
            return; // the user has screen lock off
        }
        let idle_ms = c
            .call_method(
                Some("org.gnome.Mutter.IdleMonitor"),
                "/org/gnome/Mutter/IdleMonitor/Core",
                Some("org.gnome.Mutter.IdleMonitor"),
                "GetIdletime",
                &(),
            )
            .ok()
            .and_then(|m| m.body().deserialize::<u64>().ok())
            .unwrap_or(0);
        if idle_ms >= delay * 1000 && call("Lock").is_ok() {
            // locking while idle makes GNOME blank at once; wake it straight back up
            std::thread::sleep(Duration::from_millis(500));
            let _ = call("WakeUpScreen");
            status("Screen locked after idle; the monitor stays on for the music.");
        }
    }
}

impl Drop for SleepGuard {
    fn drop(&mut self) {
        if self.cookie.is_some() {
            self.release(true);
        }
    }
}
