//! `--list-devices [--levels MS]` and `--watch-levels`: the device enumeration
//! and level metering half of the recorder, the PulseAudio counterpart of the
//! Windows recorder's DeviceLister / LevelWatcher.
//!
//! Device mapping: a Windows capture endpoint is a PulseAudio *source* that is
//! not a monitor; a Windows render endpoint is a *sink*. PC audio is captured
//! from the sink's monitor source, so render levels are measured on the monitor
//! (there is no server-side meter API in PulseAudio).

use libpulse_binding::callbacks::ListResult;
use libpulse_binding::context::{Context, FlagSet as ContextFlagSet, State};
use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};
use libpulse_binding::stream::Stream;
use serde_json::json;
use std::cell::RefCell;
use std::rc::Rc;

pub struct Dev {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub muted: Option<bool>,
    pub volume: Option<f64>,
    pub channels: Option<u8>,
    pub sample_rate: Option<u32>,
    /// sources only: true when this is a monitor source
    pub is_monitor: bool,
    /// sinks only: the monitor source name
    pub monitor_source: Option<String>,
}

pub struct Inventory {
    pub capture: Vec<Dev>,
    pub render: Vec<Dev>,
    pub default_source: Option<String>,
    pub default_sink: Option<String>,
    /// every source name, monitors included (a system spec may name a monitor directly)
    pub all_source_names: Vec<String>,
}

pub fn connect() -> Result<(Mainloop, Context), String> {
    let mainloop = Mainloop::new().ok_or("cannot start the pulse mainloop".to_string())?;
    let mut context = Context::new(&mainloop, "mn-recorder").ok_or("cannot create the pulse context")?;
    context
        .connect(None, ContextFlagSet::NOFLAGS, None)
        .map_err(|e| format!("cannot connect to the pulse server: {e}"))?;
    Ok((mainloop, context))
}

pub fn wait_ready(mainloop: &mut Mainloop, context: &Context) -> Result<(), String> {
    for _ in 0..300 {
        if let IterateResult::Err(_) = mainloop.iterate(true) {
            return Err("pulse mainloop failed".to_string());
        }
        match context.get_state() {
            State::Ready => return Ok(()),
            State::Failed | State::Terminated => return Err("cannot reach the pulse server".to_string()),
            _ => {}
        }
    }
    Err("timed out reaching the pulse server".to_string())
}

/// Enumerate all sources and sinks plus the server defaults.
pub fn enumerate() -> Result<Inventory, String> {
    let (mut mainloop, context) = connect()?;
    wait_ready(&mut mainloop, &context)?;
    let inspect = context.introspect();

    let defaults = Rc::new(RefCell::new((None::<String>, None::<String>)));
    let sources: Rc<RefCell<Vec<Dev>>> = Rc::new(RefCell::new(Vec::new()));
    let sinks: Rc<RefCell<Vec<Dev>>> = Rc::new(RefCell::new(Vec::new()));
    let pending = Rc::new(RefCell::new(3u32));

    {
        let d = defaults.clone();
        let p = pending.clone();
        inspect.get_server_info(move |info| {
            *d.borrow_mut() = (
                info.default_sink_name.as_deref().map(|s| s.to_string()),
                info.default_source_name.as_deref().map(|s| s.to_string()),
            );
            *p.borrow_mut() -= 1;
        });
    }
    {
        let list = sources.clone();
        let p = pending.clone();
        inspect.get_source_info_list(move |res| {
            if let ListResult::Item(info) = res {
                let vol = info.volume.avg();
                list.borrow_mut().push(Dev {
                    id: info.name.as_deref().unwrap_or("").to_string(),
                    name: info.description.as_deref().unwrap_or(info.name.as_deref().unwrap_or("")).to_string(),
                    is_default: false,
                    muted: Some(info.mute),
                    volume: Some(vol.0 as f64 / 65536.0),
                    channels: Some(info.sample_spec.channels),
                    sample_rate: Some(info.sample_spec.rate),
                    is_monitor: info.monitor_of_sink.is_some(),
                    monitor_source: None,
                });
            } else {
                *p.borrow_mut() -= 1;
            }
        });
    }
    {
        let list = sinks.clone();
        let p = pending.clone();
        inspect.get_sink_info_list(move |res| {
            if let ListResult::Item(info) = res {
                let vol = info.volume.avg();
                list.borrow_mut().push(Dev {
                    id: info.name.as_deref().unwrap_or("").to_string(),
                    name: info.description.as_deref().unwrap_or(info.name.as_deref().unwrap_or("")).to_string(),
                    is_default: false,
                    muted: Some(info.mute),
                    volume: Some(vol.0 as f64 / 65536.0),
                    channels: Some(info.sample_spec.channels),
                    sample_rate: Some(info.sample_spec.rate),
                    is_monitor: false,
                    monitor_source: info.monitor_source_name.as_deref().map(|s| s.to_string()),
                });
            } else {
                *p.borrow_mut() -= 1;
            }
        });
    }

    for _ in 0..500 {
        if *pending.borrow() == 0 {
            break;
        }
        if let IterateResult::Err(_) = mainloop.iterate(true) {
            return Err("pulse mainloop failed".to_string());
        }
    }

    let (default_sink, default_source) = defaults.borrow().clone();
    let mut capture: Vec<Dev> = sources.borrow().iter().filter(|d| !d.is_monitor).map(clone_dev).collect();
    let mut render: Vec<Dev> = sinks.borrow().iter().map(clone_dev).collect();
    for d in capture.iter_mut() {
        d.is_default = Some(d.id.clone()) == default_source;
    }
    for d in render.iter_mut() {
        d.is_default = Some(d.id.clone()) == default_sink;
    }
    let all_source_names = sources.borrow().iter().map(|d| d.id.clone()).collect();
    Ok(Inventory { capture, render, default_source, default_sink, all_source_names })
}

fn clone_dev(d: &Dev) -> Dev {
    Dev {
        id: d.id.clone(),
        name: d.name.clone(),
        is_default: d.is_default,
        muted: d.muted,
        volume: d.volume,
        channels: d.channels,
        sample_rate: d.sample_rate,
        is_monitor: d.is_monitor,
        monitor_source: d.monitor_source.clone(),
    }
}

fn dev_json(d: &Dev, peak: Option<f64>, peak_source: Option<&str>, peak_bytes: Option<i64>) -> serde_json::Value {
    let mut v = json!({
        "id": d.id,
        "name": d.name,
        "state": "active",
        "isDefault": d.is_default,
        "isDefaultCommunications": false,
        "muted": d.muted,
        "volume": d.volume,
        "channels": d.channels,
        "sampleRate": d.sample_rate,
    });
    if peak.is_some() || peak_bytes.is_some() {
        v["peak"] = json!(peak);
        v["peakSource"] = json!(peak_source);
        v["peakBytes"] = json!(peak_bytes);
    }
    v
}

/// Peak measurement: open every asked-for source at once on one mainloop,
/// collect for `ms` milliseconds, report per source. Returns name -> (peak, bytes).
pub fn measure_peaks(sources: &[String], ms: u32) -> Vec<(String, (f64, i64))> {
    let initial: Vec<(String, (f64, i64))> = sources.iter().map(|s| (s.clone(), (0.0, 0i64))).collect();
    let out: Rc<RefCell<Vec<(String, (f64, i64))>>> = Rc::new(RefCell::new(initial.clone()));
    if sources.is_empty() {
        return Vec::new();
    }
    let Ok((mut mainloop, mut context)) = connect() else { return initial };
    if wait_ready(&mut mainloop, &context).is_err() {
        return initial;
    }
    let spec = crate::capture::spec();
    let mut streams = Vec::new();
    for (i, src) in sources.iter().enumerate() {
        let Some(stream) = Stream::new(&mut context, "level probe", &spec, None) else { continue };
        let rc = Rc::new(RefCell::new(stream));
        {
            let weak = Rc::downgrade(&rc);
            let out2 = out.clone();
            rc.borrow_mut().set_read_callback(Some(Box::new(move |_n| {
                let Some(s) = weak.upgrade() else { return };
                let mut b = s.borrow_mut();
                let copied = match b.peek() {
                    Ok(libpulse_binding::stream::PeekResult::Data(slice)) => {
                        let mut peak = 0.0f64;
                        for c in slice.chunks_exact(2) {
                            let v = (i16::from_le_bytes([c[0], c[1]]) as f64 / 32768.0).abs();
                            peak = peak.max(v);
                        }
                        let bytes = slice.len() as i64;
                        let _ = b.discard();
                        Some((peak, bytes))
                    }
                    _ => {
                        let _ = b.discard();
                        None
                    }
                };
                drop(b);
                if let Some((peak, bytes)) = copied {
                    let mut o = out2.borrow_mut();
                    let e = &mut o[i];
                    e.1 .0 = e.1 .0.max(peak);
                    e.1 .1 += bytes;
                }
            })));
        }
        let frag = (crate::timeline::SAMPLE_RATE / 25) * 2;
        let attrs = libpulse_binding::def::BufferAttr {
            maxlength: frag * 10,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: frag,
        };
        if rc
            .borrow_mut()
            .connect_record(Some(src.as_str()), Some(&attrs), libpulse_binding::stream::FlagSet::NOFLAGS)
            .is_ok()
        {
            streams.push(rc);
        }
    }

    let rounds = ms / 10 + 1;
    for _ in 0..rounds {
        if let IterateResult::Err(_) = mainloop.iterate(false) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    drop(streams);
    let result = out.borrow().clone();
    result
}

/// `--list-devices [--levels MS]`: one JSON line for the whole inventory.
pub fn list_devices_json(levels_ms: Option<u32>) -> Result<String, String> {
    let inv = enumerate()?;

    // measure: capture = each real source; render = each sink's monitor
    let mut cap_peaks: Vec<(String, (f64, i64))> = Vec::new();
    let mut mon_peaks: Vec<(String, (f64, i64))> = Vec::new();
    if let Some(ms) = levels_ms {
        let sources: Vec<String> = inv.capture.iter().map(|d| d.id.clone()).collect();
        let monitors: Vec<String> = inv.render.iter().filter_map(|d| d.monitor_source.clone()).collect();
        let mut all: Vec<String> = sources.clone();
        all.extend(monitors.clone());
        let measured = measure_peaks(&all, ms);
        cap_peaks = measured.iter().filter(|(n, _)| sources.contains(n)).cloned().collect();
        mon_peaks = measured.iter().filter(|(n, _)| monitors.contains(n)).cloned().collect();
    }

    let peak_of = |name: &str, in_monitors: bool| -> (Option<f64>, Option<i64>) {
        let hay = if in_monitors { &mon_peaks } else { &cap_peaks };
        hay.iter()
            .find(|(n, _)| n == name)
            .map(|(_, (p, b))| (Some(*p), Some(*b)))
            .unwrap_or((None, None))
    };

    let capture: Vec<serde_json::Value> = inv
        .capture
        .iter()
        .map(|d| {
            let (p, b) = peak_of(&d.id, false);
            dev_json(d, p, levels_ms.map(|_| "capture"), b)
        })
        .collect();
    let render: Vec<serde_json::Value> = inv
        .render
        .iter()
        .map(|d| {
            let (p, b) = d.monitor_source.as_deref().map(|m| peak_of(m, true)).unwrap_or((None, None));
            dev_json(d, p, levels_ms.map(|_| "monitor"), if p.is_some() { b } else { None })
        })
        .collect();

    let auto_mic = inv
        .default_source
        .as_ref()
        .and_then(|id| inv.capture.iter().find(|d| &d.id == id))
        .map(|d| json!({"id": d.id, "name": d.name, "reason": "default"}));
    let auto_system = inv
        .default_sink
        .as_ref()
        .and_then(|id| inv.render.iter().find(|d| &d.id == id))
        .map(|d| json!({"id": d.id, "name": d.name, "reason": "default"}));

    let out = json!({
        "capture": capture,
        "render": render,
        "auto": {"mic": auto_mic, "system": auto_system},
        "levelsMs": levels_ms,
    });
    serde_json::to_string(&out).map_err(|e| e.to_string())
}
