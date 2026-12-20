//! `--watch-levels`: open the chosen microphone source and the chosen sink's
//! monitor once, then print one JSON line of peak levels per interval until
//! "stop" on stdin. The PulseAudio counterpart of the Windows recorder's
//! LevelWatcher. Render endpoints have no server-side meter in PulseAudio, so
//! the sink's monitor is measured (the same signal a recording would capture).

use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};
use libpulse_binding::stream::Stream;
use serde_json::json;
use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::devicelist::{connect, enumerate, wait_ready, Inventory};

pub struct WatchSide {
    /// resolved record source name (for system: the sink's monitor)
    pub source: Option<String>,
    pub id: String,
    pub name: String,
    pub reason: String,
}

/// Finds a capture source by pulse name or by description. None/@auto = the
/// server's default source.
pub fn resolve_mic(inv: &Inventory, spec: Option<&str>) -> WatchSide {
    let is_auto = spec.map(|s| s.trim().eq_ignore_ascii_case("@auto") || s.trim().is_empty()).unwrap_or(true);
    if is_auto {
        if let Some(def) = &inv.default_source {
            let name = inv
                .capture
                .iter()
                .find(|d| &d.id == def)
                .map(|d| d.name.clone())
                .unwrap_or_else(|| def.clone());
            return WatchSide { source: Some(def.clone()), id: def.clone(), name, reason: "default".into() };
        }
        return WatchSide { source: None, id: String::new(), name: String::new(), reason: "none".into() };
    }
    let spec = spec.unwrap();
    if let Some(d) = inv.capture.iter().find(|d| d.id == spec || d.name == spec) {
        return WatchSide { source: Some(d.id.clone()), id: d.id.clone(), name: d.name.clone(), reason: "requested".into() };
    }
    WatchSide { source: Some(spec.to_string()), id: spec.to_string(), name: spec.to_string(), reason: "requested".into() }
}

/// Finds the monitor source for a system-audio spec: the spec may name a sink
/// (by pulse name or description) or directly a monitor source.
/// None/@auto = the monitor of the server's default sink.
pub fn resolve_system(inv: &Inventory, spec: Option<&str>, all_sources: &[String]) -> WatchSide {
    let is_auto = spec.map(|s| s.trim().eq_ignore_ascii_case("@auto") || s.trim().is_empty()).unwrap_or(true);
    if is_auto {
        if let Some(def) = &inv.default_sink {
            if let Some(sink) = inv.render.iter().find(|d| &d.id == def) {
                return WatchSide {
                    source: sink.monitor_source.clone(),
                    id: sink.id.clone(),
                    name: sink.name.clone(),
                    reason: "default".into(),
                };
            }
        }
        return WatchSide { source: None, id: String::new(), name: String::new(), reason: "none".into() };
    }
    let spec = spec.unwrap();
    // a sink by id or description?
    if let Some(sink) = inv.render.iter().find(|d| d.id == spec || d.name == spec) {
        return WatchSide {
            source: sink.monitor_source.clone(),
            id: sink.id.clone(),
            name: sink.name.clone(),
            reason: "requested".into(),
        };
    }
    // already a monitor source name?
    if all_sources.iter().any(|s| s == spec) {
        return WatchSide { source: Some(spec.to_string()), id: spec.to_string(), name: spec.to_string(), reason: "requested".into() };
    }
    WatchSide { source: Some(spec.to_string()), id: spec.to_string(), name: spec.to_string(), reason: "requested".into() }
}

struct SideState {
    peak: f64,
    bytes: i64,
    broken: bool,
    stream: Option<Rc<RefCell<Stream>>>,
}

fn open_side(
    context: &mut libpulse_binding::context::Context,
    source: &str,
    state: Rc<RefCell<SideState>>,
) -> Option<Rc<RefCell<Stream>>> {
    let spec = crate::capture::spec();
    let stream = Stream::new(context, "level watch", &spec, None)?;
    let rc = Rc::new(RefCell::new(stream));
    {
        let weak = Rc::downgrade(&rc);
        let st = state.clone();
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
                let mut s2 = st.borrow_mut();
                s2.peak = s2.peak.max(peak);
                s2.bytes += bytes;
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
    rc.borrow_mut()
        .connect_record(Some(source), Some(&attrs), libpulse_binding::stream::FlagSet::NOFLAGS)
        .ok()?;
    Some(rc)
}

/// Runs `--watch-levels` until stdin says stop. Returns the process exit code.
pub fn watch_levels(mic_spec: Option<&str>, sys_spec: Option<&str>, interval_ms: u64, stop: Arc<AtomicBool>) -> i32 {
    let inv = match enumerate() {
        Ok(i) => i,
        Err(e) => {
            println!("{}", json!({"type": "error", "message": e}));
            return 1;
        }
    };
    let mic = resolve_mic(&inv, mic_spec);
    let sys = resolve_system(&inv, sys_spec, &inv.all_source_names);

    let mut issues: Vec<serde_json::Value> = Vec::new();
    if mic.source.is_none() {
        issues.push(json!({"stream": "mic", "code": "no-device", "message": "マイクが見つかりません"}));
    }
    if sys.source.is_none() {
        issues.push(json!({"stream": "system", "code": "no-device", "message": "出力のモニターが見つかりません"}));
    }

    let first = json!({
        "type": "watching",
        "mic": if mic.source.is_some() { json!({"id": mic.id, "name": mic.name}) } else { json!(null) },
        "system": if sys.source.is_some() { json!({"id": sys.id, "name": sys.name}) } else { json!(null) },
        "issues": issues,
    });
    println!("{first}");
    let _ = std::io::stdout().flush();

    let Ok((mut mainloop, mut context)) = connect() else {
        println!("{}", json!({"type": "error", "message": "cannot reach the pulse server"}));
        return 1;
    };
    if wait_ready(&mut mainloop, &context).is_err() {
        println!("{}", json!({"type": "error", "message": "cannot reach the pulse server"}));
        return 1;
    }

    let mic_state = Rc::new(RefCell::new(SideState { peak: 0.0, bytes: 0, broken: false, stream: None }));
    let sys_state = Rc::new(RefCell::new(SideState { peak: 0.0, bytes: 0, broken: false, stream: None }));

    if let Some(src) = &mic.source {
        mic_state.borrow_mut().stream = open_side(&mut context, src, mic_state.clone());
    }
    if let Some(src) = &sys.source {
        sys_state.borrow_mut().stream = open_side(&mut context, src, sys_state.clone());
    }

    let mut last = std::time::Instant::now();
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if let IterateResult::Err(_) = mainloop.iterate(false) {
            break;
        }
        // broken streams: drop and retry on the next round (cheap: the open
        // fails fast when the device is gone)
        for (state, side) in [(&mic_state, &mic), (&sys_state, &sys)] {
            let broken = {
                let s = state.borrow();
                match &s.stream {
                    Some(rc) => matches!(
                        rc.borrow().get_state(),
                        libpulse_binding::stream::State::Failed | libpulse_binding::stream::State::Terminated
                    ),
                    None => side.source.is_some(),
                }
            };
            if broken {
                if let Some(src) = &side.source {
                    state.borrow_mut().stream = open_side(&mut context, src, state.clone());
                }
            }
        }
        if last.elapsed().as_millis() as u64 >= interval_ms {
            last = std::time::Instant::now();
            let emit_side = |state: &Rc<RefCell<SideState>>, side: &WatchSide| -> serde_json::Value {
                if side.source.is_none() {
                    return json!(null);
                }
                let mut s = state.borrow_mut();
                let peak = s.peak;
                let bytes = s.bytes;
                s.peak = 0.0;
                s.bytes = 0;
                json!({
                    "id": side.id,
                    "name": side.name,
                    "peak": peak,
                    "muted": null,
                    "receiving": bytes > 0,
                })
            };
            let line = json!({
                "type": "levels",
                "mic": emit_side(&mic_state, &mic),
                "system": emit_side(&sys_state, &sys),
            });
            println!("{line}");
            let _ = std::io::stdout().flush();
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devicelist::{Dev, Inventory};

    fn inv() -> Inventory {
        let mic = Dev {
            id: "alsa_input.usb-mic.mono".into(),
            name: "USB Microphone".into(),
            is_default: true,
            muted: Some(false),
            volume: Some(1.0),
            channels: Some(1),
            sample_rate: Some(48000),
            is_monitor: false,
            monitor_source: None,
        };
        let sink = Dev {
            id: "alsa_output.pci-speaker".into(),
            name: "Built-in Audio".into(),
            is_default: true,
            muted: Some(false),
            volume: Some(1.0),
            channels: Some(2),
            sample_rate: Some(48000),
            is_monitor: false,
            monitor_source: Some("alsa_output.pci-speaker.monitor".into()),
        };
        Inventory {
            capture: vec![mic],
            render: vec![sink],
            default_source: Some("alsa_input.usb-mic.mono".into()),
            default_sink: Some("alsa_output.pci-speaker".into()),
            all_source_names: vec!["alsa_input.usb-mic.mono".into(), "alsa_output.pci-speaker.monitor".into()],
        }
    }

    #[test]
    fn auto_mic_is_the_default_source() {
        let r = resolve_mic(&inv(), None);
        assert_eq!(r.source.as_deref(), Some("alsa_input.usb-mic.mono"));
        assert_eq!(r.name, "USB Microphone");
    }

    #[test]
    fn mic_spec_accepts_the_pulse_name_or_the_description() {
        let i = inv();
        assert_eq!(resolve_mic(&i, Some("alsa_input.usb-mic.mono")).source.as_deref(), Some("alsa_input.usb-mic.mono"));
        assert_eq!(resolve_mic(&i, Some("USB Microphone")).source.as_deref(), Some("alsa_input.usb-mic.mono"));
    }

    #[test]
    fn system_spec_naming_a_sink_resolves_to_its_monitor() {
        let i = inv();
        let by_id = resolve_system(&i, Some("alsa_output.pci-speaker"), &i.all_source_names);
        assert_eq!(by_id.source.as_deref(), Some("alsa_output.pci-speaker.monitor"));
        let by_name = resolve_system(&i, Some("Built-in Audio"), &i.all_source_names);
        assert_eq!(by_name.source.as_deref(), Some("alsa_output.pci-speaker.monitor"));
    }

    #[test]
    fn system_auto_is_the_default_sink_monitor() {
        let i = inv();
        let r = resolve_system(&i, None, &i.all_source_names);
        assert_eq!(r.source.as_deref(), Some("alsa_output.pci-speaker.monitor"));
        assert_eq!(r.name, "Built-in Audio");
    }

    #[test]
    fn monitor_source_given_directly_is_accepted() {
        let i = inv();
        let r = resolve_system(&i, Some("alsa_output.pci-speaker.monitor"), &i.all_source_names);
        assert_eq!(r.source.as_deref(), Some("alsa_output.pci-speaker.monitor"));
    }
}
