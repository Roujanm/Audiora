//! Control API: one JSON object per line in, one JSON object per line out.
//!
//!   {"id":1,"cmd":"ping"}
//!   {"cmd":"devices"}
//!   {"cmd":"info"}
//!   {"cmd":"state"}
//!   {"cmd":"get","path":"strip/0/gain_db"}
//!   {"cmd":"set","path":"strip/0/eq/1/gain_db","value":3.5}
//!   {"cmd":"meters"}
//!   {"cmd":"analysis"} / {"cmd":"analysis_source","source":"strip/0"|null} / {"cmd":"loudness_reset"}
//!   {"cmd":"preset_list"} / preset_save / preset_load / preset_delete  ("name")
//!   {"cmd":"rec_start","sources":["mix"]} / rec_stop / rec_status / rec_list
//!   {"cmd":"apps"} / {"cmd":"app_set","device":"…","instance_id":"…","volume":0.5,"mute":false}
//!
//! Replies carry `"ok":true` or `"ok":false,"error":"..."`; `id` is echoed.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};

use audiora_core::MixerParams;
use audiora_device::{ControlKind, HardwareInterface};
use serde_json::{json, Map, Value};

use crate::analysis::{Analysis, SPECTRUM_OFF};
use crate::engine::{Glitch, MicTest, Stats, SRC_OUTPUT, SRC_TAP};
use crate::studio::Studio;
use crate::channels::{channel_index, Channels};
use crate::presets::{PresetStore, LAST, LAST_CHANNELS};
use crate::rec::{self, RecController};

pub const API_VERSION: u32 = 1;

pub struct Api {
    pub params: Arc<MixerParams>,
    pub stats: Arc<Stats>,
    pub rec: Arc<RecController>,
    pub analysis: Arc<Analysis>,
    pub presets: Arc<PresetStore>,
    /// Attached interface hardware (or the labelled simulator), if any.
    pub hw: Option<Mutex<Box<dyn HardwareInterface>>>,
    /// Set by the `shutdown` command so the app can stop an engine it started.
    pub stop: Arc<std::sync::atomic::AtomicBool>,
    /// Where `license.json` lives (the data directory).
    pub data_dir: std::path::PathBuf,
    /// Static engine description returned by `info`.
    pub info: Value,
    /// Channel model (Game/Chat/Media/Aux/Mic); `None` in the flat device-per-strip layout.
    pub channels: Option<Arc<Channels>>,
    /// Record-and-listen-back check of the processed microphone.
    pub mic_test: Option<Arc<MicTest>>,
    /// Multitrack projects.
    pub studio: Option<Arc<Studio>>,
}

impl Api {
    pub fn handle(&self, line: &str) -> String {
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return err_reply(&Value::Null, &format!("invalid JSON: {e}")),
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let Some(cmd) = req.get("cmd").and_then(Value::as_str) else {
            return err_reply(&id, "missing \"cmd\"");
        };
        let path = req.get("path").and_then(Value::as_str);

        let body = match cmd {
            "ping" => Ok(json!({ "api": API_VERSION })),
            "info" => Ok(self.info.clone()),
            "devices" => self.devices(),
            "state" => Ok(self.state()),
            "meters" => Ok(self.meters_json()),
            "shutdown" => {
                self.stop.store(true, Relaxed);
                Ok(json!({ "stopping": true }))
            }
            "apps" => self.apps(),
            "channels" => self.channels_cmd(),
            "mic_test" => self.mic_test_cmd(&req),
            "mic_input" => self.mic_input_cmd(&req),
            "studio_list" => self.st().map(|s| s.list()),
            "studio_load" => self.st().and_then(|s| s.load(str_arg(&req, "name")?)),
            "studio_save" => self.st().and_then(|s| s.save(str_arg(&req, "name")?, &req["project"])),
            "studio_play" => self.st().and_then(|s| s.play(str_arg(&req, "name")?, req["start"].as_u64().unwrap_or(0), &[])),
            "studio_record" => self.st().and_then(|s| {
                let tracks: Vec<(String, String)> = req["tracks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|t| Some((t["id"].as_str()?.to_owned(), t["source"].as_str()?.to_owned())))
                    .collect();
                s.record(str_arg(&req, "name")?, &tracks, req["start"].as_u64().unwrap_or(0))
            }),
            "studio_stop" => self.st().and_then(|s| s.stop()),
            "studio_status" => self.st().map(|s| s.status()),
            "studio_peaks" => self.st().and_then(|s| s.peaks(str_arg(&req, "name")?, str_arg(&req, "take")?)),
            "studio_export" => self.st().and_then(|s| s.export(str_arg(&req, "name")?)),
            "mic_test_status" => self.mic_test.as_ref().map(|m| Self::mic_test_json(m)).ok_or_else(|| "no microphone check in this layout".to_string()),
            "config_set" => self.ch().and_then(|c| c.config_set(&req)),
            "routes" => self.ch().map(|c| c.routes_json()),
            "app_route" => self.app_route(&req),
            "mic_apps" => self.ch().map(|c| c.mic_apps_json()),
            "mic_route" => self.mic_route(&req),
            "app_profiles" => self.ch().map(|c| c.profiles_json()),
            "app_profile_set" => self.app_profile_set(&req),
            "cpreset_list" => self.cpreset(&req, |c, ch, _, _| c.presets.list(ch)),
            "cpreset_save" => self.cpreset_named(&req, |c, ch, name, strip| c.presets.save(ch, name, strip, &self.params)),
            "cpreset_load" => self.cpreset_named(&req, |c, ch, name, strip| c.presets.load(ch, name, strip, &self.params)),
            "cpreset_delete" => self.cpreset_named(&req, |c, ch, name, _| c.presets.delete(ch, name)),
            "cpreset_favorite" => {
                let on = req.get("on").and_then(Value::as_bool).unwrap_or(true);
                self.cpreset_named(&req, |c, ch, name, _| c.presets.favorite(ch, name, on))
            }
            "app_set" => {
                let dev = req.get("device").and_then(Value::as_str);
                let inst = req.get("instance_id").and_then(Value::as_str);
                let volume = req.get("volume").and_then(Value::as_f64).map(|v| v as f32);
                let mute = req.get("mute").and_then(Value::as_bool);
                match (dev, inst) {
                    (Some(d), Some(i)) if volume.is_some() || mute.is_some() => {
                        audiora_hal::set_session(d, i, volume, mute)
                            .map(|_| json!({}))
                            .map_err(|e| e.to_string())
                    }
                    _ => Err("\"app_set\" needs \"device\", \"instance_id\" and \"volume\" and/or \"mute\"".into()),
                }
            }
            "analysis" => Ok(self.analysis_event()),
            "analysis_source" => {
                use std::sync::atomic::Ordering::Relaxed as R;
                match req.get("source") {
                    None | Some(Value::Null) => {
                        self.analysis.source.store(SPECTRUM_OFF, R);
                        Ok(json!({ "source": Value::Null }))
                    }
                    Some(Value::String(name)) => match self.rec.layout().resolve(name) {
                        Some(i) => {
                            self.analysis.source.store(i, R);
                            Ok(json!({ "source": name }))
                        }
                        None => Err(format!("unknown source \"{name}\"")),
                    },
                    Some(_) => Err("\"source\" must be a name or null".into()),
                }
            }
            "loudness_reset" => {
                self.analysis.reset.store(true, Relaxed);
                Ok(json!({}))
            }
            "license_status" => Ok(self.license_status()),
            "hw_info" => self.hw_info(),
            "hw_controls" => self.hw_controls(),
            "hw_meters" => self.hw_with(|hw| {
                let m: Map<String, Value> = hw.meters().into_iter().map(|(k, v)| (k, json!(v))).collect();
                Ok(json!({ "meters": m }))
            }),
            "hw_get" => match path {
                Some(p) => self.hw_with(|hw| {
                    hw.get(p).map(|v| json!({ "path": p, "value": v })).map_err(|e| e.to_string())
                }),
                None => Err("missing \"path\"".into()),
            },
            "hw_set" => match (path, req.get("value").and_then(as_number)) {
                (Some(p), Some(v)) => self.hw_with(|hw| {
                    hw.set(p, v).and_then(|_| hw.get(p)).map(|v| json!({ "path": p, "value": v })).map_err(|e| e.to_string())
                }),
                _ => Err("\"hw_set\" needs \"path\" and a numeric/boolean \"value\"".into()),
            },
            "preset_list" => Ok(json!({ "presets": self.presets.list() })),
            "preset_save" => self.with_name(&req, |n| {
                self.presets.save(n, &self.params).map(|c| json!({ "name": n, "saved": c }))
            }),
            "preset_load" => self.with_name(&req, |n| {
                self.presets
                    .load(n, &self.params)
                    .map(|(a, s)| json!({ "name": n, "applied": a, "skipped": s }))
            }),
            "preset_delete" => self.with_name(&req, |n| {
                self.presets.delete(n).map(|_| json!({ "name": n }))
            }),
            "rec_start" => {
                let sources: Vec<String> = req
                    .get("sources")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                    .unwrap_or_default();
                self.rec.start(&sources)
            }
            "rec_stop" => self.rec.stop().map(|s| rec::summary_json(&s)),
            "rec_status" => Ok(self.rec.status()),
            "rec_list" => Ok(json!({ "takes": self.rec.list_takes(40) })),
            "get" => match path {
                Some(p) => self
                    .params
                    .get(p)
                    .map(|v| json!({ "path": p, "value": v }))
                    .map_err(|e| e.to_string()),
                None => Err("missing \"path\"".into()),
            },
            "set" => match (path, req.get("value").and_then(as_number)) {
                (Some(p), Some(v)) => self
                    .params
                    .set(p, v)
                    .and_then(|_| self.params.get(p))
                    .map(|v| json!({ "path": p, "value": v }))
                    .map_err(|e| e.to_string()),
                _ => Err("\"set\" needs \"path\" and a numeric/boolean \"value\"".into()),
            },
            other => Err(format!("unknown command \"{other}\"")),
        };

        match body {
            Ok(mut v) => {
                if let Some(o) = v.as_object_mut() {
                    o.insert("ok".into(), json!(true));
                    o.insert("id".into(), id);
                }
                v.to_string()
            }
            Err(e) => err_reply(&id, &e),
        }
    }

    /// Verifies `license.json` in the data directory against the vendor key
    /// baked into the build. Development builds have no key and say so.
    pub fn license_status(&self) -> Value {
        let path = self.data_dir.join("license.json");
        let Some(public) = audiora_license::embedded_public_key() else {
            return json!({ "state": "dev-build", "detail": "no vendor key embedded; license checks are off" });
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            return json!({ "state": "none", "edition": "play", "path": path.display().to_string() });
        };
        let serials: Vec<String> = self
            .hw
            .as_ref()
            .and_then(|h| h.lock().ok().map(|h| h.info().serial))
            .into_iter()
            .collect();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        match audiora_license::verify(&text, &public, now, &serials) {
            Ok(c) => json!({
                "state": "valid", "edition": c.edition, "issued_to": c.issued_to,
                "expires_at": c.expires_at, "device_serial": c.device_serial, "features": c.features,
            }),
            Err(e) => json!({ "state": "invalid", "edition": "play", "error": e.to_string() }),
        }
    }

    fn mic_test_json(m: &MicTest) -> Value {
        let rate = m.rate.load(Relaxed).max(1) as f64;
        let state = match m.state.load(Relaxed) {
            1 => "recording",
            2 => "playing",
            _ => "idle",
        };
        json!({
            "state": state,
            "seconds": m.pos.load(Relaxed) as f64 / rate,
            "length": m.len.load(Relaxed) as f64 / rate,
        })
    }

    fn mic_test_cmd(&self, req: &Value) -> Result<Value, String> {
        let m = self.mic_test.as_ref().ok_or("no microphone check in this layout")?;
        match req.get("action").and_then(Value::as_str) {
            Some("record") => m.record(req.get("seconds").and_then(Value::as_f64).unwrap_or(5.0)),
            Some("play") => m.play(),
            Some("stop") => m.stop(),
            _ => return Err("\"action\" must be record, play or stop".into()),
        }
        Ok(Self::mic_test_json(m))
    }

    fn st(&self) -> Result<&Arc<Studio>, String> {
        self.studio.as_ref().ok_or_else(|| "the studio is not available".to_string())
    }

    fn ch(&self) -> Result<&Arc<Channels>, String> {
        self.channels.as_ref().ok_or_else(|| "this engine runs in the flat layout (no channels)".to_string())
    }

    /// The microphone's Windows input level (its analogue gain, before Audiora) and mute.
    /// `{"cmd":"mic_input"}` reads it, `{"cmd":"mic_input","level":0.8}` sets the level.
    fn mic_input_cmd(&self, req: &Value) -> Result<Value, String> {
        let id = self
            .channels
            .as_ref()
            .and_then(|c| c.resolved.mic_in.clone())
            .ok_or("no microphone in use")?;
        if let Some(level) = req.get("level").and_then(Value::as_f64) {
            audiora_hal::set_endpoint_level(&id, level as f32).map_err(|e| e.to_string())?;
        }
        let level = audiora_hal::endpoint_level(&id).map_err(|e| e.to_string())?;
        let muted = audiora_hal::endpoint_mute(&id).map_err(|e| e.to_string())?;
        Ok(json!({ "level": level, "muted": muted }))
    }

    fn channels_cmd(&self) -> Result<Value, String> {
        let devs = audiora_hal::list_devices().map_err(|e| e.to_string())?;
        Ok(self.ch()?.channels_json(&devs))
    }

    fn app_route(&self, req: &Value) -> Result<Value, String> {
        let app = req.get("app").and_then(Value::as_str).ok_or("missing \"app\"")?;
        let channel = match req.get("channel") {
            None | Some(Value::Null) => None,
            Some(Value::String(c)) => Some(c.as_str()),
            Some(_) => return Err("\"channel\" must be a channel key or null".into()),
        };
        self.ch()?.route_app(app, channel)
    }

    fn mic_route(&self, req: &Value) -> Result<Value, String> {
        let app = req.get("app").and_then(Value::as_str).ok_or("missing \"app\"")?;
        let on = req.get("on").and_then(Value::as_bool).ok_or("\"on\" must be true or false")?;
        self.ch()?.mic_route(app, on)
    }

    fn app_profile_set(&self, req: &Value) -> Result<Value, String> {
        let app = req.get("app").and_then(Value::as_str).ok_or("missing \"app\"")?;
        let channel = req.get("channel").and_then(Value::as_str).ok_or("missing \"channel\"")?;
        let preset = req.get("preset").and_then(Value::as_str);
        self.ch()?.profile_set(app, channel, preset)
    }

    fn cpreset(&self, req: &Value, f: impl FnOnce(&Channels, &str, &str, usize) -> Result<Value, String>) -> Result<Value, String> {
        let ch = req.get("channel").and_then(Value::as_str).ok_or("missing \"channel\"")?;
        let strip = channel_index(ch).ok_or_else(|| format!("unknown channel \"{ch}\""))?;
        f(self.ch()?, ch, "", strip)
    }

    fn cpreset_named(&self, req: &Value, f: impl FnOnce(&Channels, &str, &str, usize) -> Result<Value, String>) -> Result<Value, String> {
        let name = req.get("name").and_then(Value::as_str).ok_or("missing \"name\"")?;
        let ch = req.get("channel").and_then(Value::as_str).ok_or("missing \"channel\"")?;
        let strip = channel_index(ch).ok_or_else(|| format!("unknown channel \"{ch}\""))?;
        f(self.ch()?, ch, name, strip)
    }

    fn apps(&self) -> Result<Value, String> {
        let list = audiora_hal::list_sessions().map_err(|e| e.to_string())?;
        let apps: Vec<Value> = list
            .into_iter()
            .map(|a| {
                let route = self.channels.as_ref().and_then(|c| c.route_of(&a.name));
                let playing_in = self.channels.as_ref().and_then(|c| c.channel_now(&a.name, &a.device_id));
                // A routed program still sounding on a device of its own: it picked that output in
                // its own settings, so Windows cannot move it and the channel fader cannot reach it.
                let bypass = route.is_some() && playing_in.is_none() && a.active && a.peak > 0.001;
                json!({
                    "bypass": bypass,
                    "instance_id": a.instance_id, "device_id": a.device_id, "device_name": a.device_name,
                    "pid": a.pid, "name": a.name, "volume": a.volume, "muted": a.muted,
                    "peak": a.peak, "active": a.active, "system_sounds": a.system_sounds,
                    "route": route, "playing_in": playing_in,
                })
            })
            .collect();
        Ok(json!({ "apps": apps }))
    }

    fn hw_with(&self, f: impl FnOnce(&mut dyn HardwareInterface) -> Result<Value, String>) -> Result<Value, String> {
        let hw = self.hw.as_ref().ok_or("no interface hardware connected")?;
        let mut guard = hw.lock().map_err(|_| "hardware lock poisoned".to_string())?;
        f(guard.as_mut())
    }

    pub fn hw_info(&self) -> Result<Value, String> {
        self.hw_with(|hw| {
            let i = hw.info();
            Ok(json!({
                "model": i.model, "serial": i.serial, "firmware": i.firmware,
                "simulated": i.simulated, "inputs": i.inputs, "outputs": i.outputs,
            }))
        })
    }

    fn hw_controls(&self) -> Result<Value, String> {
        self.hw_with(|hw| {
            let controls: Vec<Value> = hw
                .controls()
                .into_iter()
                .map(|c| {
                    let kind = match c.kind {
                        ControlKind::Range { min, max, step, unit } => {
                            json!({ "type": "range", "min": min, "max": max, "step": step, "unit": unit })
                        }
                        ControlKind::Toggle => json!({ "type": "toggle" }),
                        ControlKind::Choice { options } => json!({ "type": "choice", "options": options }),
                    };
                    let value = hw.get(&c.path).ok();
                    json!({ "path": c.path, "label": c.label, "group": c.group, "kind": kind, "value": value })
                })
                .collect();
            Ok(json!({ "controls": controls }))
        })
    }

    /// Loudness values plus, while the analyser is on, the current spectrum.
    pub fn analysis_event(&self) -> Value {
        json!({
            "event": "analysis",
            "m": self.analysis.momentary.get(),
            "s": self.analysis.short_term.get(),
            "i": self.analysis.integrated.get(),
            "spectrum": self.analysis.spectrum().map(|s| s.iter().map(|v| (v * 10.0).round() / 10.0).collect::<Vec<f32>>()),
        })
    }

    fn with_name(
        &self,
        req: &Value,
        f: impl FnOnce(&str) -> Result<Value, String>,
    ) -> Result<Value, String> {
        match req.get("name").and_then(Value::as_str) {
            Some(n) if n != LAST && n != LAST_CHANNELS => f(n),
            Some(_) => Err("that name is reserved".into()),
            None => Err("missing \"name\"".into()),
        }
    }

    /// Paths of every meter, in the order `meter_values` reports them.
    pub fn meter_paths(&self) -> Vec<String> {
        self.params.paths().into_iter().filter(|p| self.params.is_meter(p)).collect()
    }

    pub fn meter_values(&self, paths: &[String]) -> Vec<f64> {
        paths.iter().map(|p| self.params.get(p).unwrap_or(0.0)).collect()
    }

    fn meters_json(&self) -> Value {
        let paths = self.meter_paths();
        let values = self.meter_values(&paths);
        json!({ "paths": paths, "values": values })
    }

    /// The recent glitches, newest first, with a readable place: "Mic", "Chrome on Media" style
    /// application captures ("apps on Media"), or an output ("output Headphones").
    fn glitches_json(&self) -> Value {
        let name = |kind: &str, i: u32| self.info[kind][i as usize]["name"].as_str().unwrap_or("?").to_owned();
        let list: Vec<Value> = self
            .stats
            .glitches
            .recent()
            .into_iter()
            .map(|(t, kind, src)| {
                let place = if src >= SRC_OUTPUT {
                    format!("output {}", name("buses", src - SRC_OUTPUT))
                } else if src >= SRC_TAP {
                    format!("apps on {}", name("strips", src - SRC_TAP))
                } else {
                    name("strips", src)
                };
                let kind = match kind {
                    Glitch::Underrun => "underrun",
                    Glitch::Drop => "drop",
                    Glitch::CaptureFull => "overflow",
                    Glitch::DeviceLost => "device lost",
                };
                json!({ "t": t, "kind": kind, "place": place })
            })
            .collect();
        Value::Array(list)
    }

    fn state(&self) -> Value {
        let params: Map<String, Value> =
            self.params.snapshot().into_iter().map(|(k, v)| (k, json!(v))).collect();
        json!({
            "params": params,
            "stats": {
                "callbacks": self.stats.callbacks.load(Relaxed),
                "underruns": self.stats.underruns.load(Relaxed),
                "drift_drops": self.stats.drift_drops.load(Relaxed),
                "capture_drops": self.stats.capture_drops.load(Relaxed),
                "device_errors": self.stats.device_errors.load(Relaxed),
            },
            "glitches": self.glitches_json(),
        })
    }

    fn devices(&self) -> Result<Value, String> {
        let list = audiora_hal::list_devices().map_err(|e| e.to_string())?;
        let devices: Vec<Value> = list
            .into_iter()
            .map(|d| {
                json!({
                    "id": d.id,
                    "name": d.name,
                    "flow": if d.flow == audiora_hal::Flow::Render { "render" } else { "capture" },
                    "default": d.is_default,
                    "sample_rate": d.sample_rate,
                    "channels": d.channels,
                })
            })
            .collect();
        Ok(json!({ "devices": devices }))
    }
}

fn str_arg<'a>(req: &'a Value, name: &str) -> Result<&'a str, String> {
    req.get(name).and_then(Value::as_str).ok_or_else(|| format!("missing \"{name}\""))
}

fn as_number(v: &Value) -> Option<f64> {
    match v {
        Value::Bool(b) => Some(*b as u8 as f64),
        other => other.as_f64(),
    }
}

fn err_reply(id: &Value, msg: &str) -> String {
    json!({ "ok": false, "id": id, "error": msg }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use audiora_core::Mixer;

    fn api() -> Api {
        let (_m, params) = Mixer::new(48_000.0, 2, 1);
        let dir = std::env::temp_dir().join(format!("audiora-api-test-{}", std::process::id()));
        let rec = Arc::new(RecController::new(Default::default(), 48_000, dir, crate::rec::Layout::new(2, 1, 1)));
        let analysis = Arc::new(Analysis::default());
        let presets = Arc::new(PresetStore::new(&std::env::temp_dir().join(format!("audiora-api-presets-{}", std::process::id()))));
        let hw: Option<Mutex<Box<dyn HardwareInterface>>> = Some(Mutex::new(Box::new(audiora_device::SimulatedR::new())));
        Api { params, stats: Arc::new(Stats::default()), rec, analysis, presets, hw, stop: Default::default(), data_dir: std::env::temp_dir(), info: json!({}), channels: None, mic_test: None, studio: None }
    }

    fn call(a: &Api, line: &str) -> Value {
        serde_json::from_str(&a.handle(line)).unwrap()
    }

    #[test]
    fn set_then_get_roundtrip_with_id_echo() {
        let a = api();
        let r = call(&a, r#"{"id":7,"cmd":"set","path":"strip/0/gain_db","value":-9.5}"#);
        assert_eq!(r["ok"], true);
        assert_eq!(r["id"], 7);
        let r = call(&a, r#"{"cmd":"get","path":"strip/0/gain_db"}"#);
        assert!((r["value"].as_f64().unwrap() + 9.5).abs() < 1e-6);
    }

    #[test]
    fn booleans_and_clamping() {
        let a = api();
        assert_eq!(call(&a, r#"{"cmd":"set","path":"strip/1/mute","value":true}"#)["value"], 1.0);
        assert_eq!(call(&a, r#"{"cmd":"set","path":"bus/0/gain_db","value":500}"#)["value"], 24.0);
    }

    #[test]
    fn errors_are_reported_not_panicked() {
        let a = api();
        assert_eq!(call(&a, "not json")["ok"], false);
        assert_eq!(call(&a, r#"{"cmd":"nope"}"#)["ok"], false);
        assert_eq!(call(&a, r#"{"cmd":"set","path":"strip/9/gain_db","value":1}"#)["ok"], false);
        assert_eq!(call(&a, r#"{"cmd":"set","path":"strip/0/peak_l","value":1}"#)["ok"], false);
        assert_eq!(call(&a, r#"{"cmd":"set","path":"strip/0/gain_db"}"#)["ok"], false);
    }

    #[test]
    fn recording_commands_validate_state() {
        let a = api();
        assert_eq!(call(&a, r#"{"cmd":"rec_status"}"#)["recording"], false);
        assert_eq!(call(&a, r#"{"cmd":"rec_stop"}"#)["ok"], false);
        let r = call(&a, r#"{"cmd":"rec_start","sources":["nope"]}"#);
        assert_eq!(r["ok"], false);
        assert!(r["error"].as_str().unwrap().contains("unknown source"));
    }

    #[test]
    fn presets_via_api() {
        let a = api();
        call(&a, r#"{"cmd":"set","path":"strip/0/gain_db","value":-12}"#);
        assert_eq!(call(&a, r#"{"cmd":"preset_save","name":"api test"}"#)["ok"], true);
        call(&a, r#"{"cmd":"set","path":"strip/0/gain_db","value":0}"#);
        let r = call(&a, r#"{"cmd":"preset_load","name":"api test"}"#);
        assert_eq!(r["skipped"], 0);
        assert_eq!(call(&a, r#"{"cmd":"get","path":"strip/0/gain_db"}"#)["value"], -12.0);
        assert!(call(&a, r#"{"cmd":"preset_list"}"#)["presets"].as_array().unwrap().iter().any(|p| p == "api test"));
        assert_eq!(call(&a, r#"{"cmd":"preset_delete","name":"api test"}"#)["ok"], true);
        assert_eq!(call(&a, r#"{"cmd":"preset_save","name":"_last"}"#)["ok"], false);
        assert_eq!(call(&a, r#"{"cmd":"preset_save","name":"../x"}"#)["ok"], false);
    }

    #[test]
    fn hardware_commands_roundtrip_and_validate() {
        let a = api();
        assert_eq!(call(&a, r#"{"cmd":"hw_info"}"#)["simulated"], true);
        let controls = call(&a, r#"{"cmd":"hw_controls"}"#);
        assert!(controls["controls"].as_array().unwrap().iter().any(|c| c["path"] == "input/0/phantom" && c["kind"]["type"] == "toggle"));
        assert_eq!(call(&a, r#"{"cmd":"hw_set","path":"input/0/gain_db","value":33}"#)["value"], 33.0);
        assert_eq!(call(&a, r#"{"cmd":"hw_set","path":"input/0/gain_db","value":900}"#)["ok"], false);
        assert_eq!(call(&a, r#"{"cmd":"hw_get","path":"bogus"}"#)["ok"], false);
        assert!(call(&a, r#"{"cmd":"hw_meters"}"#)["meters"]["input/0/peak"].is_number());
    }

    #[test]
    fn analysis_commands_select_sources_and_report() {
        let a = api();
        let r = call(&a, r#"{"cmd":"analysis"}"#);
        assert_eq!(r["event"], "analysis");
        assert_eq!(r["i"], -120.0);
        assert!(r["spectrum"].is_null(), "analyser starts off");
        assert_eq!(call(&a, r#"{"cmd":"analysis_source","source":"strip/1"}"#)["source"], "strip/1");
        assert!(call(&a, r#"{"cmd":"analysis"}"#)["spectrum"].is_array());
        assert_eq!(call(&a, r#"{"cmd":"analysis_source","source":"nope"}"#)["ok"], false);
        assert_eq!(call(&a, r#"{"cmd":"analysis_source","source":null}"#)["ok"], true);
        assert!(call(&a, r#"{"cmd":"analysis"}"#)["spectrum"].is_null());
        assert_eq!(call(&a, r#"{"cmd":"loudness_reset"}"#)["ok"], true);
    }

    #[test]
    fn app_commands_validate_arguments() {
        let a = api();
        assert_eq!(call(&a, r#"{"cmd":"app_set"}"#)["ok"], false);
        assert_eq!(call(&a, r#"{"cmd":"app_set","device":"d","instance_id":"i"}"#)["ok"], false, "needs volume or mute");
        let r = call(&a, r#"{"cmd":"app_set","device":"no-such-device","instance_id":"x","volume":0.5}"#);
        assert_eq!(r["ok"], false);
    }

    #[test]
    fn shutdown_sets_the_stop_flag() {
        let a = api();
        assert!(!a.stop.load(Relaxed));
        assert_eq!(call(&a, r#"{"cmd":"shutdown"}"#)["ok"], true);
        assert!(a.stop.load(Relaxed));
    }

    #[test]
    fn license_status_reports_dev_build_without_vendor_key() {
        let a = api();
        let r = call(&a, r#"{"cmd":"license_status"}"#);
        assert_eq!(r["ok"], true);
        if audiora_license::embedded_public_key().is_none() {
            assert_eq!(r["state"], "dev-build");
        }
    }

    #[test]
    fn hardware_commands_fail_cleanly_without_hardware() {
        let mut a = api();
        a.hw = None;
        let r = call(&a, r#"{"cmd":"hw_info"}"#);
        assert_eq!(r["ok"], false);
        assert!(r["error"].as_str().unwrap().contains("no interface hardware"));
    }

    #[test]
    fn meters_report_paths_and_values_in_step() {
        let a = api();
        let m = call(&a, r#"{"cmd":"meters"}"#);
        assert_eq!(m["paths"].as_array().unwrap().len(), m["values"].as_array().unwrap().len());
        assert!(m["paths"].as_array().unwrap().iter().any(|p| p == "bus/0/limiter/gr_db"));
        assert!(!m["paths"].as_array().unwrap().iter().any(|p| p == "strip/0/gain_db"));
    }

    #[test]
    fn state_contains_params_and_stats() {
        let a = api();
        let r = call(&a, r#"{"cmd":"state"}"#);
        assert!(r["params"]["strip/1/eq/5/q"].is_number());
        assert_eq!(r["stats"]["underruns"], 0);
    }
}
