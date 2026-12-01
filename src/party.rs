//! Party mode: one phone → several outputs.
//!
//! A small PipeWire client process (`pipewire -c <conf>`) creates a combine
//! sink with one branch per output, latency compensation between branches,
//! and an optional extra delay per branch (a loopback with target.delay.sec).

use crate::config::Route;
use crate::pw::Sink;
use crate::util::{addr_key, runtime_dir, OWN_PREFIX};
use std::process::{Child, Command, Stdio};

pub fn party_node(address: &str) -> String {
    format!("{OWN_PREFIX}party_{}", address.replace(':', "_"))
}

/// node.name a route entry points to, if that sink exists right now.
pub fn resolve_sink(name: &str, sinks: &[Sink]) -> Option<String> {
    if let Some(addr) = name.strip_prefix("bt:") {
        let a = addr_key(addr);
        sinks.iter().find(|s| s.address == a).map(|s| s.name.clone())
    } else {
        sinks.iter().any(|s| s.name == name).then(|| name.to_string())
    }
}

fn q(s: &str) -> String {
    serde_json::to_string(s).unwrap() // SPA-JSON accepts JSON strings
}

pub struct Party {
    address: String,
    child: Option<Child>,
    conf: String,
}

impl Party {
    pub fn new(address: &str) -> Party {
        Party { address: address.into(), child: None, conf: String::new() }
    }

    fn config(&self, route: &Route, sinks: &[Sink]) -> String {
        let node = party_node(&self.address);
        let tag = &node[OWN_PREFIX.len()..];
        let (mut loopbacks, mut rules) = (String::new(), vec![]);
        for (i, name) in route.sinks.iter().enumerate() {
            let delay = route.delays.get(name).copied().unwrap_or(0);
            let real = resolve_sink(name, sinks);
            let mut matcher = match name.strip_prefix("bt:") {
                Some(a) => format!("api.bluez5.address = {} media.class = \"Audio/Sink\"", q(&addr_key(a))),
                None => format!("node.name = {}", q(name)),
            };
            if let (true, Some(real)) = (delay > 0, real) {
                let lb = format!("{OWN_PREFIX}delay_{tag}_{i}");
                loopbacks.push_str(&format!(
                    r#"
    {{ name = libpipewire-module-loopback
      args = {{
        node.description = {desc}
        target.delay.sec = {sec:.3}
        capture.props = {{ node.name = {lb} media.class = "Audio/Sink" node.passive = true audio.position = [ FL FR ] }}
        playback.props = {{ node.name = {lbo} target.object = {real} node.dont-reconnect = true stream.dont-remix = true node.passive = true }}
      }}
    }}"#,
                    desc = q(&format!("bluepatch delay {delay} ms")),
                    sec = delay as f64 / 1000.0,
                    lb = q(&lb),
                    lbo = q(&format!("{lb}.out")),
                    real = q(&real),
                ));
                matcher = format!("node.name = {}", q(&lb));
            }
            rules.push(format!("          {{ matches = [ {{ {matcher} }} ] actions = {{ create-stream = {{ }} }} }}"));
        }
        format!(
            r#"context.properties = {{ log.level = 0 }}
context.spa-libs = {{
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}}
context.modules = [
    {{ name = libpipewire-module-rt args = {{ }} flags = [ ifexists nofail ] }}
    {{ name = libpipewire-module-protocol-native }}
    {{ name = libpipewire-module-client-node }}
    {{ name = libpipewire-module-adapter }}{loopbacks}
    {{ name = libpipewire-module-combine-stream
      args = {{
        combine.mode = sink
        node.name = {node}
        node.description = {desc}
        combine.latency-compensate = true
        combine.props = {{ audio.position = [ FL FR ] }}
        stream.props = {{ stream.dont-remix = true }}
        stream.rules = [
{rules}
        ]
      }}
    }}
]
"#,
            node = q(&node),
            desc = q(&format!("Party: {}", route.sinks.join(" + "))),
            rules = rules.join("\n"),
        )
    }

    /// Make sure the helper runs with the current outputs.
    pub fn ensure(&mut self, route: &Route, sinks: &[Sink]) {
        let conf = self.config(route, sinks);
        let alive = self.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
        if alive && conf == self.conf {
            return;
        }
        self.stop();
        let dir = runtime_dir().join("bluepatch");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("party-{}.conf", self.address.replace(':', "_")));
        if std::fs::write(&path, &conf).is_err() {
            return;
        }
        self.child = Command::new("pipewire")
            .arg("-c")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
        self.conf = conf;
    }

    pub fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            unsafe {
                libc::kill(c.id() as i32, libc::SIGTERM);
            }
            for _ in 0..30 {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        self.conf.clear();
    }
}

impl Drop for Party {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delay_branch_uses_loopback() {
        let sinks = vec![
            Sink { name: "a".into(), ..Default::default() },
            Sink { name: "b".into(), ..Default::default() },
        ];
        let mut r = Route { sinks: vec!["a".into(), "b".into()], ..Default::default() };
        r.delays.insert("b".into(), 120);
        let conf = Party::new("AA:BB").config(&r, &sinks);
        assert!(conf.contains("target.delay.sec = 0.120"), "{conf}");
        assert!(conf.contains("node.name = \"bluepatch_delay_party_AA_BB_1\""), "{conf}");
        assert!(conf.contains("node.name = \"a\""), "{conf}");
    }
}
