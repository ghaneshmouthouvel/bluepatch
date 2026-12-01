//! Live view of the PipeWire graph, using libpipewire directly (no pw-dump).
//!
//! A background thread runs the PipeWire main loop and keeps a `Snapshot` of
//! just what bluepatch needs: sinks, Bluetooth streams, links and the default
//! output. Other threads read the snapshot and send commands (set a stream's
//! target) through a PipeWire channel.

use crate::util::{addr_key, OWN_PREFIX};
use pipewire as pw;
use pw::metadata::Metadata;
use pw::node::{Node, NodeChangeMask, NodeState};
use pw::proxy::{Listener, ProxyT};
use pw::spa;
use pw::types::ObjectType;
use spa::pod::deserialize::PodDeserializer;
use spa::pod::{Value, ValueArray};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Sink {
    pub id: u32,
    pub serial: u64,
    pub name: String,
    pub desc: String,
    pub address: String, // Bluetooth speaker address, "" otherwise
    pub codec: String,
    pub state: String,
    pub monitor: bool, // HDMI / DisplayPort: speakers in a monitor or TV
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Stream {
    pub id: u32,
    pub address: String,
    pub node: String,
    pub desc: String,
    pub codec: String,
    pub running: bool,
    pub volume: Option<f64>,
    pub linked: Vec<String>, // node names it plays into
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct OwnStream {
    pub id: u32,
    pub node: String,
    pub linked: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Snapshot {
    pub ready: bool,
    pub sinks: Vec<Sink>,
    pub default: Option<String>,
    pub streams: Vec<Stream>, // audio coming in from Bluetooth devices (phones)
    pub own_streams: Vec<OwnStream>, // party-mode branches
}

impl Snapshot {
    pub fn sink(&self, name: &str) -> Option<&Sink> {
        self.sinks.iter().find(|s| s.name == name)
    }
}

enum Cmd {
    SetTarget { stream: u32, serial: Option<u64> },
}

pub struct PipeWire {
    snap: Arc<(Mutex<Snapshot>, Condvar)>,
    tx: Arc<Mutex<Option<pw::channel::Sender<Cmd>>>>,
}

impl PipeWire {
    /// Start the background thread. `notify` runs (on that thread) whenever
    /// the snapshot changes.
    pub fn start(notify: impl Fn() + Send + Sync + 'static) -> PipeWire {
        let notify: Notify = Arc::new(notify);
        let snap = Arc::new((Mutex::new(Snapshot::default()), Condvar::new()));
        let tx = Arc::new(Mutex::new(None));
        let (s2, t2) = (snap.clone(), tx.clone());
        std::thread::Builder::new()
            .name("pipewire".into())
            .spawn(move || {
                pw::init();
                loop {
                    let (sender, receiver) = pw::channel::channel();
                    *t2.lock().unwrap() = Some(sender);
                    let _ = run_loop(&s2, notify.clone(), receiver); // returns when PipeWire goes away
                    *t2.lock().unwrap() = None;
                    *s2.0.lock().unwrap() = Snapshot::default();
                    notify();
                    std::thread::sleep(Duration::from_secs(2));
                }
            })
            .expect("pipewire thread");
        PipeWire { snap, tx }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snap.0.lock().unwrap().clone()
    }

    /// Wait until the first full view is in (command line use).
    pub fn wait_ready(&self, timeout: Duration) -> bool {
        let (m, cv) = &*self.snap;
        let g = cv.wait_timeout_while(m.lock().unwrap(), timeout, |s| !s.ready).unwrap();
        g.0.ready
    }

    /// Send a stream to a sink (by serial), or back to the default output.
    pub fn set_target(&self, stream: u32, serial: Option<u64>) {
        if let Some(tx) = &*self.tx.lock().unwrap() {
            let _ = tx.send(Cmd::SetTarget { stream, serial });
        }
    }
}

#[derive(Default)]
struct NodeData {
    props: HashMap<String, String>,
    state: String,
    volume: Option<f64>,
}

#[derive(Default)]
struct Inner {
    nodes: HashMap<u32, NodeData>,
    links: HashMap<u32, (u32, u32)>,
    default_sink: Option<String>,
    metadata: Option<(u32, Metadata)>,
    keep: HashMap<u32, (Box<dyn ProxyT>, Box<dyn Listener>)>, // keeps proxies alive
    ready: bool,
}

const SPA_PROP_MUTE: u32 = 0x10004;
const SPA_PROP_CHANNEL_VOLUMES: u32 = 0x10008;

type Notify = Arc<dyn Fn() + Send + Sync>;

fn run_loop(
    snap: &Arc<(Mutex<Snapshot>, Condvar)>,
    notify: Notify,
    receiver: pw::channel::Receiver<Cmd>,
) -> Result<(), pw::Error> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let inner = Rc::new(RefCell::new(Inner::default()));

    // rebuild the snapshot from `inner`; notify only if it changed
    let rebuild: Rc<dyn Fn()> = {
        let (inner, snap) = (inner.clone(), snap.clone());
        Rc::new(move || {
            let new = build(&inner.borrow());
            let (m, cv) = &*snap;
            let mut cur = m.lock().unwrap();
            if *cur != new {
                *cur = new;
                drop(cur);
                cv.notify_all();
                notify();
            }
        })
    };

    // core errors on id 0 mean the connection is gone: leave and reconnect
    let ml = mainloop.downgrade();
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _seq, _res, _msg| {
            if id == pw::core::PW_ID_CORE {
                if let Some(ml) = ml.upgrade() {
                    ml.quit();
                }
            }
        })
        .register();

    // two sync round trips: the first returns after all globals are announced,
    // the second after the info of the nodes we bound has arrived
    let first = Rc::new(std::cell::Cell::new(core.sync(0)?.seq()));
    let second = Rc::new(std::cell::Cell::new(-1));
    let _done = {
        let (core_w, inner, rebuild, first, second) =
            (core.downgrade(), inner.clone(), rebuild.clone(), first.clone(), second.clone());
        core.add_listener_local()
            .done(move |id, seq| {
                if id != pw::core::PW_ID_CORE {
                    return;
                }
                if seq.seq() == first.get() {
                    if let Some(c) = core_w.upgrade() {
                        if let Ok(s) = c.sync(0) {
                            second.set(s.seq());
                        }
                    }
                } else if seq.seq() == second.get() {
                    inner.borrow_mut().ready = true;
                    rebuild();
                }
            })
            .register()
    };

    let _registry_listener = {
        let (reg_w, inner, rebuild) = (registry.downgrade(), inner.clone(), rebuild.clone());
        let (inner2, rebuild2) = (inner.clone(), rebuild.clone());
        registry
            .add_listener_local()
            .global(move |obj| {
                let Some(registry) = reg_w.upgrade() else { return };
                let props = obj.props.as_ref();
                let get = |k: &str| props.and_then(|p| p.get(k)).unwrap_or("").to_string();
                match obj.type_ {
                    ObjectType::Node => {
                        let class = get("media.class");
                        if !matches!(class.as_str(), "Audio/Sink" | "Stream/Output/Audio" | "Audio/Source") {
                            return;
                        }
                        let Ok(node) = registry.bind::<Node, _>(obj) else { return };
                        let id = obj.id;
                        if class == "Stream/Output/Audio" {
                            node.subscribe_params(&[spa::param::ParamType::Props]); // stream volume
                        }
                        let (i1, r1, i2, r2) = (inner.clone(), rebuild.clone(), inner.clone(), rebuild.clone());
                        let listener = node
                            .add_listener_local()
                            .info(move |info| {
                                {
                                    let mut inner = i1.borrow_mut();
                                    let n = inner.nodes.entry(id).or_default();
                                    // props are only sent when they changed; a state-only
                                    // update carries none, and must not wipe what we have
                                    let first = n.props.is_empty();
                                    if first || info.change_mask().contains(NodeChangeMask::PROPS) {
                                        if let Some(p) = info.props() {
                                            n.props = p.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
                                        }
                                    }
                                    n.state = match info.state() {
                                        NodeState::Running => "running",
                                        NodeState::Idle => "idle",
                                        NodeState::Suspended => "suspended",
                                        NodeState::Creating => "creating",
                                        NodeState::Error(_) => "error",
                                    }
                                    .into();
                                }
                                r1();
                            })
                            .param(move |_seq, id_, _index, _next, param| {
                                if id_ != spa::param::ParamType::Props {
                                    return;
                                }
                                let Some(pod) = param else { return };
                                if let Some(v) = parse_volume(pod.as_bytes()) {
                                    if let Some(n) = i2.borrow_mut().nodes.get_mut(&id) {
                                        n.volume = Some(v);
                                    }
                                    r2();
                                }
                            })
                            .register();
                        inner.borrow_mut().keep.insert(id, (Box::new(node), Box::new(listener)));
                    }
                    ObjectType::Link => {
                        let (o, i) = (get("link.output.node").parse(), get("link.input.node").parse());
                        if let (Ok(o), Ok(i)) = (o, i) {
                            inner.borrow_mut().links.insert(obj.id, (o, i));
                            rebuild();
                        }
                    }
                    ObjectType::Metadata if get("metadata.name") == "default" => {
                        let Ok(md) = registry.bind::<Metadata, _>(obj) else { return };
                        let (i1, r1) = (inner.clone(), rebuild.clone());
                        let listener = md
                            .add_listener_local()
                            .property(move |subject, key, _type, value| {
                                if subject == 0 && key == Some("default.audio.sink") {
                                    let name = value
                                        .and_then(|v| serde_json::from_str::<serde_json::Value>(v).ok())
                                        .and_then(|v| v.get("name")?.as_str().map(String::from));
                                    i1.borrow_mut().default_sink = name;
                                    r1();
                                }
                                0
                            })
                            .register();
                        let mut inn = inner.borrow_mut();
                        // keep a second handle for set_property; the listener holds the first
                        if let Ok(md2) = registry.bind::<Metadata, _>(obj) {
                            inn.metadata = Some((obj.id, md2));
                        }
                        inn.keep.insert(obj.id, (Box::new(md), Box::new(listener)));
                    }
                    _ => {}
                }
            })
            .global_remove(move |id| {
                let mut inner = inner2.borrow_mut();
                let changed = inner.nodes.remove(&id).is_some() | inner.links.remove(&id).is_some();
                inner.keep.remove(&id);
                if inner.metadata.as_ref().is_some_and(|(mid, _)| *mid == id) {
                    inner.metadata = None;
                }
                drop(inner);
                if changed {
                    rebuild2();
                }
            })
            .register()
    };

    let _cmds = {
        let inner = inner.clone();
        receiver.attach(mainloop.loop_(), move |cmd| match cmd {
            Cmd::SetTarget { stream, serial } => {
                let inner = inner.borrow();
                let Some((_, md)) = &inner.metadata else { return };
                match serial {
                    Some(s) => md.set_property(stream, "target.object", Some("Spa:Id"), Some(&s.to_string())),
                    None => {
                        md.set_property(stream, "target.object", None, None);
                        md.set_property(stream, "target.node", None, None);
                    }
                }
            }
        })
    };

    mainloop.run();
    Ok(())
}

fn parse_volume(bytes: &[u8]) -> Option<f64> {
    let (_, value) = PodDeserializer::deserialize_any_from(bytes).ok()?;
    let Value::Object(obj) = value else { return None };
    for p in obj.properties {
        if p.key == SPA_PROP_CHANNEL_VOLUMES {
            if let Value::ValueArray(ValueArray::Float(v)) = p.value {
                if !v.is_empty() {
                    let avg = v.iter().map(|x| *x as f64).sum::<f64>() / v.len() as f64;
                    return Some(avg.cbrt()); // cubic, like wpctl
                }
            }
        }
        let _ = SPA_PROP_MUTE;
    }
    None
}

fn build(inner: &Inner) -> Snapshot {
    let name_of = |id: &u32| inner.nodes.get(id).and_then(|n| n.props.get("node.name").cloned());
    let linked = |id: u32| {
        let mut v: Vec<String> = inner.links.values().filter(|(o, _)| *o == id).filter_map(|(_, i)| name_of(i)).collect();
        v.sort();
        v.dedup();
        v
    };
    let mut snap = Snapshot { ready: inner.ready, default: inner.default_sink.clone(), ..Default::default() };
    let mut ids: Vec<&u32> = inner.nodes.keys().collect();
    ids.sort();
    for id in ids {
        let n = &inner.nodes[id];
        let p = |k: &str| n.props.get(k).cloned().unwrap_or_default();
        let class = p("media.class");
        let name = p("node.name");
        if class == "Audio/Sink" {
            let label = format!("{} {} {}", name, p("node.description"), p("api.alsa.path")).to_lowercase();
            snap.sinks.push(Sink {
                id: *id,
                serial: p("object.serial").parse().unwrap_or(*id as u64),
                desc: n.props.get("node.description").cloned().unwrap_or_else(|| name.clone()),
                address: addr_key(&p("api.bluez5.address")),
                codec: p("api.bluez5.codec"),
                state: n.state.clone(),
                monitor: label.contains("hdmi") || label.contains("displayport"),
                name,
            });
        } else if !p("api.bluez5.address").is_empty() && (class == "Stream/Output/Audio" || class == "Audio/Source") {
            snap.streams.push(Stream {
                id: *id,
                address: addr_key(&p("api.bluez5.address")),
                desc: p("node.description"),
                codec: p("api.bluez5.codec"),
                running: n.state == "running",
                volume: n.volume,
                linked: linked(*id),
                node: name,
            });
        } else if class == "Stream/Output/Audio"
            && (name.starts_with(&format!("output.{OWN_PREFIX}")) || name.starts_with(OWN_PREFIX))
        {
            snap.own_streams.push(OwnStream { id: *id, linked: linked(*id), node: name });
        }
    }
    snap
}
