//! Capture setup: resolve which PulseAudio sources to record (the default
//! microphone source, and the monitor of the default sink for PC audio), and
//! one blocking capture thread per stream using the simple API. The sample
//! format is requested as 16 kHz mono s16 directly, so the server does the
//! conversion and the writer receives file-ready bytes.

use libpulse_binding::context::{Context, FlagSet as ContextFlagSet, State};
use libpulse_binding::sample::{Format, Spec};
use libpulse_binding::stream::Stream;

use crate::timeline::{Chunk, SAMPLE_RATE};

pub fn spec() -> Spec {
    Spec {
        format: Format::S16le,
        channels: 1,
        rate: SAMPLE_RATE,
    }
}

/// What the server offers, resolved once at startup.
pub struct Devices {
    pub default_sink: Option<String>,
    pub default_source: Option<String>,
    /// monitor source name of the default sink
    pub default_monitor: Option<String>,
    /// true when the default source is itself a monitor (there is no real mic)
    pub default_source_is_monitor: bool,
}

pub fn inspect_server() -> Result<Devices, String> {
    use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};

    let mut mainloop = Mainloop::new().ok_or("cannot start the pulse mainloop".to_string())?;
    let mut context = Context::new(&mainloop, "mn-recorder-probe").ok_or("cannot create the pulse context")?;
    context
        .connect(None, ContextFlagSet::NOFLAGS, None)
        .map_err(|e| format!("cannot connect to the pulse server: {e}"))?;

    // drive the loop until the context is ready
    let mut ready = false;
    for _ in 0..200 {
        if let IterateResult::Err(_) = mainloop.iterate(true) {
            return Err("pulse mainloop failed".to_string());
        }
        match context.get_state() {
            State::Ready => {
                ready = true;
                break;
            }
            State::Failed | State::Terminated => return Err("cannot reach the pulse server".to_string()),
            _ => {}
        }
    }
    if !ready {
        return Err("timed out reaching the pulse server".to_string());
    }

    let inspect = context.introspect();

    let default_pair = std::rc::Rc::new(std::cell::RefCell::new((None, None)));
    {
        let pair = default_pair.clone();
        inspect.get_server_info(move |info| {
            *pair.borrow_mut() = (
                info.default_sink_name.as_deref().map(|s| s.to_string()),
                info.default_source_name.as_deref().map(|s| s.to_string()),
            );
        });
        for _ in 0..100 {
            mainloop.iterate(true);
            if default_pair.borrow().0.is_some() || default_pair.borrow().1.is_some() {
                break;
            }
        }
    }
    let (default_sink, default_source) = default_pair.borrow().clone();

    let mut default_monitor = None;
    if let Some(sink) = &default_sink {
        let mon = std::rc::Rc::new(std::cell::RefCell::new(None::<String>));
        let mon2 = mon.clone();
        inspect.get_sink_info_by_name(sink, move |res| {
            if let libpulse_binding::callbacks::ListResult::Item(info) = res {
                *mon2.borrow_mut() = info.monitor_source_name.as_deref().map(|s| s.to_string());
            }
        });
        for _ in 0..100 {
            mainloop.iterate(true);
            if mon.borrow().is_some() {
                break;
            }
        }
        default_monitor = mon.borrow().clone();
    }

    let mut default_source_is_monitor = false;
    if let Some(source) = &default_source {
        let ismon = std::rc::Rc::new(std::cell::RefCell::new(None::<bool>));
        let ismon2 = ismon.clone();
        inspect.get_source_info_by_name(source, move |res| {
            if let libpulse_binding::callbacks::ListResult::Item(info) = res {
                *ismon2.borrow_mut() = Some(info.monitor_of_sink.is_some());
            }
        });
        for _ in 0..100 {
            mainloop.iterate(true);
            if ismon.borrow().is_some() {
                break;
            }
        }
        default_source_is_monitor = ismon.borrow().unwrap_or(false);
    }

    Ok(Devices {
        default_sink,
        default_source,
        default_monitor,
        default_source_is_monitor,
    })
}

/// One attempt at capturing: opens the stream and runs until it breaks or
/// `stop` is set. `on_running` fires once when the stream first reaches the
/// ready state (proof that the device could be opened). Returns Err(reason)
/// when the stream or the server connection failed.
fn capture_once(
    device: Option<&str>,
    stream_name: &str,
    tx: &std::sync::mpsc::SyncSender<Chunk>,
    session_t0: std::time::Instant,
    stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    log: &dyn Fn(&str),
    on_running: &dyn Fn(),
    follow_default: bool,
) -> Result<(), String> {
    use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};

    let mut mainloop = Mainloop::new().ok_or("cannot start the pulse mainloop".to_string())?;
    let mut context =
        Context::new(&mainloop, "mn-recorder").ok_or("cannot create the pulse context")?;
    context
        .connect(None, ContextFlagSet::NOFLAGS, None)
        .map_err(|e| format!("cannot connect to the pulse server: {e}"))?;
    let mut ready = false;
    for _ in 0..200 {
        if let IterateResult::Err(_) = mainloop.iterate(true) {
            return Err("pulse mainloop failed".to_string());
        }
        match context.get_state() {
            State::Ready => {
                ready = true;
                break;
            }
            State::Failed | State::Terminated => return Err("cannot reach the pulse server".to_string()),
            _ => {}
        }
    }
    if !ready {
        return Err("timed out reaching the pulse server".to_string());
    }

    // watch for device removal: the stream's device index is compared
    // against removed source/sink indices. pipewire-pulse keeps an orphaned
    // monitor stream alive feeding silence, so without this an unplugged
    // device would never be noticed.
    let removed: std::rc::Rc<std::cell::RefCell<Vec<u32>>> = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    {
        use libpulse_binding::context::subscribe::{Facility, InterestMaskSet, Operation};
        let rem = removed.clone();
        context.set_subscribe_callback(Some(Box::new(move |facility, operation, index| {
            if operation == Some(Operation::Removed)
                && matches!(facility, Some(Facility::Source) | Some(Facility::Sink))
            {
                rem.borrow_mut().push(index);
            }
        })));
        let mask = InterestMaskSet::from_bits_truncate(
            Facility::Source.to_interest_mask().bits() | Facility::Sink.to_interest_mask().bits(),
        );
        context.subscribe(mask, |_| {});
    }

    let stream = Stream::new(&mut context, stream_name, &spec(), None).ok_or("cannot create the record stream")?;
    let stream_rc = std::rc::Rc::new(std::cell::RefCell::new(stream));

    // read callback: copy what the server offers and hand it to the writer
    {
        let weak = std::rc::Rc::downgrade(&stream_rc);
        let tx2 = tx.clone();
        stream_rc.borrow_mut().set_read_callback(Some(Box::new(move |_nbytes| {
            let Some(rc) = weak.upgrade() else { return };
            let copied = {
                let mut s = rc.borrow_mut();
                match s.peek() {
                    Ok(libpulse_binding::stream::PeekResult::Data(slice)) => {
                        let v = slice.to_vec();
                        let _ = s.discard();
                        Some(v)
                    }
                    Ok(libpulse_binding::stream::PeekResult::Hole(_)) => {
                        // a hole means missing audio; the writer pads silence
                        // by itself, so just drop it
                        let _ = s.discard();
                        None
                    }
                    _ => None,
                }
            };
            if let Some(bytes) = copied {
                let chunk = Chunk {
                    bytes,
                    captured_at_ms: session_t0.elapsed().as_millis() as u64,
                };
                let _ = tx2.send(chunk);
            }
        })));
    }

    // 40 ms fragments, at most 10 fragments buffered
    let frag = (SAMPLE_RATE / 25) * 2;
    let attrs = libpulse_binding::def::BufferAttr {
        maxlength: frag * 10,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: frag,
    };
    stream_rc
        .borrow_mut()
        .connect_record(device, Some(&attrs), libpulse_binding::stream::FlagSet::NOFLAGS)
        .map_err(|e| format!("cannot connect the record stream: {e}"))?;

    let mut running_seen = false;
    loop {
        if stop.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        match stream_rc.borrow().get_state() {
            libpulse_binding::stream::State::Ready => {
                if !running_seen {
                    running_seen = true;
                    on_running();
                }
                let dev_idx = stream_rc.borrow().get_device_index();
                if let Some(idx) = dev_idx {
                    if removed.borrow().contains(&idx) {
                        log("the recording device was removed");
                        return Err("device-removed".to_string());
                    }
                }
            }
            libpulse_binding::stream::State::Failed => {
                log("record stream failed");
                return Err("stream-failed".to_string());
            }
            libpulse_binding::stream::State::Terminated => {
                return Err("stream-terminated".to_string());
            }
            _ => {}
        }
        if matches!(context.get_state(), State::Failed | State::Terminated) {
            log("the pulse server connection dropped");
            return Err("server-disconnected".to_string());
        }
        if let IterateResult::Err(_) = mainloop.iterate(false) {
            return Err("pulse mainloop failed".to_string());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Opens one record stream on `device` (None = server default) and copies
/// everything it delivers into `tx`, timestamped on the session clock.
///
/// Uses the asynchronous stream API with a small explicit fragment size.
/// pa_simple was tried first and abandoned: with no buffer attributes the
/// server (pipewire-pulse) buffers seconds of audio and delivers it in fast
/// catch-up bursts, which destroys the timing of the recording. A 40 ms
/// fragsize makes the server deliver in real time.
///
/// When the stream or the server connection breaks after a successful start
/// (device unplugged, sound server restarted), the capture is opened again
/// after a short wait, following the Windows recorder: the writer side keeps
/// padding silence in the meantime, so the file stays on the session clock.
/// `events` receives the reconnecting/reconnected JSON the host reads.
/// A stream that never opens at all is a plain startup failure instead.
/// Blocks until `stop`.
pub fn capture_loop(
    resolve: &dyn Fn() -> Option<String>,
    follow_default: bool,
    stream_name: &str,
    tx: std::sync::mpsc::SyncSender<Chunk>,
    session_t0: std::time::Instant,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    log: &dyn Fn(&str),
    stats: std::sync::Arc<crate::timeline::StreamStats>,
    events: &dyn Fn(serde_json::Value),
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    let ever_connected = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let announced = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        // resolve fresh on every attempt: an automatic choice follows the
        // server's default across reconnects, a requested device stays fixed
        let device = resolve();
        if device.is_none() {
            return Err("no device to record".to_string());
        }
        *stats.device.lock().unwrap() = device.clone().unwrap_or_else(|| "(default)".to_string());
        let device = device.unwrap();
        let was_retry = announced.load(Ordering::SeqCst);
        let on_running = {
            let ever = ever_connected.clone();
            let stats = stats.clone();
            let announced2 = announced.clone();
            let devname = device.clone();
            move || {
                ever.store(true, Ordering::SeqCst);
                if was_retry {
                    stats.reconnecting.store(false, Ordering::SeqCst);
                    announced2.store(false, Ordering::SeqCst);
                    events(serde_json::json!({
                        "type": "reconnected",
                        "event": "reconnected",
                        "stream": stream_name,
                        "device": devname,
                    }));
                    log("reconnected");
                }
            }
        };
        let result = capture_once(Some(device.as_str()), stream_name, &tx, session_t0, &stop, log, &on_running, follow_default);
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        match result {
            Ok(()) => return Ok(()),
            Err(reason) => {
                if !ever_connected.load(Ordering::SeqCst) {
                    // never opened at all: a plain startup failure
                    return Err(reason);
                }
                if !announced.load(Ordering::SeqCst) {
                    announced.store(true, Ordering::SeqCst);
                    stats.reconnecting.store(true, Ordering::SeqCst);
                    events(serde_json::json!({
                        "type": "reconnecting",
                        "event": "reconnecting",
                        "stream": stream_name,
                        "reason": reason,
                    }));
                }
                log(&format!("capture lost ({reason}); retrying"));
                stats.reconnects.fetch_add(1, Ordering::SeqCst);
                for _ in 0..40 {
                    if stop.load(Ordering::SeqCst) {
                        return Ok(());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        }
    }
}
