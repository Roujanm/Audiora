//! `audiora-svc` — Audiora engine. Runs the live graph and the control API.
//!
//! ```text
//! audiora-svc [--in ID]... [--no-input] [--out ID]... [--tone HZ] [--low-latency | --exclusive]
//!             [--port N] [--ws-port N] [--allow-origin URL]... [--rec-dir DIR]
//!             [--data-dir DIR] [--fresh] [--sim-r] [--secs S]
//! ```
//!
//! `--in` / `--out` can be repeated: every input becomes a mixer strip, every
//! output a bus; the first output is the master device that clocks the mixer.

mod analysis;
mod api;
mod channels;
mod cpresets;
mod engine;
mod presets;
mod rec;
mod server;
mod studio;

use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use api::Api;
use engine::{Engine, EngineConfig, InputSpec, NodeInfo};
use channels::{Channels, APP_CHANNELS, CHANNELS};
use presets::PresetStore;
use serde_json::{json, Value};

fn arg<T: std::str::FromStr>(args: &[String], name: &str) -> Option<T> {
    args.windows(2).find(|w| w[0] == name).and_then(|w| w[1].parse().ok())
}

fn args_all(args: &[String], name: &str) -> Vec<String> {
    args.windows(2).filter(|w| w[0] == name).map(|w| w[1].clone()).collect()
}

fn config_from_args(args: &[String]) -> EngineConfig {
    let ins = args_all(args, "--in");
    let inputs = if args.iter().any(|a| a == "--no-input") {
        vec![]
    } else if ins.is_empty() {
        vec![InputSpec::capture(None)]
    } else {
        ins.into_iter().map(|d| InputSpec::capture(Some(d))).collect()
    };
    let outs = args_all(args, "--out");
    EngineConfig {
        inputs,
        outputs: if outs.is_empty() { vec![None] } else { outs.into_iter().map(Some).collect() },
        tone_hz: arg(args, "--tone"),
        rec_dir: arg::<std::path::PathBuf>(args, "--rec-dir"),
        tolerant_inputs: false,
        mic_strip: None,
        master_fallback: None,
        mode: if args.iter().any(|a| a == "--exclusive") {
            audiora_hal::Mode::Exclusive
        } else if args.iter().any(|a| a == "--low-latency") {
            audiora_hal::Mode::LowLatency
        } else {
            audiora_hal::Mode::Shared
        },
    }
}

/// Channel layout: four application mixes tapped from virtual outputs, then the microphone.
fn channel_config(args: &[String], data_dir: &std::path::Path) -> (EngineConfig, channels::Resolved) {
    let devs = audiora_hal::list_devices().unwrap_or_default();
    let running = audiora_hal::running_process_names();
    let saved = channels::Config::load(data_dir);
    let mut resolved = channels::resolve(&saved, &devs, &running);
    let forced_out = args_all(args, "--out").into_iter().next();
    if let Some(out) = &forced_out {
        resolved.master_out = Some(out.clone());
        resolved.enforce_master();
    }
    let mut inputs: Vec<InputSpec> = (0..APP_CHANNELS)
        .map(|i| InputSpec {
            device: resolved.devices[i].clone(),
            loopback: true,
            silent: resolved.devices[i].is_none(),
            name: Some(CHANNELS[i].1.to_string()),
            channel: Some(CHANNELS[i].0),
            note: resolved.blocked[i].clone(),
            raw: false,
        })
        .collect();
    inputs.push(InputSpec {
        device: resolved.mic_in.clone(),
        loopback: false,
        silent: resolved.mic_in.is_none() || args.iter().any(|a| a == "--no-mic"),
        name: Some("Mic".into()),
        channel: Some("mic"),
        note: None,
        raw: saved.mic_raw,
    });
    let mut outputs = vec![resolved.master_out.clone()];
    if let Some(m) = &resolved.mic_out {
        outputs.push(Some(m.clone()));
    }
    let cfg = EngineConfig {
        inputs,
        outputs,
        tone_hz: arg(args, "--tone"),
        rec_dir: arg::<std::path::PathBuf>(args, "--rec-dir"),
        tolerant_inputs: true,
        mic_strip: Some(channels::MIC),
        // if the speakers vanish, play on whatever the automatic choice is now (never a channel's device)
        master_fallback: forced_out.is_none().then(|| {
            let dir = data_dir.to_owned();
            std::sync::Arc::new(move || {
                let devs = audiora_hal::list_devices().unwrap_or_default();
                channels::resolve(&channels::Config::load(&dir), &devs, &audiora_hal::running_process_names()).master_out
            }) as engine::MasterFallback
        }),
        mode: if args.iter().any(|a| a == "--exclusive") {
            audiora_hal::Mode::Exclusive
        } else if args.iter().any(|a| a == "--low-latency") {
            audiora_hal::Mode::LowLatency
        } else {
            audiora_hal::Mode::Shared
        },
    };
    (cfg, resolved)
}

fn node_json(index: usize, n: &NodeInfo) -> Value {
    json!({
        "index": index,
        "kind": n.kind,
        "name": n.name,
        "device_id": n.device_id,
        "sample_rate": n.format.map(|f| f.sample_rate),
        "channels": n.format.map(|f| f.channels),
        "period_frames": n.format.map(|f| f.period_frames),
        "low_latency": n.format.map(|f| f.low_latency),
        "exclusive": n.format.map(|f| f.exclusive),
        "bit_depth": n.format.map(|f| f.bit_depth),
        "channel": n.channel,
        "error": n.error,
    })
}

/// One engine per control port. Two engines on the same devices play everything twice, fight over
/// the microphone and leave one of them without a control connection, so neither mute nor any
/// other button reaches it. The lock is a file opened without sharing: Windows releases it the
/// moment the process ends, however it ends. A starting engine waits for an older one that is
/// still shutting down (it restarts itself when the output changes) instead of joining it.
fn instance_lock(port: u16) -> Option<std::fs::File> {
    let path = std::env::temp_dir().join(format!("audiora-engine-{port}.lock"));
    let deadline = Instant::now() + INSTANCE_WAIT;
    loop {
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).truncate(false).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0);
        }
        match opts.open(&path) {
            Ok(f) => return Some(f),
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                eprintln!("another Audiora engine is running on port {port} ({e}); not starting a second one");
                return None;
            }
        }
    }
}

/// Default voice focus for the microphone (dB under the learned voice level).
const MIC_FOCUS_DB: f32 = 18.0;

/// Local time for log lines.
fn stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Writes every glitch to the log as it happens, and restarts the engine when the master output
/// stopped asking for audio: a device whose driver hung (wireless dongles do) leaves the engine
/// silent without an error. A restart reopens everything; the desktop app starts it again.
fn health(stats: Arc<engine::Stats>, stop: Arc<std::sync::atomic::AtomicBool>, names: Vec<String>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut logged = stats.glitches.count();
        let mut last_callbacks = stats.callbacks.load(Ordering::Relaxed);
        let mut still = 0u32;
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(1));
            let count = stats.glitches.count();
            if count > logged {
                let new = (count - logged).min(32) as usize;
                for (t, kind, src) in stats.glitches.recent().into_iter().take(new).rev() {
                    let when = chrono::DateTime::from_timestamp(t as i64, 0).map(|d| d.with_timezone(&chrono::Local).format("%H:%M:%S").to_string()).unwrap_or_default();
                    let place = if src >= engine::SRC_OUTPUT {
                        format!("output {}", src - engine::SRC_OUTPUT)
                    } else if src >= engine::SRC_TAP {
                        format!("apps on {}", names.get((src - engine::SRC_TAP) as usize).map_or("?", |s| s.as_str()))
                    } else {
                        names.get(src as usize).map_or("?", |s| s.as_str()).to_owned()
                    };
                    println!("{} glitch {kind:?} at {place} ({when})", stamp());
                }
                logged = count;
            }
            let callbacks = stats.callbacks.load(Ordering::Relaxed);
            still = if callbacks == last_callbacks && callbacks > 0 { still + 1 } else { 0 };
            last_callbacks = callbacks;
            if still >= STALL_LIMIT_S {
                println!("{} the master output stopped for {STALL_LIMIT_S} s; restarting the engine", stamp());
                stop.store(true, Ordering::Relaxed);
            }
        }
    })
}

/// Seconds without a single output callback before the engine restarts itself.
const STALL_LIMIT_S: u32 = 6;

/// How long a starting engine waits for an older one to finish (longer than SHUTDOWN_LIMIT).
const INSTANCE_WAIT: Duration = Duration::from_secs(10);
/// A shutdown that has not finished by then is ended by force: a device driver stuck in a call
/// must never leave an engine running audio with no control connection.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(5);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let port: u16 = arg(&args, "--port").unwrap_or(7878);
    let run_for: Option<f32> = arg(&args, "--secs");
    let Some(_instance) = instance_lock(port) else {
        return ExitCode::FAILURE;
    };
    // A panic in any thread (an audio thread included) ends the whole engine at once, written to
    // the log. Left alone, the rest would keep running with that part dead: silence or a frozen
    // channel until someone restarts it. The desktop app restarts a stopped engine within a second.
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current().name().unwrap_or("unnamed").to_owned();
        eprintln!("{} PANIC in thread {thread}: {info}", stamp());
        std::process::exit(101);
    }));
    println!("{} Audiora engine {} starting (pid {})", stamp(), env!("CARGO_PKG_VERSION"), std::process::id());

    let data_dir = arg::<std::path::PathBuf>(&args, "--data-dir").unwrap_or_else(presets::default_data_dir);
    // Channel layout unless devices were spelled out for the flat per-device layout.
    let channel_mode = !args.iter().any(|a| matches!(a.as_str(), "--in" | "--no-input" | "--legacy"));
    let (cfg, resolved) = if channel_mode {
        let (c, r) = channel_config(&args, &data_dir);
        (c, Some(r))
    } else {
        (config_from_args(&args), None)
    };
    let engine = match Engine::start(cfg) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("{} engine could not start: {e}", stamp());
            return ExitCode::FAILURE;
        }
    };
    for (i, b) in engine.info.buses.iter().enumerate() {
        if let Some(f) = b.format {
            println!("bus {i} -> {} ({} Hz, {} ch, period {} frames{})", b.name, f.sample_rate, f.channels, f.period_frames, if f.exclusive { format!(", EXCLUSIVE {}-bit", f.bit_depth) } else if f.low_latency { ", low latency".to_string() } else { String::new() });
        }
    }
    for (i, s) in engine.info.strips.iter().enumerate() {
        if let Some(f) = s.format {
            println!("strip {i} <- {} ({} Hz, {} ch)", s.name, f.sample_rate, f.channels);
        } else {
            println!("strip {i} <- {}", s.name);
        }
    }

    let stop = engine.stop_flag();
    {
        let stop = stop.clone();
        let _ = ctrlc::set_handler(move || stop.store(true, Ordering::Relaxed));
    }

    let strips: Vec<Value> = engine.info.strips.iter().enumerate().map(|(i, n)| node_json(i, n)).collect();
    let buses: Vec<Value> = engine.info.buses.iter().enumerate().map(|(i, n)| node_json(i, n)).collect();
    let presets = Arc::new(PresetStore::new(&data_dir));
    let last = if channel_mode { presets::LAST_CHANNELS } else { presets::LAST };
    if channel_mode {
        // Application mixes feed the speakers; the microphone goes nowhere unless an output
        // was chosen for it (a mic sent to the headphones would echo the user's own voice).
        for strip in &engine.params.strips[..APP_CHANNELS] {
            strip.bus_mask.store(1, Ordering::Relaxed);
        }
        engine.params.strips[channels::MIC].bus_mask.store(if engine.info.buses.len() > 1 { 0b10 } else { 0 }, Ordering::Relaxed);
        // Voice focus is on for the microphone unless a session or preset says otherwise: other
        // voices in the house and the room stay out of the gate.
        engine.params.strips[channels::MIC].gate.focus_db.set(MIC_FOCUS_DB);
    }
    if !args.iter().any(|a| a == "--fresh") {
        let restored = if presets.exists(last) {
            Some(presets.load(last, &engine.params))
        } else if channel_mode && presets.exists(presets::LEGACY_CHANNELS) {
            // first start after the Music channel arrived: carry the old session over
            Some(presets.load_mapped(presets::LEGACY_CHANNELS, &engine.params, presets::legacy_channel_path))
        } else {
            None
        };
        match restored {
            Some(Ok((applied, skipped))) => println!("restored last session ({applied} settings, {skipped} skipped)"),
            Some(Err(e)) => eprintln!("could not restore last session: {e}"),
            None => {}
        }
    }
    // The processed microphone always reaches its output (Audiora Mic Feed or a cable) when there is
    // one. A session saved while there was none would otherwise keep it switched off; only the
    // "hear yourself" bit belongs to the session.
    if channel_mode && engine.info.buses.len() > 1 {
        engine.params.strips[channels::MIC].bus_mask.fetch_or(0b10, Ordering::Relaxed);
    }

    let channel_state = resolved.map(|r| {
        let online: [Option<String>; APP_CHANNELS] =
            std::array::from_fn(|i| engine.info.strips[i].format.and_then(|_| engine.info.strips[i].device_id.clone()));
        let errors = engine.info.strips[..CHANNELS.len()].iter().map(|s| s.error.clone()).collect();
        Arc::new(Channels::new(&data_dir, engine.params.clone(), r, online, errors, Some(engine.tapper.clone())))
    });
    let watcher = channel_state.as_ref().map(|c| c.watch(stop.clone()));

    // Autosave: every change is on disk within two seconds, so a crash, a forced close or an update
    // never loses settings (the clean-exit save below is just the final word).
    let autosave = {
        let (presets, params, stop) = (presets.clone(), engine.params.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut saved = params.settings();
            while !stop.load(Ordering::Relaxed) {
                for _ in 0..20 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                let now = params.settings();
                if now != saved {
                    match presets.save(last, &params) {
                        Ok(_) => saved = now,
                        Err(e) => eprintln!("autosave failed: {e}"),
                    }
                }
            }
        })
    };

    // The Mic channel's mute is Windows' mute of the microphone. HiNekst, Chrome and every other
    // program read the microphone directly, so a mute inside Audiora alone would not silence them.
    // Audiora only ever changes it when its own button changes (or starts muted): a microphone the
    // user muted in Windows stays muted.
    let mic_mute = channel_mode.then(|| engine.info.strips[channels::MIC].device_id.clone()).flatten().map(|id| {
        let (params, stop) = (engine.params.clone(), stop.clone());
        std::thread::spawn(move || {
            let strip = &params.strips[channels::MIC];
            let mut applied = strip.mute.load(Ordering::Relaxed);
            if applied {
                let _ = audiora_hal::set_endpoint_mute(&id, true);
            }
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(80));
                let want = strip.mute.load(Ordering::Relaxed);
                if want != applied {
                    if let Err(e) = audiora_hal::set_endpoint_mute(&id, want) {
                        eprintln!("could not {} the microphone in Windows: {e}", if want { "mute" } else { "unmute" });
                    }
                    applied = want;
                }
            }
        })
    });

    // The output follows what is plugged in. Automatic: plug in headphones (Windows makes them the
    // default output) and the engine moves onto them. Chosen in Setup: if that device was missing
    // when the engine started (a wireless headset asleep or switched off), the engine played on
    // another output; when the chosen one comes back it moves onto it, and if it disappears it
    // moves to another output instead of going silent. It restarts itself for that; the desktop
    // app starts it again within a second. Not when --out was given.
    let follow = (channel_mode && !args.iter().any(|a| a == "--out")).then(|| {
        let (stop, dir, current) = (stop.clone(), data_dir.clone(), engine.info.buses[0].device_id.clone());
        std::thread::spawn(move || {
            let mut seen = 0;
            while !stop.load(Ordering::Relaxed) {
                for _ in 0..20 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                let cfg = channels::Config::load(&dir);
                let devs = audiora_hal::list_devices().unwrap_or_default();
                let resolved = channels::resolve(&cfg, &devs, &audiora_hal::running_process_names());
                // Windows makes a newly installed output the default (VB-Audio's cable, Audiora's own
                // driver). As the default, every program would play into the microphone cable:
                // nobody hears it here and everyone in the call does. Put the default back on the
                // output Audiora plays to.
                if let (Some(default), Some(master)) = (devs.iter().find(|d| d.flow == audiora_hal::Flow::Render && d.is_default), current.as_deref()) {
                    // and when you chose your speakers in Audiora, Windows' default follows them: after a
                    // wireless headset drops out Windows moves the default elsewhere and leaves it
                    // there, so every program not in a channel would play on the wrong device
                    let chosen = cfg.master_out.as_deref() == Some(master) && devs.iter().any(|d| d.id == master);
                    if default.id != master && (chosen || channels::feeds_microphone(&default.name, resolved.mic_out.as_deref(), &devs)) {
                        match audiora_hal::set_default_device(master) {
                            Ok(()) => println!("{} Windows made {} the default output; put it back on the speakers Audiora plays to", stamp(), default.name),
                            Err(e) => eprintln!("{} could not restore the default output: {e}", stamp()),
                        }
                    }
                }
                let pick = resolved.master_out;
                // A master that is merely gone for now (a wireless headset dropping out) is handled
                // inside the engine: it plays on the fallback and returns by itself, without a
                // restart. Only a change while the current output is still there restarts.
                let present = current.as_ref().is_some_and(|c| devs.iter().any(|d| &d.id == c));
                // two readings in a row: Windows settles the default a moment after a device arrives
                seen = if present && pick.is_some() && pick != current { seen + 1 } else { 0 };
                if seen >= 2 {
                    println!("{} output changed to {}; restarting onto it", stamp(), pick.unwrap_or_default());
                    stop.store(true, Ordering::Relaxed);
                }
            }
        })
    });

    let _health = health(engine.stats.clone(), stop.clone(), engine.info.strips.iter().map(|s| s.name.clone()).collect());

    let sim_r = args.iter().any(|a| a == "--sim-r") || (channel_mode && channels::Config::load(&data_dir).sim_r);
    let studio = Arc::new(studio::Studio::new(studio::default_root(), engine.rec.clone(), engine.playback.clone()));
    let api = Arc::new(Api {
        mic_test: Some(engine.mic_test.clone()),
        studio: Some(studio.clone()),
        channels: channel_state.clone(),
        params: engine.params.clone(),
        stats: engine.stats.clone(),
        rec: engine.rec.clone(),
        analysis: engine.analysis.clone(),
        presets: presets.clone(),
        stop: stop.clone(),
        data_dir: data_dir.clone(),
        hw: sim_r.then(|| {
            println!("R Interface SIMULATOR enabled (no real hardware is being controlled)");
            std::sync::Mutex::new(Box::new(audiora_device::SimulatedR::new()) as Box<dyn audiora_device::HardwareInterface>)
        }),
        info: json!({
            "api": api::API_VERSION,
            "channel_mode": channel_mode,
            "recordings_dir": engine.rec.dir().display().to_string(),
            "rec_sources": engine.rec.layout().list(),
            "strips": strips,
            "buses": buses,
            "hardware": sim_r,
        }),
    });

    if let Some(secs) = run_for {
        let stop = stop.clone();
        let deadline = Instant::now() + Duration::from_secs_f32(secs);
        std::thread::spawn(move || {
            while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
            stop.store(true, Ordering::Relaxed);
        });
    }

    let ws_port: u16 = arg(&args, "--ws-port").unwrap_or(7879);
    let mut origins: Vec<String> = server::DEFAULT_ORIGINS.iter().map(|s| s.to_string()).collect();
    origins.extend(args_all(&args, "--allow-origin"));
    {
        let (api, stop) = (api.clone(), stop.clone());
        std::thread::spawn(move || {
            if let Err(e) = server::serve_ws(api, ws_port, origins, stop) {
                eprintln!("websocket server error: {e}");
            }
        });
    }
    println!("control API: tcp 127.0.0.1:{port} (JSON lines), websocket 127.0.0.1:{ws_port}");
    let result = server::serve(api.clone(), port, stop.clone());
    // the control port is closed from here on: whatever hangs below, the process ends in time
    stop.store(true, Ordering::Relaxed);
    std::thread::spawn(|| {
        std::thread::sleep(SHUTDOWN_LIMIT);
        eprintln!("shutdown did not finish within {} s; ending the engine", SHUTDOWN_LIMIT.as_secs());
        std::process::exit(1);
    });
    // settings first, before anything that talks to devices
    if let Err(e) = presets.save(last, &engine.params) {
        eprintln!("could not save session: {e}");
    }
    if let Some(c) = &channel_state {
        c.release_all();
    }
    if let Some(w) = watcher {
        let _ = w.join();
    }
    let _ = autosave.join();
    if let Some(m) = mic_mute {
        let _ = m.join();
    }
    if let Some(f) = follow {
        let _ = f.join();
    }
    // finish a Studio take before the engine closes its recorder
    let _ = studio.stop();
    match presets.save(last, &engine.params) {
        Ok(n) => println!("{} session saved ({n} settings), engine stopped", stamp()),
        Err(e) => eprintln!("could not save session: {e}"),
    }

    let s = &engine.stats;
    println!(
        "callbacks {} | underruns {} | drift drops {} | capture drops {} | device errors {}",
        s.callbacks.load(Ordering::Relaxed),
        s.underruns.load(Ordering::Relaxed),
        s.drift_drops.load(Ordering::Relaxed),
        s.capture_drops.load(Ordering::Relaxed),
        s.device_errors.load(Ordering::Relaxed)
    );
    engine.stop();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("server error: {e}");
            ExitCode::FAILURE
        }
    }
}
