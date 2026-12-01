//! routes.json: per-device settings.
//!
//! { "AA:BB:..": { "sinks": [...], "delays": {sink: ms}, "volume": 0.8, "ee_exclude": true } }
//! A sink is a PipeWire node.name, or "bt:<ADDRESS>" for a Bluetooth speaker
//! (its node name changes between connections). No sinks = default output.
//! Same format as the Python version (which also accepted {"sink": ...} and plain strings).

use crate::util::{addr_key, config_dir, routes_file};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Route {
    pub sinks: Vec<String>,
    pub delays: BTreeMap<String, u32>,
    pub volume: Option<f64>,
    pub ee_exclude: bool,
}

impl Route {
    pub fn is_empty(&self) -> bool {
        self.sinks.is_empty() && self.volume.is_none() && !self.ee_exclude
    }

    /// Drop delays for outputs that are no longer in the route.
    pub fn normalize(mut self) -> Self {
        let sinks = self.sinks.clone();
        self.delays.retain(|k, ms| sinks.contains(k) && *ms > 0);
        self
    }

    fn from_json(v: &Value) -> Option<Route> {
        let r = match v {
            Value::String(s) => Route { sinks: vec![s.clone()], ..Default::default() },
            Value::Object(o) => {
                let mut sinks: Vec<String> = o
                    .get("sinks")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                if sinks.is_empty() {
                    if let Some(s) = o.get("sink").and_then(Value::as_str) {
                        sinks.push(s.to_string());
                    }
                }
                let delays = o
                    .get("delays")
                    .and_then(Value::as_object)
                    .map(|d| d.iter().filter_map(|(k, v)| Some((k.clone(), v.as_u64()? as u32))).collect())
                    .unwrap_or_default();
                Route {
                    sinks,
                    delays,
                    volume: o.get("volume").and_then(Value::as_f64),
                    ee_exclude: o.get("ee_exclude").and_then(Value::as_bool).unwrap_or(false),
                }
            }
            _ => return None,
        }
        .normalize();
        (!r.is_empty()).then_some(r)
    }

    fn to_json(&self) -> Value {
        let mut o = Map::new();
        if !self.sinks.is_empty() {
            o.insert("sinks".into(), json!(self.sinks));
        }
        if !self.delays.is_empty() {
            o.insert("delays".into(), json!(self.delays));
        }
        if let Some(v) = self.volume {
            o.insert("volume".into(), json!(v));
        }
        if self.ee_exclude {
            o.insert("ee_exclude".into(), json!(true));
        }
        Value::Object(o)
    }
}

pub type Routes = BTreeMap<String, Route>;

pub fn load() -> Routes {
    let Ok(text) = std::fs::read_to_string(routes_file()) else { return Routes::new() };
    let Ok(Value::Object(raw)) = serde_json::from_str::<Value>(&text) else { return Routes::new() };
    raw.iter().filter_map(|(k, v)| Some((addr_key(k), Route::from_json(v)?))).collect()
}

pub fn save(routes: &Routes) -> std::io::Result<()> {
    std::fs::create_dir_all(config_dir())?;
    let obj: Map<String, Value> =
        routes.iter().filter(|(_, r)| !r.is_empty()).map(|(k, r)| (k.clone(), r.to_json())).collect();
    let path = routes_file();
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&Value::Object(obj))? + "\n")?;
    std::fs::rename(tmp, path)
}

pub fn mtime() -> Option<std::time::SystemTime> {
    std::fs::metadata(routes_file()).and_then(|m| m.modified()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_all_formats() {
        let r = Route::from_json(&serde_json::json!("x")).unwrap();
        assert_eq!(r.sinks, vec!["x"]);
        let r = Route::from_json(&serde_json::json!({"sink": "y"})).unwrap();
        assert_eq!(r.sinks, vec!["y"]);
        let r = Route::from_json(&serde_json::json!({"sinks": ["a", "b"], "delays": {"b": 120, "zz": 5}, "volume": 0.5})).unwrap();
        assert_eq!(r.delays.get("b"), Some(&120));
        assert!(!r.delays.contains_key("zz"));
        assert_eq!(r.volume, Some(0.5));
        assert!(Route::from_json(&serde_json::json!({})).is_none());
    }
}
