//! Terminal UI (ratatui). Same layout and keys as the Python version.

use crate::bluez::{self, Bluetooth, Device, PromptSlot};
use crate::cli::{output_choices, sink_label};
use crate::daemon::daemon_running;
use crate::ee;
use crate::pw::{PipeWire, Snapshot};
use crate::router::{monitor_playing, Router};
use crate::util::{run as sh, status, status_init, status_text, Event, EE_SINK, OWN_PREFIX};
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event as CEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::{DefaultTerminal, Frame};
use std::collections::{BTreeMap, HashMap};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MIN_W: u16 = 60;
const MIN_H: u16 = 16;

fn ok() -> Style {
    Style::new().fg(Color::Green).add_modifier(Modifier::BOLD)
}
fn warn() -> Style {
    Style::new().fg(Color::Yellow)
}
fn accent() -> Style {
    Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
}
fn off() -> Style {
    Style::new().fg(Color::Red)
}
fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}
fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}
fn modal_style() -> Style {
    Style::new().fg(Color::Black).bg(Color::Yellow).add_modifier(Modifier::BOLD)
}

fn trunc(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}
fn pad(s: &str, n: usize) -> String {
    format!("{:<n$}", trunc(s, n))
}

const HELP: &str = "Devices
  ↑ ↓ / mouse   select (wheel scrolls, double-click connects)
  s             scan for nearby devices (30 s)
  d             receive mode: let phones find and pair with this PC
  c             connect / disconnect (pairs new devices first)
  a             connect all trusted devices
  t             trust / untrust (trusted devices reconnect by themselves)
  x             forget device
  P             Bluetooth power on / off
Audio
  r             route: choose output(s) for the selected device
                (pick \"Several outputs\" for party mode)
  l             party mode: extra delay per output
  [ ]           volume of the selected device's audio
  + -           volume of the default output
  o             default output
  e             exclude / include the device in Easy Effects
Phone
  space n b     play-pause / next / previous
Other
  ?             this help        q   quit";

struct Ui {
    bt: Arc<Bluetooth>,
    pw: Arc<PipeWire>,
    router: Router,
    rx: Receiver<Event>,
    slot: PromptSlot,
    snap: Snapshot,
    devs: Vec<Device>,
    sel: usize,
    top: usize,
    rows: HashMap<u16, usize>, // screen row -> device index (mouse)
    svc: bool,
    volume: String,
    last_click: Option<(Instant, u16)>,
}

pub fn run() -> i32 {
    let (tx, rx) = mpsc::channel();
    status_init(false, Some(tx.clone()));
    let bt = match Bluetooth::new(Some(tx.clone()), false) {
        Ok(bt) if bt.has_adapter() => bt,
        _ => {
            eprintln!("No Bluetooth adapter found.");
            return 1;
        }
    };
    let pw = {
        let tx = tx.clone();
        Arc::new(PipeWire::start(move || {
            let _ = tx.send(Event::Pw);
        }))
    };
    pw.wait_ready(Duration::from_secs(3));
    let slot: PromptSlot = Arc::new(Mutex::new(None));
    if let Err(e) = bluez::register_agent(&bt, slot.clone(), tx.clone()) {
        status(format!("Pairing agent not available: {}", bluez::short_err(&e)));
    }
    let svc = daemon_running();
    let router = Router::new(pw.clone(), bt.clone(), svc, Some(tx.clone()));
    let mut ui = Ui {
        bt: bt.clone(),
        pw,
        router,
        rx,
        slot,
        snap: Snapshot::default(),
        devs: vec![],
        sel: 0,
        top: 0,
        rows: HashMap::new(),
        svc,
        volume: "?".into(),
        last_click: None,
    };
    let mut term = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    let result = ui.main_loop(&mut term);
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    if !ui.router.passive {
        ui.router.shutdown();
    }
    bluez::unregister_agent(&bt);
    bt.shutdown();
    if let Err(e) = result {
        eprintln!("{e}");
        return 1;
    }
    0
}

impl Ui {
    fn refresh(&mut self) {
        self.snap = self.pw.snapshot();
        self.devs = self.bt.devices();
        self.sel = self.sel.min(self.devs.len().saturating_sub(1));
        let out = sh(&["wpctl", "get-volume", "@DEFAULT_AUDIO_SINK@"]);
        let parts: Vec<&str> = out.split_whitespace().collect();
        self.volume = parts
            .get(1)
            .and_then(|v| v.parse::<f64>().ok())
            .map(|v| format!("{}%{}", (v * 100.0).round(), if parts.contains(&"[MUTED]") { " (muted)" } else { "" }))
            .unwrap_or("?".into());
    }

    fn main_loop(&mut self, term: &mut DefaultTerminal) -> std::io::Result<()> {
        let mut dirty = true;
        let mut last_check = Instant::now();
        let mut last_draw = Instant::now();
        loop {
            // a pairing question from the agent
            let prompt = self.slot.lock().unwrap().take();
            if let Some(p) = prompt {
                let yes = self.confirm(term, &p.text)?;
                let _ = p.reply.try_send(yes);
                status(if yes { "Accepted." } else { "Rejected." });
                dirty = true;
            }
            while let Ok(e) = self.rx.try_recv() {
                dirty |= !matches!(e, Event::Quit);
            }
            // cheap periodic checks (BlueZ and PipeWire push their changes)
            if last_check.elapsed() > Duration::from_secs(2) {
                last_check = Instant::now();
                let svc = daemon_running();
                if svc != self.svc {
                    self.svc = svc;
                    self.router.passive = svc;
                    if svc {
                        self.router.shutdown(); // the service takes over party sinks
                    }
                    dirty = true;
                }
                dirty |= self.router.reload_if_changed();
                self.router.update_sleep();
            }
            let deadline = *self.bt.scan_deadline.lock().unwrap();
            if let Some(d) = deadline {
                if Instant::now() >= d || !self.bt.scanning() {
                    if self.bt.scanning() {
                        let _ = self.bt.set_scan(false);
                        status(format!("Scan finished after {}s. Press s to scan again.", bluez::SCAN_SECONDS));
                    }
                    *self.bt.scan_deadline.lock().unwrap() = None;
                }
                dirty |= last_draw.elapsed() >= Duration::from_secs(1); // countdown
            }
            if dirty {
                dirty = false;
                self.router.apply();
                self.refresh();
                term.draw(|f| self.draw_main(f))?;
                last_draw = Instant::now();
            }
            if !event::poll(Duration::from_millis(250))? {
                continue;
            }
            dirty = true;
            let ev = event::read()?;
            let key = match ev {
                CEvent::Key(k) if k.kind == KeyEventKind::Press => k,
                CEvent::Mouse(m) => {
                    match m.kind {
                        MouseEventKind::ScrollUp => self.sel = self.sel.saturating_sub(1),
                        MouseEventKind::ScrollDown => self.sel = (self.sel + 1).min(self.devs.len().saturating_sub(1)),
                        MouseEventKind::Down(MouseButton::Left) => {
                            if let Some(&i) = self.rows.get(&m.row) {
                                self.sel = i;
                                let double = self.last_click.is_some_and(|(t, r)| r == m.row && t.elapsed() < Duration::from_millis(400));
                                self.last_click = Some((Instant::now(), m.row));
                                if double {
                                    self.last_click = None;
                                    self.handle_key(term, KeyEvent::from(KeyCode::Char('c')))?;
                                }
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                _ => continue,
            };
            if matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
                || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
            {
                return Ok(());
            }
            self.handle_key(term, key)?;
        }
    }

    fn handle_key(&mut self, term: &mut DefaultTerminal, key: KeyEvent) -> std::io::Result<()> {
        self.refresh();
        let cur = self.devs.get(self.sel).cloned();
        let ad = self.bt.adapter();
        let res: zbus::Result<()> = match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.sel = self.sel.saturating_sub(1);
                Ok(())
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.sel = (self.sel + 1).min(self.devs.len().saturating_sub(1));
                Ok(())
            }
            KeyCode::Char('?') => {
                self.show_lines(term, HELP.lines().map(String::from).chain(["".into(), "press any key".into()]).collect())?;
                Ok(())
            }
            KeyCode::Char('d') => {
                let recv = ad.discoverable && ad.pairable;
                let r = self.bt.set_receive_mode(!recv);
                status(if recv {
                    "Receive mode off.".to_string()
                } else {
                    format!("Receive mode on for 3 minutes. On your phone, open Bluetooth and tap '{}'.", ad.alias)
                });
                r
            }
            KeyCode::Char('P') => {
                let r = self.bt.set_power(!ad.powered);
                status(if ad.powered { "Bluetooth off." } else { "Bluetooth on." });
                r
            }
            KeyCode::Char('s') => {
                let on = !self.bt.scanning();
                let r = self.bt.set_scan(on);
                status(if on {
                    format!("Scanning for {}s... new devices show as 'nearby'. Select one and press c to pair.", bluez::SCAN_SECONDS)
                } else {
                    "Scan stopped.".into()
                });
                r
            }
            KeyCode::Char('c') => {
                if let Some(d) = &cur {
                    if d.connected {
                        self.bt.disconnect(&d.path);
                    } else if !d.paired {
                        self.bt.pair_and_connect(&d.path);
                    } else {
                        self.bt.connect(&d.path);
                    }
                }
                Ok(())
            }
            KeyCode::Char('a') => {
                self.bt.connect_all();
                Ok(())
            }
            KeyCode::Char('t') => match &cur {
                Some(d) => {
                    let r = self.bt.set_trusted(&d.path, !d.trusted);
                    status(format!("{}: {}.", d.name, if d.trusted { "untrusted" } else { "trusted (auto-reconnect)" }));
                    r
                }
                None => Ok(()),
            },
            KeyCode::Char('x') => {
                if let Some(d) = &cur {
                    if self.confirm(term, &format!("Forget {}?\nYou will need to pair it again.", d.name))? {
                        self.bt.forget(&d.path);
                    }
                }
                Ok(())
            }
            KeyCode::Char('r') => {
                if let Some(d) = &cur {
                    self.choose_route(term, d)?;
                }
                Ok(())
            }
            KeyCode::Char('l') => {
                if let Some(d) = &cur {
                    self.edit_delays(term, d)?;
                }
                Ok(())
            }
            KeyCode::Char('[') | KeyCode::Char(']') => {
                if let Some(d) = &cur {
                    self.device_volume(d, if key.code == KeyCode::Char(']') { 0.05 } else { -0.05 });
                }
                Ok(())
            }
            KeyCode::Char('e') => {
                if let Some(d) = &cur {
                    self.toggle_ee(term, d)?;
                }
                Ok(())
            }
            KeyCode::Char('o') => {
                self.choose_output(term)?;
                Ok(())
            }
            KeyCode::Char(' ') => {
                let path = cur.as_ref().map(|d| d.path.as_str());
                let playing = self.bt.player(path).is_some_and(|p| p.status == "playing");
                self.bt.player_cmd(if playing { "Pause" } else { "Play" }, path);
                Ok(())
            }
            KeyCode::Char('n') => {
                self.bt.player_cmd("Next", cur.as_ref().map(|d| d.path.as_str()));
                Ok(())
            }
            KeyCode::Char('b') => {
                self.bt.player_cmd("Previous", cur.as_ref().map(|d| d.path.as_str()));
                Ok(())
            }
            KeyCode::Char('+') | KeyCode::Char('=') => {
                sh(&["wpctl", "set-volume", "-l", "1.0", "@DEFAULT_AUDIO_SINK@", "5%+"]);
                Ok(())
            }
            KeyCode::Char('-') => {
                sh(&["wpctl", "set-volume", "@DEFAULT_AUDIO_SINK@", "5%-"]);
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(e) = res {
            status(format!("Error: {}", bluez::short_err(&e)));
        }
        Ok(())
    }

    // ------------------------------------------------------------ actions

    fn choose_output(&mut self, term: &mut DefaultTerminal) -> std::io::Result<()> {
        let sinks: Vec<_> = self.snap.sinks.iter().filter(|s| !s.name.starts_with(OWN_PREFIX)).cloned().collect();
        if sinks.is_empty() {
            status("No output devices found.");
            return Ok(());
        }
        let opts: Vec<(String, Option<String>)> = sinks.iter().map(|s| (s.desc.clone(), Some(s.name.clone()))).collect();
        let cur = self.snap.default.clone();
        if let Some(Some(v)) = self.chooser(term, "Default output speaker", &opts, &cur)? {
            if let Some(s) = sinks.iter().find(|s| s.name == v) {
                sh(&["wpctl", "set-default", &s.id.to_string()]);
                status(format!("Default output set to {}.", s.desc));
            }
        }
        Ok(())
    }

    fn choose_route(&mut self, term: &mut DefaultTerminal, dev: &Device) -> std::io::Result<()> {
        const PARTY: &str = "\0party";
        let addr = dev.address.clone();
        let r = self.router.route(&addr).cloned().unwrap_or_default();
        let outs = output_choices(&self.snap, &self.devs, Some(&addr));
        let mut opts: Vec<(String, Option<String>)> = vec![("Follow default output".into(), None)];
        opts.extend(outs.iter().map(|(l, v)| (l.clone(), Some(v.clone()))));
        opts.push(("Several outputs (party mode)...".into(), Some(PARTY.into())));
        let cur = match r.sinks.len() {
            0 => None,
            1 => Some(r.sinks[0].clone()),
            _ => Some(PARTY.to_string()),
        };
        let Some(choice) = self.chooser(term, &format!("Play {} audio on", dev.name), &opts, &cur)? else { return Ok(()) };
        let mut delays = r.delays.clone();
        let sinks: Vec<String> = match choice.as_deref() {
            Some(PARTY) => {
                let pre: Vec<String> = if r.sinks.len() > 1 { r.sinks.clone() } else { vec![] };
                let Some(picked) = self.multi_chooser(term, &format!("Play {} on these outputs", dev.name), &outs, &pre)? else {
                    return Ok(());
                };
                if picked.len() < 2 {
                    status("Party mode needs at least two outputs.");
                    return Ok(());
                }
                if self.confirm(term, "Set an extra delay for any output?\n(Not needed unless one speaker plays noticeably early.)")? {
                    let o: Vec<(String, String)> = outs.iter().filter(|(_, v)| picked.contains(v)).cloned().collect();
                    if let Some(d) = self.delay_editor(term, &o, &delays)? {
                        delays = d;
                    }
                }
                picked
            }
            Some(v) => vec![v.to_string()],
            None => vec![],
        };
        // Easy Effects would override a route to anything but its own sink.
        let mut ee_exclude = r.ee_exclude;
        if !sinks.is_empty() && sinks != [EE_SINK.to_string()] && ee::captures_all() && !ee_exclude {
            ee_exclude = self.confirm(
                term,
                &format!(
                    "Easy Effects moves all app audio into itself, which would\noverride this route. Exclude {} from Easy Effects?\n(Easy Effects restarts now; about 1 second of silence.\n This device will play without effects.)",
                    dev.name
                ),
            )?;
        }
        let label = if sinks.is_empty() {
            "default output".to_string()
        } else {
            sinks.iter().map(|s| sink_label(s, &self.snap, &self.devs)).collect::<Vec<_>>().join(" + ")
        };
        let s2 = sinks.clone();
        self.router.update(&addr, move |r| {
            r.sinks = s2;
            r.delays = delays;
            r.ee_exclude = ee_exclude;
        });
        status(format!("{} audio → {label}.", dev.name));
        if ee_exclude && !sinks.is_empty() {
            let block = ee::blocklist();
            let names: Vec<String> =
                self.snap.streams.iter().filter(|s| s.address == addr && !block.contains(&s.node)).map(|s| s.node.clone()).collect();
            if !names.is_empty() {
                self.router.exclude_from_ee(names, true);
            }
        }
        Ok(())
    }

    fn edit_delays(&mut self, term: &mut DefaultTerminal, dev: &Device) -> std::io::Result<()> {
        let Some(r) = self.router.route(&dev.address).cloned().filter(|r| r.sinks.len() >= 2) else {
            status(format!("{} is not in party mode. Press r and pick several outputs.", dev.name));
            return Ok(());
        };
        let outs: Vec<(String, String)> = r.sinks.iter().map(|s| (sink_label(s, &self.snap, &self.devs), s.clone())).collect();
        if let Some(d) = self.delay_editor(term, &outs, &r.delays)? {
            self.router.update(&dev.address, |r| r.delays = d);
            status("Delays saved.");
        }
        Ok(())
    }

    fn device_volume(&mut self, dev: &Device, step: f64) {
        let live: Vec<_> = self.snap.streams.iter().filter(|s| s.address == dev.address).cloned().collect();
        let cur = self
            .router
            .route(&dev.address)
            .and_then(|r| r.volume)
            .or_else(|| live.first().and_then(|s| s.volume))
            .unwrap_or(1.0);
        let vol = ((cur + step).clamp(0.0, 1.5) * 1000.0).round() / 1000.0;
        self.router.update(&dev.address, |r| r.volume = Some(vol));
        if self.router.passive {
            for s in &live {
                sh(&["wpctl", "set-volume", &s.id.to_string(), &format!("{vol:.3}")]); // instant feedback
            }
        }
        status(format!("{} volume {}%.", dev.name, (vol * 100.0).round()));
    }

    fn toggle_ee(&mut self, term: &mut DefaultTerminal, dev: &Device) -> std::io::Result<()> {
        let names: Vec<String> = self.snap.streams.iter().filter(|s| s.address == dev.address).map(|s| s.node.clone()).collect();
        if names.is_empty() {
            status(format!("{} is not sending audio right now; play something first.", dev.name));
            return Ok(());
        }
        if ee::pid().is_none() {
            status("Easy Effects is not running.");
            return Ok(());
        }
        let block = ee::blocklist();
        let excluded = names.iter().all(|n| block.contains(n));
        let q = if excluded {
            format!("Let Easy Effects process {} again?", dev.name)
        } else {
            format!("Exclude {} from Easy Effects?\n(plays without effects)", dev.name)
        };
        if self.confirm(term, &format!("{q}\nEasy Effects restarts; about 1 second of silence."))? {
            self.router.update(&dev.address, |r| r.ee_exclude = !excluded);
            self.router.exclude_from_ee(names, !excluded);
        }
        Ok(())
    }

    // ------------------------------------------------------------ modals (blocking loops)

    fn read_key(&mut self) -> std::io::Result<KeyEvent> {
        loop {
            if let CEvent::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    return Ok(k);
                }
            }
        }
    }

    fn show(&mut self, term: &mut DefaultTerminal, lines: &[String]) -> std::io::Result<()> {
        term.draw(|f| {
            self.draw_main(f);
            draw_modal(f, lines);
        })?;
        Ok(())
    }

    fn show_lines(&mut self, term: &mut DefaultTerminal, lines: Vec<String>) -> std::io::Result<()> {
        self.show(term, &lines)?;
        self.read_key()?;
        Ok(())
    }

    fn confirm(&mut self, term: &mut DefaultTerminal, text: &str) -> std::io::Result<bool> {
        let mut lines: Vec<String> = text.lines().map(String::from).collect();
        lines.extend(["".into(), "y = yes    n = no".into()]);
        self.show(term, &lines)?;
        loop {
            match self.read_key()?.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => return Ok(true),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => return Ok(false),
                _ => {}
            }
        }
    }

    /// Pick one value. Ok(None) = cancelled; Ok(Some(v)) = chosen.
    fn chooser(
        &mut self,
        term: &mut DefaultTerminal,
        title: &str,
        opts: &[(String, Option<String>)],
        current: &Option<String>,
    ) -> std::io::Result<Option<Option<String>>> {
        let mut idx = opts.iter().position(|(_, v)| v == current).unwrap_or(0);
        loop {
            let mut lines = vec![title.to_string(), "enter = select, esc = cancel".into(), String::new()];
            lines.extend(opts.iter().enumerate().map(|(i, (l, v))| {
                format!("{}{}{}", if i == idx { "> " } else { "  " }, l, if v == current { "   [current]" } else { "" })
            }));
            self.show(term, &lines)?;
            match self.read_key()?.code {
                KeyCode::Enter => return Ok(Some(opts[idx].1.clone())),
                KeyCode::Esc | KeyCode::Char('q') => return Ok(None),
                KeyCode::Up | KeyCode::Char('k') => idx = (idx + opts.len() - 1) % opts.len(),
                KeyCode::Down | KeyCode::Char('j') => idx = (idx + 1) % opts.len(),
                _ => {}
            }
        }
    }

    fn multi_chooser(
        &mut self,
        term: &mut DefaultTerminal,
        title: &str,
        opts: &[(String, String)],
        selected: &[String],
    ) -> std::io::Result<Option<Vec<String>>> {
        let mut chosen: Vec<String> = selected.to_vec();
        let mut idx = 0;
        loop {
            let mut lines = vec![title.to_string(), "space = tick/untick, enter = done, esc = cancel".into(), String::new()];
            lines.extend(opts.iter().enumerate().map(|(i, (l, v))| {
                format!("{}{}{}", if i == idx { "> " } else { "  " }, if chosen.contains(v) { "[x] " } else { "[ ] " }, l)
            }));
            self.show(term, &lines)?;
            match self.read_key()?.code {
                KeyCode::Char(' ') => {
                    let v = &opts[idx].1;
                    if let Some(p) = chosen.iter().position(|c| c == v) {
                        chosen.remove(p);
                    } else {
                        chosen.push(v.clone());
                    }
                }
                KeyCode::Enter => return Ok(Some(opts.iter().filter(|(_, v)| chosen.contains(v)).map(|(_, v)| v.clone()).collect())),
                KeyCode::Esc | KeyCode::Char('q') => return Ok(None),
                KeyCode::Up | KeyCode::Char('k') => idx = (idx + opts.len() - 1) % opts.len(),
                KeyCode::Down | KeyCode::Char('j') => idx = (idx + 1) % opts.len(),
                _ => {}
            }
        }
    }

    fn delay_editor(
        &mut self,
        term: &mut DefaultTerminal,
        outs: &[(String, String)],
        delays: &BTreeMap<String, u32>,
    ) -> std::io::Result<Option<BTreeMap<String, u32>>> {
        let mut d = delays.clone();
        let mut idx = 0;
        loop {
            let mut lines = vec![
                "Extra delay per output (latency is already compensated".to_string(),
                "automatically; add delay if one speaker still plays early)".into(),
                "←/→ 10 ms   shift+←/→ or H/L 100 ms   0 reset   enter save   esc cancel".into(),
                String::new(),
            ];
            lines.extend(outs.iter().enumerate().map(|(i, (l, v))| {
                format!("{}{} {:>5} ms", if i == idx { "> " } else { "  " }, pad(l, 40), d.get(v).copied().unwrap_or(0))
            }));
            self.show(term, &lines)?;
            let k = self.read_key()?;
            let v = outs[idx].1.clone();
            let shift = k.modifiers.contains(KeyModifiers::SHIFT);
            let step: i64 = match k.code {
                KeyCode::Right | KeyCode::Char('l') => if shift { 100 } else { 10 },
                KeyCode::Left | KeyCode::Char('h') => if shift { -100 } else { -10 },
                KeyCode::Char('L') => 100,
                KeyCode::Char('H') => -100,
                _ => 0,
            };
            if step != 0 {
                let cur = d.get(&v).copied().unwrap_or(0) as i64;
                d.insert(v, (cur + step).clamp(0, 2000) as u32);
                continue;
            }
            match k.code {
                KeyCode::Char('0') => {
                    d.insert(v, 0);
                }
                KeyCode::Enter => {
                    d.retain(|_, ms| *ms > 0);
                    return Ok(Some(d));
                }
                KeyCode::Esc | KeyCode::Char('q') => return Ok(None),
                KeyCode::Up | KeyCode::Char('k') => idx = (idx + outs.len() - 1) % outs.len(),
                KeyCode::Down | KeyCode::Char('j') => idx = (idx + 1) % outs.len(),
                _ => {}
            }
        }
    }

    // ------------------------------------------------------------ drawing

    fn draw_main(&mut self, f: &mut Frame) {
        let area = f.area();
        let (w, h) = (area.width, area.height);
        self.rows.clear();
        if w < MIN_W || h < MIN_H {
            let t = Text::from(vec![
                Line::styled(format!("Terminal too small: {w}x{h}, need {MIN_W}x{MIN_H}."), warn()),
                Line::raw("Make the window bigger, or press q to quit."),
            ]);
            f.render_widget(Paragraph::new(t), area);
            return;
        }
        let wide = w >= 110;
        let snap = &self.snap;
        let devs = &self.devs;
        let ad = self.bt.adapter();
        let mut lines: Vec<Line> = vec![];
        let rule = || Line::styled("─".repeat(w as usize), dim());

        // header
        let svc_text = if self.svc {
            if wide { "running (routes applied in background)" } else { "running" }
        } else if wide {
            "off (bluepatch --install-service)"
        } else {
            "off"
        };
        let left = format!(" bluepatch  {}  Service: {}", ad.alias, svc_text);
        let gap = (w as usize).saturating_sub(left.chars().count() + 8);
        lines.push(Line::from(vec![
            Span::styled(" bluepatch", accent()),
            Span::raw(format!("  {}  ", ad.alias)),
            Span::raw("Service: "),
            Span::styled(svc_text, if self.svc { ok() } else { dim() }),
            Span::raw(" ".repeat(gap)),
            Span::styled("? help", dim()),
        ]));
        let recv = ad.discoverable && ad.pairable;
        let playing = snap.streams.iter().any(|s| s.running);
        let mut l2 = vec![
            Span::raw(" Bluetooth: "),
            Span::styled(if ad.powered { "ON " } else { "OFF" }, if ad.powered { ok() } else { off() }),
            Span::raw("  Receive mode: "),
            Span::styled(
                match (recv, wide) {
                    (true, true) => "ON - phone can find this PC now",
                    (false, true) => "OFF (press d to pair a new phone)",
                    (true, false) => "ON",
                    (false, false) => "OFF (d)",
                },
                if recv { ok() } else { dim() },
            ),
        ];
        if wide {
            let t = if playing && monitor_playing(snap) {
                "paused, monitor kept on (screen still locks)"
            } else if playing {
                "paused while music plays (screen still locks)"
            } else {
                "normal"
            };
            l2.push(Span::raw("    Auto-sleep: "));
            l2.push(Span::styled(t, if playing { ok() } else { dim() }));
        }
        lines.push(Line::from(l2));
        let default = snap.default.clone().unwrap_or_default();
        let out_desc = snap.sink(&default).map(|s| s.desc.clone()).unwrap_or(if default.is_empty() { "?".into() } else { default.clone() });
        lines.push(Line::from(vec![Span::raw(" Output:    "), Span::styled(format!("{out_desc}  vol {}", self.volume), accent())]));
        let sel_path = devs.get(self.sel).map(|d| d.path.clone());
        let player = self.bt.player(sel_path.as_deref());
        lines.push(match player {
            Some(p) => {
                let icon = match p.status.as_str() {
                    "playing" => "▶",
                    "paused" => "⏸",
                    "stopped" => "■",
                    _ => "·",
                };
                let title = if p.title.is_empty() { "(no track info)".to_string() } else { p.title.clone() };
                let artist = if p.artist.is_empty() { String::new() } else { format!("{} - ", p.artist) };
                Line::from(vec![
                    Span::raw(" Playing:   "),
                    Span::styled(format!("{icon} {artist}{title}"), if p.status == "playing" { ok() } else { Style::new() }),
                ])
            }
            None => Line::from(vec![Span::raw(" Playing:   "), Span::styled("-", dim())]),
        });
        lines.push(rule());

        // routing rows first, so the device list gets the remaining space
        let names_by_addr: HashMap<&str, &str> = devs.iter().map(|d| (d.address.as_str(), d.name.as_str())).collect();
        let idx_by_addr: HashMap<&str, usize> = devs.iter().enumerate().map(|(i, d)| (d.address.as_str(), i)).collect();
        let ee_block = if ee::pid().is_some() { ee::blocklist() } else { vec![] };
        let outs_label = |sinks: &[String], delays: &BTreeMap<String, u32>| -> String {
            if sinks.is_empty() {
                return "default output".into();
            }
            sinks
                .iter()
                .map(|s| {
                    let l = sink_label(s, snap, devs);
                    delays.get(s).map(|ms| format!("{l} +{ms}ms")).unwrap_or(l)
                })
                .collect::<Vec<_>>()
                .join(" + ")
        };
        let mut rows: Vec<(String, Style, Option<usize>)> = vec![];
        for s in &snap.streams {
            let r = self.router.route(&s.address).cloned().unwrap_or_default();
            let want = self.router.target(&s.address, snap);
            let now_on = if want.as_ref().is_some_and(|w| w.starts_with(OWN_PREFIX) && s.linked.contains(w)) {
                outs_label(&r.sinks, &r.delays)
            } else if s.linked.is_empty() {
                "nothing".into()
            } else {
                s.linked.iter().map(|n| snap.sink(n).map(|x| x.desc.clone()).unwrap_or(n.clone())).collect::<Vec<_>>().join(", ")
            };
            let vol = s.volume.map(|v| format!("  vol {}%", (v * 100.0).round())).unwrap_or_default();
            let name = names_by_addr.get(s.address.as_str()).map(|n| n.to_string()).unwrap_or(s.desc.clone());
            let mut text = format!("♪ {} → {now_on}{vol}", pad(&name, 20));
            let mut style = ok();
            if ee_block.contains(&s.node) {
                text += "  [no effects]";
            }
            match &want {
                Some(w) if !s.linked.contains(w) => {
                    let prev = self.router.applied.get(&s.id);
                    if snap.sink(w).is_none() {
                        text += &format!("   (wanted {}: waiting for it)", outs_label(&r.sinks, &r.delays));
                        style = warn();
                    } else if self.router.ee_busy.load(std::sync::atomic::Ordering::SeqCst) {
                        text += "   (restarting Easy Effects...)";
                        style = warn();
                    } else if self.svc || prev.is_some_and(|p| p.1.elapsed() > Duration::from_secs(3)) {
                        let hint = if s.linked.iter().any(|l| l == EE_SINK) { "  Easy Effects took it: press e" } else { "" };
                        text += &format!("   ⚠ wanted {}{hint}", outs_label(&r.sinks, &r.delays));
                        style = warn();
                    }
                }
                None => text += "   (default)",
                _ => {}
            }
            rows.push((text, style, idx_by_addr.get(s.address.as_str()).copied()));
        }
        let streaming: Vec<&str> = snap.streams.iter().map(|s| s.address.as_str()).collect();
        for (addr, r) in &self.router.routes {
            if !streaming.contains(&addr.as_str()) && !r.sinks.is_empty() {
                let name = names_by_addr.get(addr.as_str()).copied().unwrap_or(addr);
                rows.push((
                    format!("  {} → {}   (saved, waiting for audio)", pad(name, 20), outs_label(&r.sinks, &r.delays)),
                    dim(),
                    idx_by_addr.get(addr.as_str()).copied(),
                ));
            }
        }
        if rows.is_empty() {
            rows.push(("No Bluetooth audio coming in. Play music on a connected phone.".into(), dim(), None));
        }

        let y0 = lines.len() as u16; // devices heading row
        let footer = 3u16;
        let route_h = (rows.len() as u16).min(((h - y0 - footer - 4) / 2).max(1)) + 2;
        let list_h = (h - y0 - footer - route_h - 1).max(1) as usize;

        // devices
        let mut head = vec![Span::styled(" Devices", bold())];
        if self.bt.scanning() {
            let left = self.bt.scan_seconds_left().map(|s| format!(" {s}s left")).unwrap_or_default();
            head.push(Span::styled(format!("  scanning...{left} (s to stop)"), ok()));
        } else {
            head.push(Span::styled("  (s to scan nearby)", dim()));
        }
        lines.push(Line::from(head));
        if devs.is_empty() {
            lines.push(Line::styled("   No devices. Press s to scan, or d and pick this PC on your phone.", dim()));
        }
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + list_h {
            self.top = self.sel + 1 - list_h;
        }
        self.top = self.top.min(devs.len().saturating_sub(list_h));
        for (i, d) in devs.iter().enumerate().skip(self.top).take(list_h) {
            let kind = if d.icon.contains("phone") {
                "phone".to_string()
            } else if d.icon.is_empty() {
                "device".into()
            } else {
                d.icon.replace("audio-", "")
            };
            let mut tags = vec![];
            if !d.paired {
                tags.push(format!("nearby{}", d.rssi.map(|r| format!(" {r}dBm")).unwrap_or_default()));
            }
            if d.connected {
                tags.push("connected".into());
            }
            if let Some(b) = d.battery {
                tags.push(format!("bat {b}%"));
            }
            let codec = snap
                .streams
                .iter()
                .find(|s| s.address == d.address && !s.codec.is_empty())
                .map(|s| s.codec.clone())
                .or_else(|| snap.sinks.iter().find(|s| s.address == d.address && !s.codec.is_empty()).map(|s| s.codec.clone()));
            if let Some(c) = codec {
                tags.push(c.to_uppercase());
            }
            if streaming.contains(&d.address.as_str()) {
                tags.push("♪ streaming".into());
            }
            if d.trusted && wide {
                tags.push("trusted".into());
            }
            let addr = if wide { format!(" {} ", d.address) } else { " ".into() };
            let text = format!(
                " {}{} {} {}{} {}",
                if i == self.sel { "> " } else { "  " },
                if d.connected { "●" } else { "○" },
                pad(&d.name, 22),
                pad(&kind, 8),
                addr,
                tags.join(" ")
            );
            let mut style = Style::new();
            if d.connected {
                style = ok();
            }
            if i == self.sel {
                style = style.add_modifier(Modifier::REVERSED);
            }
            self.rows.insert(lines.len() as u16, i);
            lines.push(Line::styled(text, style));
        }
        let more = devs.len().saturating_sub(self.top + list_h);
        f.render_widget(Paragraph::new(Text::from(lines)), Rect::new(0, 0, w, h - footer - route_h));
        if self.top > 0 || more > 0 {
            let t = format!("{}{} {} total", if self.top > 0 { "↑" } else { " " }, if more > 0 { "↓" } else { " " }, devs.len());
            f.render_widget(Paragraph::new(Line::styled(t, dim())), Rect::new(w.saturating_sub(14), h - footer - route_h - 1, 14, 1));
        }

        // audio routing
        let ry = h - footer - route_h;
        let mut rl: Vec<Line> = vec![rule()];
        rl.push(Line::from(vec![
            Span::styled(" Audio routing", bold()),
            Span::styled(
                if wide { "  r route  l party delays  [ ] device volume  e Easy Effects" } else { "  r route  [ ] vol" },
                dim(),
            ),
        ]));
        for (i, (text, style, di)) in rows.iter().take((route_h - 2) as usize).enumerate() {
            if let Some(di) = di {
                self.rows.insert(ry + 2 + i as u16, *di);
            }
            rl.push(Line::styled(format!("   {text}"), *style));
        }
        f.render_widget(Paragraph::new(Text::from(rl)), Rect::new(0, ry, w, route_h));

        // footer
        let keys = "↑↓ select  s scan  c connect  a all  t trust  x forget  d receive  r route  l delay  [ ] dev vol  e effects  o output  space play  n/b next/prev  +/- vol  P power  ? help  q quit";
        let keys = if keys.chars().count() > (w as usize).saturating_sub(2) {
            "↑↓ select  c connect  r route  [ ] vol  s scan  d receive  ? help  q quit"
        } else {
            keys
        };
        let foot = Text::from(vec![rule(), Line::styled(format!(" {}", status_text()), warn()), Line::styled(format!(" {keys}"), dim())]);
        f.render_widget(Paragraph::new(foot), Rect::new(0, h - footer, w, footer));
    }
}

fn draw_modal(f: &mut Frame, lines: &[String]) {
    let area = f.area();
    let max_rows = area.height.saturating_sub(4) as usize;
    let lines: Vec<&String> = lines.iter().take(max_rows.max(1)).collect();
    let bw = (lines.iter().map(|l| l.chars().count()).max().unwrap_or(10) as u16 + 6).min(area.width.saturating_sub(2));
    let bh = lines.len() as u16 + 2;
    let r = Rect::new((area.width.saturating_sub(bw)) / 2, (area.height.saturating_sub(bh)) / 2, bw, bh);
    f.render_widget(Clear, r);
    let text = Text::from(lines.iter().map(|l| Line::raw(format!(" {l}"))).collect::<Vec<_>>());
    f.render_widget(Paragraph::new(text).block(Block::bordered()).style(modal_style()), r);
}
