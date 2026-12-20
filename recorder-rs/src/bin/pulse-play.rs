//! Test helper: play a 16kHz mono s16 WAV into the default sink.
//! Used on machines without pactl/paplay to verify monitor capture.
//!
//! Uses the asynchronous stream API with a small target buffer so playback
//! is paced in real time (pa_simple let the server swallow everything into
//! a deep buffer, which made the audio appear seconds late in bursts).
//!
//! Usage: pulse-play <wav-file> [seconds|loop]

use libpulse_binding::context::{Context, FlagSet as ContextFlagSet, State};
use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};
use libpulse_binding::stream::Stream;
use std::cell::RefCell;
use std::io::Read;
use std::rc::Rc;

fn read_wav_bytes(path: &str) -> Vec<u8> {
    let mut f = std::fs::File::open(path).expect("open wav");
    let mut data = Vec::new();
    f.read_to_end(&mut data).expect("read wav");
    assert_eq!(&data[0..4], b"RIFF", "not a wav");
    let mut pos = 12usize;
    while pos + 8 <= data.len() {
        let id = &data[pos..pos + 4];
        let size = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]) as usize;
        if id == b"data" {
            let end = (pos + 8 + size).min(data.len());
            return data[pos + 8..end].to_vec();
        }
        pos += 8 + size + (size % 2);
    }
    panic!("no data chunk in wav");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = args.get(1).map(|s| s.as_str()).unwrap_or("");
    if path.is_empty() {
        eprintln!("usage: pulse-play <wav> [seconds|loop]");
        std::process::exit(2);
    }
    let loop_forever = args.get(2).map(|a| a == "loop").unwrap_or(false);
    let max_secs: Option<u64> = if loop_forever { None } else { args.get(2).and_then(|s| s.parse().ok()) };

    let mut audio = read_wav_bytes(path);
    if let Some(secs) = max_secs {
        let max_bytes = (secs * 16000 * 2) as usize;
        audio.truncate(max_bytes);
    }
    eprintln!("playing {} bytes ({:.1}s)", audio.len(), audio.len() as f64 / 32000.0);

    let mut mainloop = Mainloop::new().expect("mainloop");
    let mut context = Context::new(&mainloop, "mn-recorder-test-play").expect("context");
    context.connect(None, ContextFlagSet::NOFLAGS, None).expect("connect");
    loop {
        let _ = mainloop.iterate(true);
        match context.get_state() {
            State::Ready => break,
            State::Failed | State::Terminated => panic!("cannot reach the pulse server"),
            _ => {}
        }
    }

    let spec = mn_recorder::capture::spec();
    let stream = Stream::new(&mut context, "test playback", &spec, None).expect("stream");
    let stream_rc = Rc::new(RefCell::new(stream));

    let pos = Rc::new(RefCell::new(0usize));
    let audio_rc = Rc::new(audio);
    let finished = Rc::new(RefCell::new(false));

    // write callback: feed the server when it asks for more
    {
        let weak = Rc::downgrade(&stream_rc);
        let pos2 = pos.clone();
        let audio2 = audio_rc.clone();
        let fin2 = finished.clone();
        stream_rc.borrow_mut().set_write_callback(Some(Box::new(move |nbytes| {
            let Some(rc) = weak.upgrade() else { return };
            if nbytes == 0 {
                return;
            }
            let mut p = pos2.borrow_mut();
            if *p >= audio2.len() {
                if !loop_forever {
                    return;
                }
                *p = 0;
            }
            let end = (*p + nbytes).min(audio2.len());
            let chunk = audio2[*p..end].to_vec();
            let wrote = {
                let mut s = rc.borrow_mut();
                s.write_copy(&chunk, 0, libpulse_binding::stream::SeekMode::Relative).is_ok()
            };
            if wrote {
                *p += chunk.len();
            }
            if *p >= audio2.len() && !loop_forever {
                *fin2.borrow_mut() = true;
            }
        })));
    }

    // small buffer: 200 ms target so playback stays real-time
    let attrs = libpulse_binding::def::BufferAttr {
        maxlength: 6400 * 4,
        tlength: 6400,
        prebuf: 1280,
        minreq: 1280,
        fragsize: u32::MAX,
    };
    stream_rc
        .borrow_mut()
        .connect_playback(None, Some(&attrs), libpulse_binding::stream::FlagSet::NOFLAGS, None, None)
        .expect("connect playback");

    // feed once eagerly, then let the mainloop drive the callbacks
    let mut drain_started = false;
    loop {
        if let IterateResult::Err(_) = mainloop.iterate(false) {
            panic!("mainloop error");
        }
        if *finished.borrow() && !drain_started {
            drain_started = true;
            let fin3 = finished.clone();
            // drain flushes the last fragment; when done, reset a shared flag
            let drained = Rc::new(RefCell::new(false));
            let d2 = drained.clone();
            stream_rc.borrow_mut().drain(Some(Box::new(move |_ok| {
                *d2.borrow_mut() = true;
                let _ = fin3;
            })));
            // wait for drain
            loop {
                if *drained.borrow() {
                    eprintln!("done");
                    return;
                }
                let _ = mainloop.iterate(false);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        match stream_rc.borrow().get_state() {
            libpulse_binding::stream::State::Failed | libpulse_binding::stream::State::Terminated => {
                panic!("playback stream failed");
            }
            _ => {}
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}
