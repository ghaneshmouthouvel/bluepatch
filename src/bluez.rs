//! Bluetooth (BlueZ over D-Bus): a live copy of adapters/devices/players,
//! updated from D-Bus signals, plus actions and the pairing agent.

use crate::util::{addr_key, status, Event};
use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type as MsgType;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::MatchRule;

const BUS: &str = "org.bluez";
pub const AGENT_PATH: &str = "/org/bluez/bluepatch_agent";
const A2DP_SINK_UUID: &str = "0000110b-0000-1000-8000-00805f9b34fb"; // can play audio (speaker)
pub const SCAN_SECONDS: u64 = 30;

type Props = HashMap<String, OwnedValue>;
type Objects = HashMap<String, HashMap<String, Props>>;

#[derive(Clone, Debug, Default)]
pub struct Device {
    pub path: String,
    pub name: String,
    pub address: String,
    pub icon: String,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    pub battery: Option<u8>,
    pub rssi: Option<i16>,
    pub can_play_audio: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Adapter {
    pub alias: String,
    pub powered: bool,
    pub discoverable: bool,
    pub pairable: bool,
    pub discovering: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Player {
    pub path: String,
    pub status: String,
    pub title: String,
    pub artist: String,
}

// ---------------------------------------------------------------- value helpers

fn s(p: &Props, k: &str) -> Option<String> {
    match p.get(k).map(|v| &**v) {
        Some(Value::Str(x)) => Some(x.to_string()),
        Some(Value::ObjectPath(x)) => Some(x.to_string()),
        _ => None,
    }
}
fn b(p: &Props, k: &str) -> bool {
    matches!(p.get(k).map(|v| &**v), Some(Value::Bool(true)))
}
fn strings(p: &Props, k: &str) -> Vec<String> {
    match p.get(k).map(|v| &**v) {
        Some(Value::Array(a)) => a.iter().filter_map(|x| if let Value::Str(s) = x { Some(s.to_string()) } else { None }).collect(),
        _ => vec![],
    }
}
fn dict_str(p: &Props, k: &str, key: &str) -> String {
    let Some(Value::Dict(d)) = p.get(k).map(|v| &**v) else { return String::new() };
    for (dk, dv) in d.iter() {
        if matches!(dk, Value::Str(x) if x.to_string() == key) {
            let inner = if let Value::Value(v) = dv { &**v } else { dv };
            if let Value::Str(x) = inner {
                return x.to_string();
            }
        }
    }
    String::new()
}

// ---------------------------------------------------------------- Bluetooth

pub struct Bluetooth {
    pub conn: Connection,
    objects: Arc<Mutex<Objects>>,
    pub scan_deadline: Mutex<Option<Instant>>,
    receive_mode_set_by_us: Mutex<bool>,
    scan_set_by_us: Mutex<bool>,
}

impl Bluetooth {
    /// `events`: where to report changes (None = one-shot copy, no watching).
    /// `only_routing`: report only changes that can affect routing; the phone
    /// sends its playback position every second while playing.
    pub fn new(events: Option<Sender<Event>>, only_routing: bool) -> zbus::Result<Arc<Bluetooth>> {
        let conn = Connection::system()?;
        let bt = Arc::new(Bluetooth {
            objects: Arc::new(Mutex::new(load_objects(&conn)?)),
            conn,
            scan_deadline: Mutex::new(None),
            receive_mode_set_by_us: Mutex::new(false),
            scan_set_by_us: Mutex::new(false),
        });
        if let Some(tx) = events {
            bt.watch(tx, only_routing)?;
        }
        Ok(bt)
    }

    fn watch(&self, tx: Sender<Event>, only_routing: bool) -> zbus::Result<()> {
        let rule = MatchRule::builder().msg_type(MsgType::Signal).sender(BUS)?.build();
        let it = MessageIterator::for_match_rule(rule, &self.conn, None)?;
        let (objects, tx2) = (self.objects.clone(), tx.clone());
        std::thread::Builder::new().name("bluez-signals".into()).spawn(move || {
            for msg in it.flatten() {
                let h = msg.header();
                let (Some(iface), Some(member), Some(path)) = (h.interface(), h.member(), h.path()) else { continue };
                let notify = match (iface.as_str(), member.as_str()) {
                    ("org.freedesktop.DBus.ObjectManager", "InterfacesAdded") => {
                        let Ok((p, ifaces)) = msg.body().deserialize::<(OwnedObjectPath, HashMap<String, Props>)>() else { continue };
                        let mut o = objects.lock().unwrap();
                        let e = o.entry(p.to_string()).or_default();
                        e.extend(ifaces);
                        true
                    }
                    ("org.freedesktop.DBus.ObjectManager", "InterfacesRemoved") => {
                        let Ok((p, ifaces)) = msg.body().deserialize::<(OwnedObjectPath, Vec<String>)>() else { continue };
                        let mut o = objects.lock().unwrap();
                        if let Some(e) = o.get_mut(p.as_str()) {
                            for i in ifaces {
                                e.remove(&i);
                            }
                            if e.is_empty() {
                                o.remove(p.as_str());
                            }
                        }
                        true
                    }
                    ("org.freedesktop.DBus.Properties", "PropertiesChanged") => {
                        let Ok((i, changed, invalidated)) = msg.body().deserialize::<(String, Props, Vec<String>)>() else { continue };
                        let relevant = !only_routing || routing_relevant(&i, changed.keys());
                        let mut o = objects.lock().unwrap();
                        if let Some(p) = o.get_mut(path.as_str()).and_then(|e| e.get_mut(&i)) {
                            p.extend(changed);
                            for k in invalidated {
                                p.remove(&k);
                            }
                        }
                        relevant
                    }
                    _ => false,
                };
                if notify && tx2.send(Event::Bt).is_err() {
                    break;
                }
            }
        })?;
        // bluetoothd restarted: reload everything
        let rule = MatchRule::builder()
            .msg_type(MsgType::Signal)
            .interface("org.freedesktop.DBus")?
            .member("NameOwnerChanged")?
            .arg(0, BUS)?
            .build();
        let it = MessageIterator::for_match_rule(rule, &self.conn, None)?;
        let (objects, conn) = (self.objects.clone(), self.conn.clone());
        std::thread::Builder::new().name("bluez-owner".into()).spawn(move || {
            for _ in it.flatten() {
                std::thread::sleep(Duration::from_millis(500));
                if let Ok(o) = load_objects(&conn) {
                    *objects.lock().unwrap() = o;
                }
                if tx.send(Event::Bt).is_err() {
                    break;
                }
            }
        })?;
        Ok(())
    }

    // -- reads

    fn adapter_path(&self) -> Option<String> {
        let o = self.objects.lock().unwrap();
        let mut paths: Vec<&String> = o.iter().filter(|(_, i)| i.contains_key("org.bluez.Adapter1")).map(|(p, _)| p).collect();
        paths.sort();
        paths.first().map(|p| p.to_string())
    }

    pub fn adapter(&self) -> Adapter {
        let Some(path) = self.adapter_path() else { return Adapter::default() };
        let o = self.objects.lock().unwrap();
        let Some(p) = o.get(&path).and_then(|i| i.get("org.bluez.Adapter1")) else { return Adapter::default() };
        Adapter {
            alias: s(p, "Alias").unwrap_or_default(),
            powered: b(p, "Powered"),
            discoverable: b(p, "Discoverable"),
            pairable: b(p, "Pairable"),
            discovering: b(p, "Discovering"),
        }
    }

    pub fn has_adapter(&self) -> bool {
        self.adapter_path().is_some()
    }

    pub fn devices(&self) -> Vec<Device> {
        let prefix = self.adapter_path().unwrap_or_else(|| "/".into());
        let o = self.objects.lock().unwrap();
        let mut out = vec![];
        for (path, ifaces) in o.iter() {
            let Some(d) = ifaces.get("org.bluez.Device1") else { continue };
            if !path.starts_with(&prefix) {
                continue;
            }
            let known = b(d, "Paired") || b(d, "Connected");
            if !known && s(d, "Name").is_none() {
                continue; // nearby devices without a name are noise
            }
            let uuids = strings(d, "UUIDs");
            let battery = match ifaces.get("org.bluez.Battery1").and_then(|p| p.get("Percentage")).map(|v| &**v) {
                Some(Value::U8(x)) => Some(*x),
                _ => None,
            };
            let rssi = match d.get("RSSI").map(|v| &**v) {
                Some(Value::I16(x)) => Some(*x),
                _ => None,
            };
            let address = s(d, "Address").unwrap_or_default().to_uppercase();
            out.push(Device {
                path: path.clone(),
                name: s(d, "Alias").or_else(|| s(d, "Name")).unwrap_or_else(|| address.clone()),
                icon: s(d, "Icon").unwrap_or_default(),
                paired: b(d, "Paired"),
                trusted: b(d, "Trusted"),
                connected: b(d, "Connected"),
                battery,
                rssi,
                can_play_audio: uuids.iter().any(|u| u == A2DP_SINK_UUID),
                address,
            });
        }
        out.sort_by_key(|d| {
            (!d.connected, !d.paired, !d.icon.contains("phone"), -(d.rssi.unwrap_or(-999) as i32), d.name.to_lowercase())
        });
        out
    }

    pub fn path_of(&self, address: &str) -> Option<String> {
        let a = addr_key(address);
        self.devices().into_iter().find(|d| d.address == a).map(|d| d.path)
    }

    pub fn name_of(&self, path: &str) -> String {
        let o = self.objects.lock().unwrap();
        o.get(path)
            .and_then(|i| i.get("org.bluez.Device1"))
            .and_then(|d| s(d, "Alias").or_else(|| s(d, "Name")))
            .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path).to_string())
    }

    /// AVRCP player of a device (or the first one).
    pub fn player(&self, device_path: Option<&str>) -> Option<Player> {
        let o = self.objects.lock().unwrap();
        let mut players: Vec<(&String, &Props)> =
            o.iter().filter_map(|(p, i)| Some((p, i.get("org.bluez.MediaPlayer1")?))).collect();
        players.sort_by_key(|(p, _)| p.to_string());
        let pick = device_path
            .and_then(|dp| players.iter().find(|(p, _)| p.starts_with(&format!("{dp}/"))))
            .or_else(|| players.first())?;
        Some(Player {
            path: pick.0.clone(),
            status: s(pick.1, "Status").unwrap_or_default(),
            title: dict_str(pick.1, "Track", "Title"),
            artist: dict_str(pick.1, "Track", "Artist"),
        })
    }

    pub fn scanning(&self) -> bool {
        self.adapter().discovering
    }

    pub fn scan_seconds_left(&self) -> Option<u64> {
        self.scan_deadline.lock().unwrap().map(|d| d.saturating_duration_since(Instant::now()).as_secs() + 1)
    }

    // -- actions

    fn set_prop(&self, path: &str, iface: &str, name: &str, value: Value<'_>) -> zbus::Result<()> {
        self.conn.call_method(Some(BUS), path, Some("org.freedesktop.DBus.Properties"), "Set", &(iface, name, value))?;
        Ok(())
    }

    fn adapter_call(&self, method: &str) -> zbus::Result<()> {
        let path = self.adapter_path().ok_or_else(|| zbus::Error::Failure("no adapter".into()))?;
        self.conn.call_method(Some(BUS), path.as_str(), Some("org.bluez.Adapter1"), method, &())?;
        Ok(())
    }

    pub fn set_power(&self, on: bool) -> zbus::Result<()> {
        let path = self.adapter_path().unwrap_or_default();
        self.set_prop(&path, "org.bluez.Adapter1", "Powered", Value::from(on))
    }

    pub fn set_receive_mode(&self, on: bool) -> zbus::Result<()> {
        let path = self.adapter_path().unwrap_or_default();
        let a = "org.bluez.Adapter1";
        if on {
            self.set_prop(&path, a, "Powered", Value::from(true))?;
            self.set_prop(&path, a, "DiscoverableTimeout", Value::from(180u32))?;
            self.set_prop(&path, a, "PairableTimeout", Value::from(180u32))?;
        }
        self.set_prop(&path, a, "Pairable", Value::from(on))?;
        self.set_prop(&path, a, "Discoverable", Value::from(on))?;
        *self.receive_mode_set_by_us.lock().unwrap() = on;
        Ok(())
    }

    pub fn set_scan(&self, on: bool) -> zbus::Result<()> {
        let path = self.adapter_path().unwrap_or_default();
        if on {
            self.set_prop(&path, "org.bluez.Adapter1", "Powered", Value::from(true))?;
            let mut filter: HashMap<&str, Value> = HashMap::new();
            filter.insert("Transport", Value::from("bredr")); // classic BT: phones, speakers
            self.conn.call_method(Some(BUS), path.as_str(), Some("org.bluez.Adapter1"), "SetDiscoveryFilter", &(filter,))?;
            self.adapter_call("StartDiscovery")?;
            *self.scan_deadline.lock().unwrap() = Some(Instant::now() + Duration::from_secs(SCAN_SECONDS));
        } else {
            self.adapter_call("StopDiscovery")?;
            *self.scan_deadline.lock().unwrap() = None;
        }
        *self.scan_set_by_us.lock().unwrap() = on;
        Ok(())
    }

    pub fn set_trusted(&self, path: &str, on: bool) -> zbus::Result<()> {
        self.set_prop(path, "org.bluez.Device1", "Trusted", Value::from(on))
    }

    fn call_device(&self, path: &str, iface: &str, method: &str) -> zbus::Result<()> {
        self.conn.call_method(Some(BUS), path, Some(iface), method, &())?;
        Ok(())
    }

    /// Run a slow device call in the background; report the result as status.
    fn background(self: &Arc<Self>, path: String, iface: &'static str, method: &'static str, done: String) {
        let me = self.clone();
        std::thread::spawn(move || match me.call_device(&path, iface, method) {
            Ok(()) => status(done),
            Err(e) => status(format!("{method} failed: {}", short_err(&e))),
        });
    }

    pub fn connect(self: &Arc<Self>, path: &str) {
        let name = self.name_of(path);
        status(format!("Connecting {name}..."));
        self.background(path.into(), "org.bluez.Device1", "Connect", format!("Connected {name}."));
    }

    pub fn disconnect(self: &Arc<Self>, path: &str) {
        let name = self.name_of(path);
        status(format!("Disconnecting {name}..."));
        self.background(path.into(), "org.bluez.Device1", "Disconnect", format!("Disconnected {name}."));
    }

    pub fn connect_sync(&self, path: &str, on: bool) -> zbus::Result<()> {
        self.call_device(path, "org.bluez.Device1", if on { "Connect" } else { "Disconnect" })
    }

    pub fn connect_all(self: &Arc<Self>) {
        let todo: Vec<Device> = self.devices().into_iter().filter(|d| d.paired && d.trusted && !d.connected).collect();
        for d in &todo {
            self.connect(&d.path);
        }
        if todo.is_empty() {
            status("All trusted devices are already connected.");
        } else {
            status(format!("Connecting {} device(s): {}", todo.len(), todo.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ")));
        }
    }

    pub fn pair_and_connect(self: &Arc<Self>, path: &str) {
        let (me, path, name) = (self.clone(), path.to_string(), self.name_of(path));
        status(format!("Pairing with {name}... confirm the code on both devices."));
        std::thread::spawn(move || match me.call_device(&path, "org.bluez.Device1", "Pair") {
            Ok(()) => {
                let _ = me.set_trusted(&path, true);
                me.connect(&path);
            }
            Err(e) => status(format!("Pairing with {name} failed: {}", short_err(&e))),
        });
    }

    pub fn forget(self: &Arc<Self>, path: &str) {
        let (me, path, name) = (self.clone(), path.to_string(), self.name_of(path));
        std::thread::spawn(move || {
            let adapter = me.adapter_path().unwrap_or_default();
            let p = zbus::zvariant::ObjectPath::try_from(path.as_str()).map(OwnedObjectPath::from);
            let r = p.map_err(zbus::Error::from).and_then(|p| {
                me.conn.call_method(Some(BUS), adapter.as_str(), Some("org.bluez.Adapter1"), "RemoveDevice", &(p,))
            });
            match r {
                Ok(_) => status(format!("Forgot {name}.")),
                Err(e) => status(format!("Forget failed: {}", short_err(&e))),
            }
        });
    }

    pub fn player_cmd(self: &Arc<Self>, cmd: &'static str, device_path: Option<&str>) {
        match self.player(device_path) {
            Some(p) => self.background(p.path, "org.bluez.MediaPlayer1", cmd, format!("{cmd} sent.")),
            None => status("No phone media controls available (connect a phone first)."),
        }
    }

    /// Undo what we turned on (scan, receive mode).
    pub fn shutdown(&self) {
        if *self.scan_set_by_us.lock().unwrap() && self.scanning() {
            let _ = self.set_scan(false);
        }
        if *self.receive_mode_set_by_us.lock().unwrap() {
            let _ = self.set_receive_mode(false);
        }
    }
}

fn routing_relevant<'a>(iface: &str, mut keys: impl Iterator<Item = &'a String>) -> bool {
    let wanted: &[&str] = match iface {
        "org.bluez.Device1" => &["Connected", "Paired", "Trusted", "Alias", "Name", "UUIDs"],
        "org.bluez.Adapter1" => &["Powered"],
        _ => return false,
    };
    keys.any(|k| wanted.contains(&k.as_str()))
}

fn load_objects(conn: &Connection) -> zbus::Result<Objects> {
    let msg = conn.call_method(Some(BUS), "/", Some("org.freedesktop.DBus.ObjectManager"), "GetManagedObjects", &())?;
    let raw: HashMap<OwnedObjectPath, HashMap<String, Props>> = msg.body().deserialize()?;
    Ok(raw.into_iter().map(|(p, i)| (p.to_string(), i)).collect())
}

pub fn short_err(e: &zbus::Error) -> String {
    match e {
        zbus::Error::MethodError(_, Some(m), _) => m.clone(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------- pairing agent (UI only)

/// A yes/no question from the agent, answered by the UI.
pub struct Prompt {
    pub text: String,
    pub reply: async_channel::Sender<bool>,
}

pub type PromptSlot = Arc<Mutex<Option<Prompt>>>;

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Rejected(String),
}

struct Agent {
    bt: Arc<Bluetooth>,
    slot: PromptSlot,
    tx: Sender<Event>,
}

impl Agent {
    async fn ask(&self, text: String) -> bool {
        let (rtx, rrx) = async_channel::bounded(1);
        {
            let mut slot = self.slot.lock().unwrap();
            if slot.is_some() {
                return false; // one question at a time
            }
            *slot = Some(Prompt { text, reply: rtx });
        }
        let _ = self.tx.send(Event::Prompt);
        rrx.recv().await.unwrap_or(false)
    }
}

#[zbus::interface(name = "org.bluez.Agent1")]
impl Agent {
    fn release(&self) {}

    async fn authorize_service(&self, device: OwnedObjectPath, _uuid: String) -> Result<(), AgentError> {
        let d = self.bt.devices().into_iter().find(|d| d.path == device.as_str());
        if d.as_ref().is_some_and(|d| d.trusted) {
            return Ok(());
        }
        let name = self.bt.name_of(device.as_str());
        if self.ask(format!("Allow {name} to connect?")).await { Ok(()) } else { Err(AgentError::Rejected("Rejected by user".into())) }
    }

    async fn request_confirmation(&self, device: OwnedObjectPath, passkey: u32) -> Result<(), AgentError> {
        let name = self.bt.name_of(device.as_str());
        if self.ask(format!("Pair with {name}?\nCheck the phone shows: {passkey:06}")).await {
            let _ = self.bt.set_trusted(device.as_str(), true);
            Ok(())
        } else {
            Err(AgentError::Rejected("Rejected by user".into()))
        }
    }

    async fn request_authorization(&self, device: OwnedObjectPath) -> Result<(), AgentError> {
        let name = self.bt.name_of(device.as_str());
        if self.ask(format!("Pair with {name}?")).await {
            let _ = self.bt.set_trusted(device.as_str(), true);
            Ok(())
        } else {
            Err(AgentError::Rejected("Rejected by user".into()))
        }
    }

    fn request_pin_code(&self, device: OwnedObjectPath) -> String {
        status(format!("{} asked for PIN; using 0000", self.bt.name_of(device.as_str())));
        "0000".into()
    }

    fn request_passkey(&self, _device: OwnedObjectPath) -> Result<u32, AgentError> {
        Err(AgentError::Rejected("Passkey entry not supported".into()))
    }

    fn display_passkey(&self, device: OwnedObjectPath, passkey: u32, _entered: u16) {
        status(format!("Passkey for {}: {passkey:06}", self.bt.name_of(device.as_str())));
    }

    fn display_pin_code(&self, device: OwnedObjectPath, pincode: String) {
        status(format!("PIN for {}: {pincode}", self.bt.name_of(device.as_str())));
    }

    fn cancel(&self) {
        if let Some(p) = self.slot.lock().unwrap().take() {
            let _ = p.reply.try_send(false);
        }
        status("Pairing cancelled by the other device.");
    }
}

/// Register our agent as the default one (while the UI runs).
pub fn register_agent(bt: &Arc<Bluetooth>, slot: PromptSlot, tx: Sender<Event>) -> zbus::Result<()> {
    bt.conn.object_server().at(AGENT_PATH, Agent { bt: bt.clone(), slot, tx })?;
    let p = zbus::zvariant::ObjectPath::try_from(AGENT_PATH)?;
    let mgr = Some("org.bluez.AgentManager1");
    // fails harmlessly if already registered
    let _ = bt.conn.call_method(Some(BUS), "/org/bluez", mgr, "RegisterAgent", &(p.clone(), "DisplayYesNo"));
    bt.conn.call_method(Some(BUS), "/org/bluez", mgr, "RequestDefaultAgent", &(p,))?;
    Ok(())
}

pub fn unregister_agent(bt: &Bluetooth) {
    if let Ok(p) = zbus::zvariant::ObjectPath::try_from(AGENT_PATH) {
        let _ = bt.conn.call_method(Some(BUS), "/org/bluez", Some("org.bluez.AgentManager1"), "UnregisterAgent", &(p,));
    }
}
