//! Applies saved routes to incoming Bluetooth streams.

use crate::bluez::Bluetooth;
use crate::config::{self, Route, Routes};
use crate::ee;
use crate::party::{party_node, resolve_sink, Party};
use crate::pw::{PipeWire, Snapshot};
use crate::sleep::SleepGuard;
use crate::util::{addr_key, run, status, Event, EE_SINK};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

pub struct Router {
    pub pw: Arc<PipeWire>,
    pub bt: Arc<Bluetooth>,
    /// passive: only track state (the UI while the service runs)
    pub passive: bool,
    pub routes: Routes,
    mtime: Option<SystemTime>,
    pub applied: HashMap<u32, (Option<String>, Instant)>, // stream id -> (target, when)
    own_applied: HashMap<u32, Instant>,
    vol_applied: HashMap<u32, f64>,
    autoconnect: HashMap<String, Instant>,
    parties: HashMap<String, Party>,
    pub ee_busy: Arc<AtomicBool>,
    ee_done: Arc<AtomicU64>, // bumped by the Easy Effects worker when it finishes
    ee_seen: u64,
    ee_tried: HashSet<String>,
    pub sleep: SleepGuard,
    /// music is on monitor speakers; sticky while the phone plays, because a
    /// sleeping monitor makes its output vanish (and that must not end it)
    monitor_mode: bool,
    monitor_idle_since: Option<Instant>,
    events: Option<Sender<Event>>,
}

impl Router {
    pub fn new(pw: Arc<PipeWire>, bt: Arc<Bluetooth>, passive: bool, events: Option<Sender<Event>>) -> Router {
        Router {
            pw,
            bt,
            passive,
            routes: config::load(),
            mtime: config::mtime(),
            applied: HashMap::new(),
            own_applied: HashMap::new(),
            vol_applied: HashMap::new(),
            autoconnect: HashMap::new(),
            parties: HashMap::new(),
            ee_busy: Arc::new(AtomicBool::new(false)),
            ee_done: Arc::new(AtomicU64::new(0)),
            ee_seen: 0,
            ee_tried: HashSet::new(),
            sleep: SleepGuard::default(),
            monitor_mode: false,
            monitor_idle_since: None,
            events,
        }
    }

    pub fn reload_if_changed(&mut self) -> bool {
        let m = config::mtime();
        if m == self.mtime {
            return false;
        }
        self.routes = config::load();
        self.mtime = m;
        self.applied.clear();
        self.vol_applied.clear();
        true
    }

    pub fn route(&self, address: &str) -> Option<&Route> {
        self.routes.get(&addr_key(address))
    }

    /// node.name the device's audio should go to (None = default output).
    pub fn target(&self, address: &str, snap: &Snapshot) -> Option<String> {
        let r = self.route(address)?;
        match r.sinks.len() {
            0 => None,
            1 => Some(resolve_sink(&r.sinks[0], &snap.sinks).unwrap_or_else(|| r.sinks[0].clone())),
            _ => Some(party_node(&addr_key(address))),
        }
    }

    /// Change one device's settings, save, and apply.
    pub fn update(&mut self, address: &str, change: impl FnOnce(&mut Route)) {
        let a = addr_key(address);
        let mut r = self.routes.get(&a).cloned().unwrap_or_default();
        let before = r.clone();
        change(&mut r);
        let r = r.normalize();
        if r.is_empty() {
            self.routes.remove(&a);
        } else {
            self.routes.insert(a.clone(), r.clone());
        }
        if let Err(e) = config::save(&self.routes) {
            status(format!("Could not save settings: {e}"));
        }
        self.mtime = config::mtime();
        let snap = self.pw.snapshot();
        for s in snap.streams.iter().filter(|s| s.address == a) {
            if r.sinks != before.sinks {
                self.applied.remove(&s.id);
                if r.sinks.is_empty() && !self.passive {
                    self.pw.set_target(s.id, None);
                }
            }
            if r.volume != before.volume {
                self.vol_applied.remove(&s.id);
            }
        }
        self.apply();
    }

    /// Exclude (or include) node names in Easy Effects, in a worker thread.
    pub fn exclude_from_ee(&self, names: Vec<String>, excluded: bool) {
        let (busy, done, tx) = (self.ee_busy.clone(), self.ee_done.clone(), self.events.clone());
        busy.store(true, Ordering::SeqCst);
        status("Restarting Easy Effects to update its blocklist (short audio gap)...");
        std::thread::spawn(move || {
            let ok = ee::set_excluded(&names, excluded);
            busy.store(false, Ordering::SeqCst);
            done.fetch_add(1, Ordering::SeqCst);
            if ok {
                status(if excluded {
                    "Easy Effects will leave this device alone now."
                } else {
                    "Easy Effects will process this device again."
                });
            }
            if let Some(tx) = tx {
                let _ = tx.send(Event::Pw);
            }
        });
    }

    fn autoconnect(&mut self, address: &str) {
        let due = self.autoconnect.get(address).is_none_or(|t| t.elapsed() > Duration::from_secs(60));
        if due {
            if let Some(path) = self.bt.path_of(address) {
                self.autoconnect.insert(address.to_string(), Instant::now());
                self.bt.connect(&path);
            }
        }
    }

    /// Hold the no-sleep lock while any phone is playing. Cheap; call often.
    pub fn update_sleep(&mut self) {
        if self.passive {
            return;
        }
        let snap = self.pw.snapshot();
        let mut names: Vec<String> = snap
            .streams
            .iter()
            .filter(|s| s.running)
            .map(|s| match self.bt.path_of(&s.address) {
                Some(p) => self.bt.name_of(&p),
                None => if s.desc.is_empty() { s.address.clone() } else { s.desc.clone() },
            })
            .collect();
        names.sort();
        names.dedup();
        if !names.is_empty() {
            let running = monitor_playing(&snap);
            let present = snap.sinks.iter().any(|s| s.monitor);
            if running {
                self.monitor_mode = true;
                self.monitor_idle_since = None;
            } else if present {
                // monitor output exists but is unused: the music moved elsewhere
                // (give it 15 s, it also looks like this while the monitor wakes)
                let since = *self.monitor_idle_since.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_secs(15) {
                    self.monitor_mode = false;
                }
            } else {
                self.monitor_idle_since = None; // output gone: monitor asleep, keep the mode
            }
        }
        self.sleep.update(&names, !names.is_empty() && self.monitor_mode);
        if !self.sleep.held() {
            self.monitor_mode = false;
            self.monitor_idle_since = None;
        }
        self.sleep.auto_lock();
    }

    pub fn apply(&mut self) {
        if self.passive {
            return;
        }
        let generation = self.ee_done.load(Ordering::SeqCst);
        if generation != self.ee_seen {
            self.ee_seen = generation; // Easy Effects restarted: re-send everything
            self.applied.clear();
            self.own_applied.clear();
        }
        self.update_sleep();
        let snap = self.pw.snapshot();
        crate::dbglog!("apply: ready={} sinks={:?} streams={:?}", snap.ready,
            snap.sinks.iter().map(|s| (&s.name, &s.state)).collect::<Vec<_>>(),
            snap.streams.iter().map(|s| (&s.node, s.running, &s.linked)).collect::<Vec<_>>());
        if !snap.ready {
            return;
        }
        let now = Instant::now();

        // party sinks: one helper per phone with a multi-output route
        for (addr, r) in &self.routes {
            if r.sinks.len() >= 2 {
                self.parties.entry(addr.clone()).or_insert_with(|| Party::new(addr)).ensure(r, &snap.sinks);
            }
        }
        let routes = &self.routes;
        self.parties.retain(|addr, _| routes.get(addr).is_some_and(|r| r.sinks.len() >= 2));

        let ee_busy = self.ee_busy.load(Ordering::SeqCst);
        let mut to_exclude = vec![];
        for s in &snap.streams {
            let r = self.routes.get(&s.address).cloned();
            // per-device volume
            if let Some(v) = r.as_ref().and_then(|r| r.volume) {
                if self.vol_applied.get(&s.id) != Some(&v) {
                    run(&["wpctl", "set-volume", &s.id.to_string(), &format!("{v:.3}")]);
                    self.vol_applied.insert(s.id, v);
                }
            }
            let want = self.target(&s.address, &snap);
            let prev = self.applied.get(&s.id).cloned();
            let Some(want) = want else {
                if prev.as_ref().is_some_and(|p| p.0.is_some()) {
                    self.pw.set_target(s.id, None);
                    self.applied.insert(s.id, (None, now));
                }
                continue;
            };
            let r = r.unwrap_or_default();
            // connect Bluetooth speakers this route needs
            for name in &r.sinks {
                if let Some(a) = name.strip_prefix("bt:") {
                    if resolve_sink(name, &snap.sinks).is_none() {
                        self.autoconnect(&addr_key(a));
                    }
                }
            }
            let Some(sink) = snap.sink(&want) else {
                crate::dbglog!("stream {} wants {want}: not present yet", s.node);
                continue; // not there yet
            };
            crate::dbglog!("stream {} wants {want} (serial {}), prev={:?}", s.node, sink.serial, prev);
            if prev.as_ref().is_none_or(|p| p.0.as_deref() != Some(&want)) {
                self.pw.set_target(s.id, Some(sink.serial));
                self.applied.insert(s.id, (Some(want), now));
                continue;
            }
            let since = prev.map(|p| now - p.1).unwrap_or_default();
            if s.linked.contains(&want) || since <= Duration::from_secs(3) {
                continue;
            }
            // Not where we sent it. Re-send, unless Easy Effects is grabbing it
            // (re-sending would just ping-pong with Easy Effects).
            let ee_grab = s.linked.iter().any(|l| l == EE_SINK)
                && want != EE_SINK
                && ee::captures_all()
                && !ee::blocklist().contains(&s.node);
            if !ee_grab {
                self.pw.set_target(s.id, Some(sink.serial));
                self.applied.insert(s.id, (Some(want), now));
            } else if r.ee_exclude && !ee_busy && self.ee_tried.insert(s.node.clone()) {
                // the device was excluded before; its stream name changed
                to_exclude.push(s.node.clone());
            }
        }

        // Party branches: Easy Effects grabs a branch that plays on its own
        // output device, so that output would play twice.
        for b in &snap.own_streams {
            if !b.linked.iter().any(|l| l == EE_SINK) {
                continue;
            }
            let owner = self.parties.keys().find(|a| {
                let p = party_node(a);
                b.node.starts_with(&format!("output.{p}")) || b.node.starts_with(&p)
            });
            let Some(owner) = owner else { continue };
            if !self.routes.get(owner).is_some_and(|r| r.ee_exclude) {
                continue;
            }
            if ee::blocklist().contains(&b.node) {
                // excluded, but still carries Easy Effects' old target: clear it
                if self.own_applied.get(&b.id).is_none_or(|t| now - *t > Duration::from_secs(3)) {
                    self.pw.set_target(b.id, None);
                    self.own_applied.insert(b.id, now);
                }
            } else if !ee_busy && ee::captures_all() && self.ee_tried.insert(b.node.clone()) {
                to_exclude.push(b.node.clone());
            }
        }
        if !to_exclude.is_empty() {
            self.exclude_from_ee(to_exclude, true);
        }

        let live: HashSet<u32> = snap.streams.iter().map(|s| s.id).collect();
        self.applied.retain(|id, _| live.contains(id));
        self.vol_applied.retain(|id, _| live.contains(id));
        let own: HashSet<u32> = snap.own_streams.iter().map(|s| s.id).collect();
        self.own_applied.retain(|id, _| own.contains(id));
    }

    pub fn shutdown(&mut self) {
        self.parties.clear(); // Drop stops the helpers
        if self.sleep.held() {
            self.sleep.release(false);
        }
    }
}

/// True if audio is playing on a monitor's speakers (HDMI / DisplayPort).
/// Checks the output itself, so it also works through Easy Effects or party mode.
pub fn monitor_playing(snap: &Snapshot) -> bool {
    snap.sinks.iter().any(|s| s.monitor && s.state == "running")
}
