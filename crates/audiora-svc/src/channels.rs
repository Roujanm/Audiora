//! The channel model: Game, Chat, Media and Aux are application mixes, Mic is the
//! microphone. Each application mix is a virtual output device; Windows is told (per
//! application) to play into it and the engine listens to it with a loopback tap, so the mix
//! reaches the mixer without ever touching the real speakers.
//!
//! Everything here is persisted in the data directory: the device assignment (`channels.json`),
//! which application goes to which channel (`routes.json`) and per-game preset profiles
//! (`app-profiles.json`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use audiora_core::MixerParams;
use audiora_hal::{DeviceInfo, Flow};
use serde_json::{json, Map, Value};

use crate::cpresets::CPresets;
use crate::engine::AppTapper;

/// Channel key and display name, in mixer order. The first five are application mixes.
pub const CHANNELS: [(&str, &str); 6] =
    [("game", "Game"), ("chat", "Chat"), ("media", "Media"), ("aux", "Aux"), ("music", "Music"), ("mic", "Mic")];
pub const APP_CHANNELS: usize = 5;
pub const MIC: usize = 5;

pub fn channel_index(key: &str) -> Option<usize> {
    CHANNELS.iter().position(|(k, _)| *k == key)
}

/// User-chosen devices; `None` = automatic.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub master_out: Option<String>,
    pub mic_in: Option<String>,
    /// Optional render device that receives the processed microphone (a virtual cable input),
    /// so other programs can pick the cable's output as their microphone.
    pub mic_out: Option<String>,
    pub devices: [Option<String>; APP_CHANNELS],
    /// An output nobody listens to (an unused S/PDIF or HDMI port). Channels without a virtual
    /// device send their applications there and capture them directly — no driver needed.
    pub parking: Option<String>,
    /// Capture the microphone without Windows/driver effects (default on).
    pub mic_raw: bool,
    /// Run the R Interface simulator (development without the hardware).
    pub sim_r: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self { master_out: None, mic_in: None, mic_out: None, devices: Default::default(), parking: None, mic_raw: true, sim_r: false }
    }
}

fn opt(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

impl Config {
    pub fn load(dir: &Path) -> Self {
        let v: Value = fs::read_to_string(dir.join("channels.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null);
        let mut c = Config {
            master_out: opt(&v["master_out"]),
            mic_in: opt(&v["mic_in"]),
            mic_out: opt(&v["mic_out"]),
            parking: opt(&v["parking"]),
            mic_raw: v["mic_raw"].as_bool().unwrap_or(true),
            sim_r: v["sim_r"].as_bool().unwrap_or(false),
            ..Default::default()
        };
        for (i, (key, _)) in CHANNELS[..APP_CHANNELS].iter().enumerate() {
            c.devices[i] = opt(&v["devices"][*key]);
        }
        c
    }

    pub fn to_json(&self) -> Value {
        let mut devices = Map::new();
        for (i, (key, _)) in CHANNELS[..APP_CHANNELS].iter().enumerate() {
            devices.insert((*key).into(), json!(self.devices[i]));
        }
        json!({
            "master_out": self.master_out, "mic_in": self.mic_in, "mic_out": self.mic_out, "parking": self.parking,
            "mic_raw": self.mic_raw, "sim_r": self.sim_r, "devices": devices,
        })
    }

    pub fn save(&self, dir: &Path) -> Result<(), String> {
        write_json(&dir.join("channels.json"), &self.to_json())
    }
}

fn write_json(path: &Path, v: &Value) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(v).unwrap()).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

const VIRTUAL_HINTS: [&str; 8] = ["sonar", "voicemeeter", "vb-audio", "cable", "virtual", "audiora", "steelseries", "hi-fi"];

pub fn is_virtual(name: &str) -> bool {
    let n = name.to_lowercase();
    VIRTUAL_HINTS.iter().any(|h| n.contains(h))
}

/// Lower is a better automatic choice for where the user listens: headphones and speakers before
/// the analogue jack, before HDMI/digital outputs that usually have nothing attached.
fn listening_rank(name: &str) -> u8 {
    let n = name.to_lowercase();
    if ["headphone", "headset", "speaker", "earphone", "earbud"].iter().any(|h| n.contains(h)) {
        0
    } else if ["hdmi", "digital", "spdif", "s/pdif", "monitor", "display", "high definition audio"].iter().any(|h| n.contains(h)) {
        2
    } else {
        1
    }
}

/// Another mixer that is running owns its own virtual devices; using them would play every
/// sound twice (once through that mixer, once through Audiora).
fn owned_by_running_mixer(name: &str, running: &[String]) -> bool {
    let n = name.to_lowercase();
    let any = |frags: &[&str]| running.iter().any(|p| frags.iter().any(|f| p.contains(f)));
    ((n.contains("sonar") || n.contains("steelseries")) && any(&["steelseriessonar", "steelseriesgg"]))
        || ((n.contains("voicemeeter") || n.contains("vb-audio voicemeeter")) && any(&["voicemeeter"]))
}

/// What the engine will actually use.
#[derive(Clone, Debug, Default)]
pub struct Resolved {
    pub master_out: Option<String>,
    pub mic_in: Option<String>,
    pub mic_out: Option<String>,
    pub devices: [Option<String>; APP_CHANNELS],
    /// True where a channel device was picked automatically.
    pub auto: [bool; APP_CHANNELS],
    /// Why a configured channel device is not used.
    pub blocked: [Option<String>; APP_CHANNELS],
    /// Where applications of device-less channels play while Audiora captures them directly.
    pub parking: Option<String>,
    pub parking_auto: bool,
}

impl Resolved {
    /// A channel listening to the device the master plays into would hear its own output and feed
    /// it back forever. Such a channel stays silent and says why; the same goes for the
    /// microphone output. Call again whenever the master changes.
    pub fn enforce_master(&mut self) {
        let Some(master) = self.master_out.clone() else { return };
        for i in 0..APP_CHANNELS {
            if self.devices[i].as_deref() == Some(master.as_str()) {
                self.devices[i] = None;
                self.auto[i] = false;
                self.blocked[i] = Some(LOOP_MSG.into());
            }
        }
        if self.mic_out.as_deref() == Some(master.as_str()) {
            self.mic_out = None;
        }
        // parking on the speakers would play every routed app twice
        if self.parking.as_deref() == Some(master.as_str()) {
            self.parking = None;
        }
    }
}

const LOOP_MSG: &str = "Same device as your speakers: Audiora would play the sound back into itself. Pick a virtual cable.";

pub fn resolve(cfg: &Config, devs: &[DeviceInfo], running: &[String]) -> Resolved {
    let exists = |id: &Option<String>, flow: Flow| id.as_ref().filter(|i| devs.iter().any(|d| &d.id == *i && d.flow == flow)).cloned();
    let mut r = Resolved {
        master_out: exists(&cfg.master_out, Flow::Render),
        mic_in: exists(&cfg.mic_in, Flow::Capture),
        mic_out: exists(&cfg.mic_out, Flow::Render),
        ..Default::default()
    };
    let mut chosen: Vec<String> = cfg.devices.iter().filter_map(|d| exists(d, Flow::Render)).collect();
    chosen.extend(exists(&cfg.parking, Flow::Render));
    // Master: the system default unless it is virtual (then it would be a loop) or taken by a
    // channel, else the most plausible real output.
    if r.master_out.is_none() {
        // never a Bluetooth headset's telephone profile ("Hands-Free", 8-16 kHz mono)
        let free = |d: &&DeviceInfo| {
            d.flow == Flow::Render && !is_virtual(&d.name) && !chosen.contains(&d.id) && d.sample_rate >= 32_000 && !d.name.to_lowercase().contains("hands-free")
        };
        r.master_out = devs
            .iter()
            .filter(free)
            .find(|d| d.is_default)
            .or_else(|| devs.iter().filter(free).min_by_key(|d| listening_rank(&d.name)))
            .map(|d| d.id.clone());
    }
    // Microphone: never a Bluetooth hands-free microphone (8 kHz): opening it would drop the
    // headset's playback quality to telephone grade.
    if r.mic_in.is_none() {
        let usable = |d: &&DeviceInfo| d.flow == Flow::Capture && !is_virtual(&d.name) && d.sample_rate >= 16_000;
        r.mic_in = devs.iter().filter(usable).find(|d| d.is_default).or_else(|| devs.iter().find(usable)).map(|d| d.id.clone());
    }
    // Processed microphone: Audiora's own driver has a "Mic Feed" output wired to the
    // "Audiora Microphone" every program can pick, so with the driver installed this just works.
    // Where that driver cannot load (Secure Boot on), a signed virtual cable does the same job:
    // the engine plays into "CABLE Input" and programs pick "CABLE Output".
    if r.mic_out.is_none() {
        let named = |d: &&DeviceInfo, a: &str, b: &str| {
            let n = d.name.to_lowercase();
            d.flow == Flow::Render && n.contains(a) && n.contains(b)
        };
        // VB-Audio has named its main input "CABLE Input" and "Speakers"; the "16 ch" one is the
        // second input of the same cable
        let vb = |d: &&DeviceInfo| d.flow == Flow::Render && driver_of(&d.name).as_deref() == Some("vb-audio virtual cable");
        r.mic_out = devs
            .iter()
            .find(|d| named(d, "audiora", "mic feed"))
            .or_else(|| devs.iter().filter(vb).find(|d| !d.name.to_lowercase().contains("16")))
            .or_else(|| devs.iter().find(vb))
            .map(|d| d.id.clone());
    }
    let mut used: HashSet<String> = HashSet::new();
    used.extend(r.master_out.clone());
    used.extend(r.mic_out.clone());
    for i in 0..APP_CHANNELS {
        r.devices[i] = exists(&cfg.devices[i], Flow::Render);
        used.extend(r.devices[i].clone());
    }
    // Automatic picks: a device literally named for the channel first, then any free virtual
    // output nobody else is using.
    // The cable that carries the processed microphone is off limits as a whole: VB-Audio's cable
    // has two inputs ("CABLE Input" and "CABLE In 16ch") into the same output, so a channel on the
    // second one would hear the microphone (and play your voice back to you), and apps routed to
    // that channel would be heard by everyone in the call.
    let mic_cable = r.mic_out.as_ref().and_then(|id| devs.iter().find(|d| &d.id == id)).and_then(|d| driver_of(&d.name));
    let mut pool: Vec<&DeviceInfo> = devs
        .iter()
        .filter(|d| {
            let n = d.name.to_lowercase();
            d.flow == Flow::Render
                && is_virtual(&d.name)
                && !owned_by_running_mixer(&d.name, running)
                && !n.contains("microphone")
                && !n.contains("mic")
                && (mic_cable.is_none() || driver_of(&d.name) != mic_cable)
        })
        .collect();
    pool.sort_by_key(|d| d.name.to_lowercase());
    for i in 0..APP_CHANNELS {
        if r.devices[i].is_some() {
            continue;
        }
        let word = CHANNELS[i].0;
        let named = pool.iter().find(|d| {
            let n = d.name.to_lowercase();
            n.contains("audiora") && n.contains(word) && !used.contains(&d.id)
        });
        // Devices named for another channel are kept for that channel.
        let generic = |d: &&&DeviceInfo| {
            let n = d.name.to_lowercase();
            !used.contains(&d.id) && !(n.contains("audiora") && CHANNELS.iter().any(|(k, _)| n.contains(k)))
        };
        let pick = named.or_else(|| pool.iter().find(generic));
        if let Some(d) = pick {
            r.devices[i] = Some(d.id.clone());
            r.auto[i] = true;
            used.insert(d.id.clone());
        }
    }
    // Parking output for channels without a virtual device: chosen, else an output that normally
    // has nothing attached (S/PDIF first, then monitor HDMI ports). Never ordinary speakers.
    if r.devices.iter().any(Option::is_none) {
        r.parking = exists(&cfg.parking, Flow::Render).filter(|p| !used.contains(p) || cfg.parking.as_ref() == Some(p));
        if r.parking.is_none() {
            let rank = |d: &DeviceInfo| {
                let n = d.name.to_lowercase();
                if ["digital output", "spdif", "s/pdif", "optical"].iter().any(|h| n.contains(h)) {
                    Some(0)
                } else if ["hdmi", "displayport", "high definition audio"].iter().any(|h| n.contains(h)) {
                    Some(1)
                } else {
                    None
                }
            };
            r.parking = devs
                .iter()
                .filter(|d| d.flow == Flow::Render && !is_virtual(&d.name) && !used.contains(&d.id))
                .filter_map(|d| rank(d).map(|k| (k, d)))
                .min_by_key(|(k, _)| *k)
                .map(|(_, d)| d.id.clone());
            r.parking_auto = r.parking.is_some();
        }
    }
    r.enforce_master();
    r
}

/// Application → channel assignments. `prev` remembers the output the user had set in Windows
/// before Audiora took over, so letting go restores it.
#[derive(Default)]
pub struct Routes {
    map: BTreeMap<String, (String, Option<String>)>,
}

impl Routes {
    fn load(dir: &Path) -> Self {
        let v: Value = fs::read_to_string(dir.join("routes.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
        let mut map = BTreeMap::new();
        if let Some(o) = v["routes"].as_object() {
            for (app, r) in o {
                if let Some(ch) = r["channel"].as_str().filter(|c| channel_index(c).is_some_and(|i| i < APP_CHANNELS)) {
                    map.insert(app.clone(), (ch.to_owned(), opt(&r["prev"])));
                }
            }
        }
        Self { map }
    }

    fn save(&self, dir: &Path) -> Result<(), String> {
        let routes: Map<String, Value> =
            self.map.iter().map(|(a, (c, p))| (a.clone(), json!({ "channel": c, "prev": p }))).collect();
        write_json(&dir.join("routes.json"), &json!({ "version": 1, "routes": routes }))
    }
}

/// Programs whose microphone is Audiora Microphone (the processed voice). `prev` remembers the
/// input the user had set in Windows for that program, so letting go restores it.
#[derive(Default)]
pub struct MicRoutes {
    map: BTreeMap<String, Option<String>>,
}

impl MicRoutes {
    fn load(dir: &Path) -> Self {
        let v: Value = fs::read_to_string(dir.join("mic-routes.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
        let map = v["apps"].as_object().map(|o| o.iter().map(|(a, r)| (a.clone(), opt(&r["prev"]))).collect()).unwrap_or_default();
        Self { map }
    }

    fn save(&self, dir: &Path) -> Result<(), String> {
        let apps: Map<String, Value> = self.map.iter().map(|(a, p)| (a.clone(), json!({ "prev": p }))).collect();
        write_json(&dir.join("mic-routes.json"), &json!({ "version": 1, "apps": apps }))
    }
}

/// The driver part of an endpoint name, "VB-Audio Virtual Cable" in "CABLE Input (2- VB-Audio
/// Virtual Cable)", without Windows' "2- " instance prefix. `None` for Audiora's own endpoints:
/// they are separate devices on one driver.
fn driver_of(name: &str) -> Option<String> {
    let inner = name.rsplit_once('(')?.1.trim_end_matches(')').trim();
    let inner = inner.split_once("- ").filter(|(n, _)| n.chars().all(|c| c.is_ascii_digit())).map_or(inner, |(_, rest)| rest);
    (!inner.to_lowercase().contains("audiora")).then(|| inner.to_lowercase())
}

/// True for an output whose sound ends up in a microphone: Audiora's own endpoints, and every input
/// of the cable that carries the processed microphone. None of them may be the Windows default.
pub fn feeds_microphone(name: &str, mic_out: Option<&str>, devs: &[DeviceInfo]) -> bool {
    if name.to_lowercase().starts_with("audiora ") {
        return true;
    }
    let cable = mic_out.and_then(|id| devs.iter().find(|d| d.id == id)).and_then(|d| driver_of(&d.name));
    cable.is_some() && driver_of(name) == cable
}

/// The capture endpoint every program can pick to hear the processed microphone: Audiora's own
/// driver's "Audiora Microphone", else the signed virtual cable's "CABLE Output".
pub fn audiora_microphone(devs: &[DeviceInfo]) -> Option<String> {
    let capture = |prefix: &str| devs.iter().find(|d| d.flow == Flow::Capture && d.name.to_lowercase().starts_with(prefix));
    capture("audiora microphone").or_else(|| capture("cable output")).map(|d| d.id.clone())
}

/// Per-game profiles: application → channel → preset name.
#[derive(Default)]
pub struct Profiles {
    map: BTreeMap<String, BTreeMap<String, String>>,
}

impl Profiles {
    fn load(dir: &Path) -> Self {
        let v: Value = fs::read_to_string(dir.join("app-profiles.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
        let mut map: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        if let Some(o) = v["profiles"].as_object() {
            for (app, per) in o {
                for (ch, name) in per.as_object().into_iter().flatten() {
                    if let (true, Some(n)) = (channel_index(ch).is_some(), name.as_str()) {
                        map.entry(app.clone()).or_default().insert(ch.clone(), n.to_owned());
                    }
                }
            }
        }
        Self { map }
    }

    fn save(&self, dir: &Path) -> Result<(), String> {
        write_json(&dir.join("app-profiles.json"), &json!({ "version": 1, "profiles": self.map }))
    }
}

pub struct Channels {
    dir: PathBuf,
    params: Arc<MixerParams>,
    pub config: Mutex<Config>,
    pub resolved: Resolved,
    /// Device id each application channel is tapping, if its strip is online.
    online: [Option<String>; APP_CHANNELS],
    errors: Vec<Option<String>>,
    routes: Mutex<Routes>,
    mic_routes: Mutex<MicRoutes>,
    profiles: Mutex<Profiles>,
    pub presets: CPresets,
    /// Starts direct captures of applications (channels without a virtual device).
    tapper: Option<AppTapper>,
    /// Running direct captures: process-tree root -> (channel, stop flag).
    taps: Mutex<HashMap<u32, (String, Arc<AtomicBool>)>>,
}

impl Channels {
    pub fn new(
        dir: &Path,
        params: Arc<MixerParams>,
        resolved: Resolved,
        online: [Option<String>; APP_CHANNELS],
        errors: Vec<Option<String>>,
        tapper: Option<AppTapper>,
    ) -> Self {
        Self {
            tapper,
            taps: Mutex::default(),
            dir: dir.to_owned(),
            presets: CPresets::new(dir),
            config: Mutex::new(Config::load(dir)),
            routes: Mutex::new(Routes::load(dir)),
            mic_routes: Mutex::new(MicRoutes::load(dir)),
            profiles: Mutex::new(Profiles::load(dir)),
            params,
            resolved,
            online,
            errors,
        }
    }

    /// True when channel `i` has no virtual device and captures its applications directly.
    fn direct(&self, i: usize) -> bool {
        i < APP_CHANNELS && self.online[i].is_none() && self.resolved.parking.is_some() && self.tapper.is_some()
    }

    /// Where applications of a channel must play: its virtual device, or the parking output.
    fn device_of(&self, key: &str) -> Option<&String> {
        let i = channel_index(key)?;
        self.online.get(i)?.as_ref().or_else(|| if self.direct(i) { self.resolved.parking.as_ref() } else { None })
    }

    pub fn parking(&self) -> Option<&str> {
        self.resolved.parking.as_deref()
    }

    /// Our own devices: never remembered as an application's "previous" output.
    fn ours(&self, device: &str) -> bool {
        self.online.iter().flatten().any(|o| o == device) || self.parking() == Some(device)
    }

    /// Writes new device choices; they take effect when the engine restarts.
    pub fn config_set(&self, req: &Value) -> Result<Value, String> {
        let mut cfg = self.config.lock().map_err(|_| "config lock poisoned")?;
        let mut next = cfg.clone();
        let take = |v: &Value| -> Option<Option<String>> { if v.is_null() { Some(None) } else { v.as_str().map(|s| Some(s.to_owned())) } };
        for (field, slot) in [
            ("master_out", &mut next.master_out),
            ("mic_in", &mut next.mic_in),
            ("mic_out", &mut next.mic_out),
            ("parking", &mut next.parking),
        ] {
            if let Some(v) = req.get(field) {
                *slot = take(v).ok_or_else(|| format!("\"{field}\" must be a device id or null"))?;
            }
        }
        for (field, slot) in [("mic_raw", &mut next.mic_raw), ("sim_r", &mut next.sim_r)] {
            if let Some(v) = req.get(field) {
                *slot = v.as_bool().ok_or_else(|| format!("\"{field}\" must be true or false"))?;
            }
        }
        if let Some(d) = req.get("devices").and_then(Value::as_object) {
            for (k, v) in d {
                let i = channel_index(k).filter(|i| *i < APP_CHANNELS).ok_or_else(|| format!("unknown channel \"{k}\""))?;
                next.devices[i] = take(v).ok_or("device must be an id or null")?;
            }
        }
        let used: Vec<&String> = next.devices.iter().flatten().collect();
        if used.iter().enumerate().any(|(i, a)| used[i + 1..].contains(a)) {
            return Err("two channels cannot share one device".into());
        }
        let clash = |id: &Option<String>| id.as_ref().is_some_and(|i| used.contains(&i));
        // the master that will actually play, whether chosen or automatic
        let master = next.master_out.clone().or_else(|| self.resolved.master_out.clone());
        if clash(&master) {
            return Err("a channel cannot use the device you listen on: the sound would loop back into itself".into());
        }
        if next.parking.is_some() && (next.parking == master || clash(&next.parking)) {
            return Err("the parking output must be an output you do not listen to and no channel uses".into());
        }
        next.save(&self.dir)?;
        *cfg = next;
        Ok(json!({ "restart": true }))
    }

    pub fn channels_json(&self, devs: &[DeviceInfo]) -> Value {
        let name_of = |id: &Option<String>| id.as_ref().and_then(|i| devs.iter().find(|d| &d.id == i).map(|d| d.name.clone()));
        let cfg = self.config.lock().map(|c| c.clone()).unwrap_or_default();
        let list: Vec<Value> = CHANNELS
            .iter()
            .enumerate()
            .map(|(i, (key, name))| {
                if i < APP_CHANNELS {
                    let mode = if self.online[i].is_some() { "device" } else if self.direct(i) { "direct" } else { "none" };
                    json!({
                        "key": key, "name": name, "strip": i, "kind": "apps", "mode": mode,
                        "device_id": self.resolved.devices[i], "device_name": name_of(&self.resolved.devices[i]),
                        "auto": self.resolved.auto[i], "online": mode != "none", "error": self.errors[i],
                    })
                } else {
                    json!({
                        "key": key, "name": name, "strip": i, "kind": "mic",
                        "device_id": self.resolved.mic_in, "device_name": name_of(&self.resolved.mic_in),
                        "auto": cfg.mic_in.is_none(), "online": self.errors[i].is_none() && self.resolved.mic_in.is_some(), "error": self.errors[i],
                    })
                }
            })
            .collect();
        json!({
            "channels": list,
            "master_out": { "device_id": self.resolved.master_out, "device_name": name_of(&self.resolved.master_out), "auto": cfg.master_out.is_none() },
            "mic_out": { "device_id": self.resolved.mic_out, "device_name": name_of(&self.resolved.mic_out), "auto": cfg.mic_out.is_none() },
            "parking": { "device_id": self.resolved.parking, "device_name": name_of(&self.resolved.parking), "auto": self.resolved.parking_auto },
            "config": cfg.to_json(),
        })
    }

    pub fn routes_json(&self) -> Value {
        let r = self.routes.lock().map(|r| r.map.clone()).unwrap_or_default();
        let routes: Map<String, Value> = r.into_iter().map(|(a, (c, _))| (a, json!(c))).collect();
        json!({ "routes": routes })
    }

    pub fn route_of(&self, app: &str) -> Option<String> {
        self.routes.lock().ok()?.map.get(&app.to_lowercase()).map(|(c, _)| c.clone())
    }

    /// Which channel an application's audio currently reaches, judged by the device it plays into
    /// (for the parking output: the channel the application is assigned to).
    pub fn channel_now(&self, app: &str, device_id: &str) -> Option<String> {
        if let Some(i) = (0..APP_CHANNELS).find(|i| self.online[*i].as_deref() == Some(device_id)) {
            return Some(CHANNELS[i].0.to_owned());
        }
        (self.parking() == Some(device_id)).then(|| self.route_of(app)).flatten()
    }

    /// Assigns an application to a channel (`None` lets it go back to where it was).
    pub fn route_app(&self, app: &str, channel: Option<&str>) -> Result<Value, String> {
        let key = app.to_lowercase();
        if key.is_empty() || key == "system sounds" {
            return Err("that application cannot be routed".into());
        }
        let target = match channel {
            None => None,
            Some(c) => {
                let i = channel_index(c).filter(|i| *i < APP_CHANNELS).ok_or_else(|| format!("\"{c}\" is not an application channel"))?;
                let dev = self.device_of(c).cloned().ok_or_else(|| {
                    format!("the {} channel has nowhere to send apps: choose an unused output for direct capture in Setup", CHANNELS[i].1)
                })?;
                Some((c.to_owned(), dev))
            }
        };
        let sessions = audiora_hal::list_sessions().unwrap_or_default();
        let pids: Vec<u32> = sessions.iter().filter(|s| !s.system_sounds && s.name.to_lowercase() == key).map(|s| s.pid).collect();
        let mut routes = self.routes.lock().map_err(|_| "routes lock poisoned")?;
        match target {
            Some((ch, dev)) => {
                // Remember what the user had, but never remember our own device as "previous".
                let prev = routes.map.get(&key).map(|(_, p)| p.clone()).unwrap_or_else(|| {
                    pids.first().and_then(|p| audiora_hal::get_app_output(*p).ok().flatten()).filter(|d| !self.ours(d))
                });
                let mut err = None;
                for pid in &pids {
                    if let Err(e) = audiora_hal::set_app_output(*pid, Some(&dev)) {
                        err = Some(e.to_string());
                    }
                }
                routes.map.insert(key.clone(), (ch, prev));
                routes.save(&self.dir)?;
                drop(routes);
                self.sync_taps();
                match err {
                    Some(e) => Err(e),
                    None => Ok(json!({ "app": app, "channel": channel, "live": !pids.is_empty() })),
                }
            }
            None => {
                let prev = routes.map.remove(&key).and_then(|(_, p)| p);
                for pid in &pids {
                    let _ = audiora_hal::set_app_output(*pid, prev.as_deref());
                }
                routes.save(&self.dir)?;
                drop(routes);
                self.sync_taps();
                Ok(json!({ "app": app, "channel": Value::Null, "live": !pids.is_empty() }))
            }
        }
    }

    /// Programs using a microphone right now, one entry per program, and whether each records
    /// the processed voice (Audiora Microphone).
    pub fn mic_apps_json(&self) -> Value {
        let devs = audiora_hal::list_devices().unwrap_or_default();
        let ours = audiora_microphone(&devs);
        let routed = self.mic_routes.lock().map(|m| m.map.clone()).unwrap_or_default();
        let own = std::process::id();
        let mut apps: BTreeMap<String, Value> = BTreeMap::new();
        for s in audiora_hal::list_capture_sessions().unwrap_or_default() {
            if s.system_sounds || s.pid == own || s.pid == 0 {
                continue;
            }
            let key = s.name.to_lowercase();
            let entry = apps.entry(key.clone()).or_insert_with(|| {
                json!({ "name": s.name, "routed": routed.contains_key(&key), "active": false, "peak": 0.0, "device_name": s.device_name, "on_audiora": false })
            });
            if s.active {
                entry["active"] = json!(true);
            }
            if s.peak > entry["peak"].as_f64().unwrap_or(0.0) as f32 {
                entry["peak"] = json!(s.peak);
            }
            if ours.as_deref() == Some(s.device_id.as_str()) {
                entry["on_audiora"] = json!(true);
                entry["device_name"] = json!(s.device_name);
            }
        }
        // routed programs that are not recording right now still show, so they can be let go
        for app in routed.keys() {
            apps.entry(app.clone()).or_insert_with(|| json!({ "name": app, "routed": true, "active": false, "peak": 0.0, "device_name": null, "on_audiora": false }));
        }
        let name = ours.as_ref().and_then(|id| devs.iter().find(|d| &d.id == id)).map(|d| d.name.split(" (").next().unwrap_or(&d.name).to_owned());
        json!({ "apps": apps.into_values().collect::<Vec<_>>(), "audiora_microphone": ours.is_some(), "processed_mic": name })
    }

    /// Makes a program record the processed voice (`on`), or gives it back the microphone it had.
    pub fn mic_route(&self, app: &str, on: bool) -> Result<Value, String> {
        let key = app.to_lowercase();
        if key.is_empty() {
            return Err("missing application name".into());
        }
        let devs = audiora_hal::list_devices().unwrap_or_default();
        let ours = audiora_microphone(&devs);
        let pids: Vec<u32> = audiora_hal::list_capture_sessions()
            .unwrap_or_default()
            .iter()
            .filter(|s| !s.system_sounds && s.name.to_lowercase() == key)
            .map(|s| s.pid)
            .collect();
        let mut routes = self.mic_routes.lock().map_err(|_| "mic routes lock poisoned")?;
        if on {
            let dev = ours.ok_or("no processed microphone: install Audiora's driver (test signing) or a signed virtual cable")?;
            let prev = routes.map.get(&key).cloned().unwrap_or_else(|| pids.first().and_then(|p| audiora_hal::get_app_input(*p).ok().flatten()).filter(|d| *d != dev));
            let mut err = None;
            for pid in &pids {
                if let Err(e) = audiora_hal::set_app_input(*pid, Some(&dev)) {
                    err = Some(e.to_string());
                }
            }
            routes.map.insert(key, prev);
            routes.save(&self.dir)?;
            err.map_or(Ok(json!({ "app": app, "routed": true, "live": !pids.is_empty() })), Err)
        } else {
            let prev = routes.map.remove(&key).flatten();
            for pid in &pids {
                let _ = audiora_hal::set_app_input(*pid, prev.as_deref());
            }
            routes.save(&self.dir)?;
            Ok(json!({ "app": app, "routed": false, "live": !pids.is_empty() }))
        }
    }

    /// Sends every running routed application back to where it was. Called on shutdown so that
    /// closing Audiora never leaves programs playing into a device nobody is listening to.
    pub fn release_all(&self) {
        if let Ok(mut taps) = self.taps.lock() {
            for (_, (_, stop)) in taps.drain() {
                stop.store(true, Ordering::Relaxed);
            }
        }
        // programs recording the processed voice get their own microphone back: without the engine
        // Audiora Microphone is silent
        if let Ok(mic) = self.mic_routes.lock() {
            let sessions = audiora_hal::list_capture_sessions().unwrap_or_default();
            for (app, prev) in &mic.map {
                for s in sessions.iter().filter(|s| !s.system_sounds && &s.name.to_lowercase() == app) {
                    let _ = audiora_hal::set_app_input(s.pid, prev.as_deref());
                }
            }
        }
        let Ok(routes) = self.routes.lock() else { return };
        let sessions = audiora_hal::list_sessions().unwrap_or_default();
        for (app, (_, prev)) in &routes.map {
            for s in sessions.iter().filter(|s| !s.system_sounds && &s.name.to_lowercase() == app) {
                let _ = audiora_hal::set_app_output(s.pid, prev.as_deref());
            }
        }
    }

    /// Keeps programs that record the processed voice on Audiora Microphone (they open their
    /// microphone again on every launch).
    fn sync_mic_routes(&self, own: u32) {
        let routed: Vec<String> = match self.mic_routes.lock() {
            Ok(m) if !m.map.is_empty() => m.map.keys().cloned().collect(),
            _ => return,
        };
        let Some(dev) = audiora_microphone(&audiora_hal::list_devices().unwrap_or_default()) else { return };
        for s in audiora_hal::list_capture_sessions().unwrap_or_default() {
            if s.system_sounds || s.pid == own || !routed.contains(&s.name.to_lowercase()) {
                continue;
            }
            if audiora_hal::get_app_input(s.pid).ok().flatten().as_ref() != Some(&dev) {
                let _ = audiora_hal::set_app_input(s.pid, Some(&dev));
            }
        }
    }

    pub fn profiles_json(&self) -> Value {
        let p = self.profiles.lock().map(|p| p.map.clone()).unwrap_or_default();
        json!({ "profiles": p })
    }

    pub fn profile_set(&self, app: &str, channel: &str, preset: Option<&str>) -> Result<Value, String> {
        channel_index(channel).ok_or_else(|| format!("unknown channel \"{channel}\""))?;
        let key = app.to_lowercase();
        if key.is_empty() {
            return Err("missing application name".into());
        }
        let mut p = self.profiles.lock().map_err(|_| "profiles lock poisoned")?;
        match preset {
            Some(name) => {
                self.presets.exists(channel, name).then_some(()).ok_or_else(|| format!("no preset named \"{name}\" on {channel}"))?;
                p.map.entry(key).or_default().insert(channel.to_owned(), name.to_owned());
            }
            None => {
                if let Some(per) = p.map.get_mut(&key) {
                    per.remove(channel);
                    if per.is_empty() {
                        p.map.remove(&key);
                    }
                }
            }
        }
        p.save(&self.dir)?;
        Ok(json!({}))
    }

    /// Makes the running direct captures match the routes: one capture per program (its process
    /// tree), on the channel it is assigned to, for channels that have no virtual device.
    fn sync_taps(&self) {
        let Some(tapper) = &self.tapper else { return };
        let routes = self.routes.lock().map(|r| r.map.clone()).unwrap_or_default();
        let sessions = audiora_hal::list_sessions().unwrap_or_default();
        let table = audiora_hal::process_table();
        let own = std::process::id();
        let mut want: HashMap<u32, String> = HashMap::new();
        for s in sessions.iter().filter(|s| !s.system_sounds && s.pid != 0 && s.pid != own) {
            if let Some((ch, _)) = routes.get(&s.name.to_lowercase()) {
                if channel_index(ch).is_some_and(|i| self.direct(i)) {
                    want.insert(audiora_hal::process_tree_root(&table, s.pid), ch.clone());
                }
            }
        }
        let Ok(mut taps) = self.taps.lock() else { return };
        taps.retain(|root, (ch, stop)| {
            let keep = !stop.load(Ordering::Relaxed) && want.get(root) == Some(ch);
            if !keep {
                stop.store(true, Ordering::Relaxed);
            }
            keep
        });
        for (root, ch) in want {
            if taps.contains_key(&root) {
                continue;
            }
            let Some(strip) = channel_index(&ch) else { continue };
            match tapper.attach(root, strip) {
                Ok(stop) => {
                    taps.insert(root, (ch, stop));
                }
                Err(e) => eprintln!("cannot capture process {root}: {e}"),
            }
        }
    }

    fn apply_profile(&self, app: &str) {
        let per = self.profiles.lock().ok().and_then(|p| p.map.get(&app.to_lowercase()).cloned());
        for (channel, preset) in per.into_iter().flatten() {
            if let Some(strip) = channel_index(&channel) {
                if let Err(e) = self.presets.load(&channel, &preset, strip, &self.params) {
                    eprintln!("profile for {app}: {e}");
                }
            }
        }
    }

    /// Keeps routed applications on their channel (they re-open their audio on every launch) and
    /// applies a game's profile the moment it starts making sound. Runs until `stop`.
    pub fn watch(self: &Arc<Self>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
        let me = self.clone();
        std::thread::spawn(move || {
            let mut seen: HashSet<u32> = HashSet::new();
            let own = std::process::id();
            while !stop.load(Ordering::Relaxed) {
                if let Ok(sessions) = audiora_hal::list_sessions() {
                    let mut now: HashMap<u32, String> = HashMap::new();
                    for s in sessions.iter().filter(|s| !s.system_sounds && s.pid != own && s.pid != 0) {
                        now.insert(s.pid, s.name.to_lowercase());
                    }
                    for (pid, name) in &now {
                        if let Some(dev) = me.route_of(name).and_then(|c| me.device_of(&c).cloned()) {
                            if audiora_hal::get_app_output(*pid).ok().flatten().as_ref() != Some(&dev) {
                                let _ = audiora_hal::set_app_output(*pid, Some(&dev));
                            }
                        }
                        if seen.insert(*pid) {
                            me.apply_profile(name);
                        }
                    }
                    seen.retain(|p| now.contains_key(p));
                }
                me.sync_taps();
                me.sync_mic_routes(own);
                for _ in 0..15 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str, flow: Flow, id: &str, default: bool) -> DeviceInfo {
        DeviceInfo { id: id.into(), name: name.into(), flow, is_default: default, sample_rate: 48000, channels: 2 }
    }

    #[test]
    fn master_skips_a_virtual_default() {
        let devs = [dev("Sonar - Gaming", Flow::Render, "v", true), dev("Headphones", Flow::Render, "h", false)];
        let r = resolve(&Config::default(), &devs, &[]);
        assert_eq!(r.master_out.as_deref(), Some("h"));
    }

    #[test]
    fn automatic_choices_prefer_headphones_and_avoid_hands_free_mics() {
        let mut headset = dev("Headset (JBL)", Flow::Capture, "hf", false);
        headset.sample_rate = 8000;
        let devs = [
            dev("Sonar - Gaming", Flow::Render, "v", true),
            dev("1 - PHL 243V7 (AMD High Definition Audio Device)", Flow::Render, "hdmi", false),
            dev("Realtek Digital Output", Flow::Render, "spdif", false),
            dev("Headphones (JBL Quantum 360)", Flow::Render, "jbl", false),
            dev("Sonar - Microphone", Flow::Capture, "vmic", true),
            headset,
            dev("Microphone (Realtek)", Flow::Capture, "mic", false),
        ];
        let r = resolve(&Config::default(), &devs, &[]);
        assert_eq!(r.master_out.as_deref(), Some("jbl"));
        assert_eq!(r.mic_in.as_deref(), Some("mic"));
    }

    #[test]
    fn channel_devices_prefer_audiora_names_then_free_cables() {
        let devs = [
            dev("Speakers", Flow::Render, "s", true),
            dev("Audiora - Chat", Flow::Render, "chat", false),
            dev("CABLE Input (VB-Audio Virtual Cable)", Flow::Render, "c1", false),
            dev("CABLE-A Input (VB-Audio Virtual Cable A)", Flow::Render, "c2", false),
        ];
        let r = resolve(&Config::default(), &devs, &[]);
        assert_eq!(r.devices[1].as_deref(), Some("chat"));
        assert!(r.devices[0].is_some() && r.devices[0] != r.devices[1]);
        assert!(r.auto[0] && r.auto[1]);
    }

    #[test]
    fn audiora_driver_endpoints_are_picked_up_without_setup() {
        // names as Windows shows them once the Audiora Virtual Audio driver is installed
        let devs = [
            dev("Headphones (JBL Quantum 360)", Flow::Render, "jbl", true),
            dev("Audiora Game (Audiora Virtual Audio)", Flow::Render, "game", false),
            dev("Audiora Chat (Audiora Virtual Audio)", Flow::Render, "chat", false),
            dev("Audiora Media (Audiora Virtual Audio)", Flow::Render, "media", false),
            dev("Audiora Aux (Audiora Virtual Audio)", Flow::Render, "aux", false),
            dev("Audiora Music (Audiora Virtual Audio)", Flow::Render, "music", false),
            dev("Audiora Mic Feed (Audiora Virtual Audio)", Flow::Render, "feed", false),
            dev("Audiora Microphone (Audiora Virtual Audio)", Flow::Capture, "amic", true),
            dev("Microphone (Realtek)", Flow::Capture, "mic", false),
        ];
        let r = resolve(&Config::default(), &devs, &[]);
        assert_eq!(r.master_out.as_deref(), Some("jbl"));
        let ch: Vec<_> = r.devices.iter().map(|d| d.as_deref()).collect();
        assert_eq!(ch, [Some("game"), Some("chat"), Some("media"), Some("aux"), Some("music")]);
        assert_eq!(r.mic_out.as_deref(), Some("feed"));
        // even as the Windows default, Audiora's own microphone is never the engine's input (a loop)
        assert_eq!(r.mic_in.as_deref(), Some("mic"));
        assert!(r.parking.is_none(), "no parking needed when every channel has its device");
    }

    #[test]
    fn mic_routes_find_audiora_microphone_and_survive_a_restart() {
        let devs = [
            dev("Microphone (Realtek)", Flow::Capture, "mic", true),
            dev("Audiora Mic Feed (Audiora Virtual Audio)", Flow::Render, "feed", false),
            dev("Audiora Microphone (Audiora Virtual Audio)", Flow::Capture, "amic", false),
        ];
        assert_eq!(audiora_microphone(&devs).as_deref(), Some("amic"));
        assert_eq!(audiora_microphone(&devs[..2]), None);
        // without Audiora's driver (Secure Boot on) the signed virtual cable stands in
        let cable = [
            dev("Microphone (Realtek)", Flow::Capture, "mic", true),
            dev("CABLE Input (VB-Audio Virtual Cable)", Flow::Render, "cin", false),
            dev("CABLE Output (VB-Audio Virtual Cable)", Flow::Capture, "cout", false),
        ];
        assert_eq!(audiora_microphone(&cable).as_deref(), Some("cout"));
        let r = resolve(&Config::default(), &cable, &[]);
        assert_eq!(r.mic_out.as_deref(), Some("cin"));
        assert!(r.devices.iter().all(|d| d.as_deref() != Some("cin")), "the cable is never a channel device too");
        // VB-Audio's second input feeds the same cable: never a channel either
        let two = [
            dev("Headphones (JBL Quantum 360)", Flow::Render, "jbl", true),
            dev("CABLE Input (2- VB-Audio Virtual Cable)", Flow::Render, "cin", false),
            dev("CABLE In 16ch (2- VB-Audio Virtual Cable)", Flow::Render, "c16", false),
            dev("CABLE Output (2- VB-Audio Virtual Cable)", Flow::Capture, "cout", false),
        ];
        let r = resolve(&Config::default(), &two, &[]);
        assert_eq!(r.mic_out.as_deref(), Some("cin"));
        assert!(r.devices.iter().all(|d| d.is_none()), "{:?}", r.devices);
        assert_eq!(driver_of("CABLE In 16ch (2- VB-Audio Virtual Cable)").as_deref(), Some("vb-audio virtual cable"));
        assert_eq!(driver_of("Audiora Game (Audiora Virtual Audio)"), None);
        // the names a newer VB-Audio release uses
        let renamed = [
            dev("Headphones (JBL Quantum 360)", Flow::Render, "jbl", true),
            dev("Speakers (VB-Audio Virtual Cable)", Flow::Render, "spk", false),
            dev("CABLE In 16 Ch (VB-Audio Virtual Cable)", Flow::Render, "c16", false),
            dev("CABLE Output (VB-Audio Virtual Cable)", Flow::Capture, "cout", false),
        ];
        let r = resolve(&Config::default(), &renamed, &[]);
        assert_eq!(r.mic_out.as_deref(), Some("spk"));
        assert!(r.devices.iter().all(|d| d.is_none()), "{:?}", r.devices);
        assert_eq!(r.master_out.as_deref(), Some("jbl"));
        assert!(feeds_microphone("Speakers (VB-Audio Virtual Cable)", Some("spk"), &renamed));
        assert!(feeds_microphone("CABLE In 16 Ch (VB-Audio Virtual Cable)", Some("spk"), &renamed));
        assert!(!feeds_microphone("Headphones (JBL Quantum 360)", Some("spk"), &renamed));
        assert!(feeds_microphone("Audiora Game (Audiora Virtual Audio)", None, &renamed));

        let dir = std::env::temp_dir().join(format!("audiora-microutes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut m = MicRoutes::default();
        m.map.insert("hinekst".into(), Some("mic".into()));
        m.map.insert("spotify".into(), None);
        m.save(&dir).unwrap();
        let back = MicRoutes::load(&dir);
        assert_eq!(back.map, m.map);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_headsets_telephone_profile_is_never_the_master() {
        // Windows made the hands-free side the default while a call app opened the headset's mic
        let devs = [
            dev("Headset (JBL Quantum 360 Hands-Free)", Flow::Render, "hf", true),
            dev("Headphones (JBL Quantum 360)", Flow::Render, "jbl", false),
            dev("5 - LG ULTRAGEAR (AMD High Definition Audio Device)", Flow::Render, "lg", false),
        ];
        let mut hf = devs[0].clone();
        hf.sample_rate = 16_000;
        let devs = [hf, devs[1].clone(), devs[2].clone()];
        assert_eq!(resolve(&Config::default(), &devs, &[]).master_out.as_deref(), Some("jbl"));
    }

    #[test]
    fn devices_owned_by_a_running_mixer_are_left_alone() {
        let devs = [
            dev("Speakers", Flow::Render, "s", true),
            dev("SteelSeries Sonar - Aux", Flow::Render, "sonar", false),
            dev("Voicemeeter In 1", Flow::Render, "vm", false),
        ];
        let running = vec!["steelseriessonar".to_string(), "voicemeeter8".to_string()];
        let r = resolve(&Config::default(), &devs, &running);
        assert!(r.devices.iter().all(Option::is_none));
        let r = resolve(&Config::default(), &devs, &[]);
        assert!(r.devices.iter().any(Option::is_some));
    }

    #[test]
    fn a_channel_on_the_speakers_is_blocked_instead_of_looping() {
        let devs = [dev("Speakers (Sonos)", Flow::Render, "sonos", true), dev("Headphones", Flow::Render, "hp", false)];
        // the user picked the speaker for Media and the master is automatic: master moves elsewhere
        let mut cfg = Config::default();
        cfg.devices[2] = Some("sonos".into());
        let r = resolve(&cfg, &devs, &[]);
        assert_eq!(r.master_out.as_deref(), Some("hp"));
        assert_eq!(r.devices[2].as_deref(), Some("sonos"));
        // the speaker is the only output: the channel is switched off and says why
        let devs = [dev("Speakers (Sonos)", Flow::Render, "sonos", true)];
        let r = resolve(&cfg, &devs, &[]);
        assert!(r.master_out.is_none() || r.devices[2].is_none());
        let mut r = Resolved { master_out: Some("sonos".into()), ..Default::default() };
        r.devices[2] = Some("sonos".into());
        r.enforce_master();
        assert!(r.devices[2].is_none() && r.blocked[2].is_some());
    }

    #[test]
    fn parking_prefers_an_unused_digital_output_and_never_the_speakers() {
        let devs = [
            dev("Speakers (Sonos Roam)", Flow::Render, "sonos", true),
            dev("1 - PHL 243V7 (AMD High Definition Audio Device)", Flow::Render, "hdmi", false),
            dev("Realtek Digital Output (Realtek(R) Audio)", Flow::Render, "spdif", false),
        ];
        let r = resolve(&Config::default(), &devs, &[]);
        assert_eq!(r.master_out.as_deref(), Some("sonos"));
        assert_eq!(r.parking.as_deref(), Some("spdif"));
        assert!(r.parking_auto);
        let only_speakers = [dev("Speakers", Flow::Render, "spk", true)];
        assert!(resolve(&Config::default(), &only_speakers, &[]).parking.is_none());
    }

    #[test]
    fn explicit_choice_beats_auto_and_must_exist() {
        let devs = [dev("Speakers", Flow::Render, "s", true), dev("CABLE Input", Flow::Render, "c1", false)];
        let mut cfg = Config::default();
        cfg.devices[2] = Some("c1".into());
        cfg.devices[0] = Some("gone".into());
        let r = resolve(&cfg, &devs, &[]);
        assert_eq!(r.devices[2].as_deref(), Some("c1"));
        assert!(!r.auto[2]);
        assert_ne!(r.devices[0].as_deref(), Some("gone"));
    }

    #[test]
    fn config_roundtrips_through_json() {
        let dir = std::env::temp_dir().join(format!("audiora-chan-{}", std::process::id()));
        let mut c = Config { master_out: Some("m".into()), ..Default::default() };
        c.devices[3] = Some("aux".into());
        c.save(&dir).unwrap();
        assert_eq!(Config::load(&dir), c);
        fs::remove_dir_all(dir).ok();
    }
}
