//! Probe: print what the PulseAudio-compatible server offers (sinks, sources,
//! monitors, defaults). A development tool, not part of the recorder.

use libpulse_binding::callbacks::ListResult;
use libpulse_binding::context::{Context, FlagSet as ContextFlagSet, State};
use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};
use std::cell::RefCell;
use std::rc::Rc;

fn step(mainloop: &mut Mainloop) {
    if let IterateResult::Err(e) = mainloop.iterate(true) {
        eprintln!("mainloop error: {e}");
        std::process::exit(1);
    }
}

fn main() {
    let mut mainloop = Mainloop::new().expect("mainloop");
    let mut context = Context::new(&mainloop, "mn-probe").expect("context");
    context.connect(None, ContextFlagSet::NOFLAGS, None).expect("connect");
    for _ in 0..200 {
        step(&mut mainloop);
        match context.get_state() {
            State::Ready => break,
            State::Failed | State::Terminated => {
                eprintln!("could not reach the pulse server");
                std::process::exit(1);
            }
            _ => {}
        }
    }
    println!("connected");
    let inspect = context.introspect();

    // server info
    let done = Rc::new(RefCell::new(false));
    let d2 = done.clone();
    inspect.get_server_info(move |info| {
        println!(
            "server: {} {}\n  default sink: {:?}\n  default source: {:?}",
            info.server_version.as_deref().unwrap_or("?"),
            info.server_name.as_deref().unwrap_or("?"),
            info.default_sink_name.as_deref(),
            info.default_source_name.as_deref(),
        );
        *d2.borrow_mut() = true;
    });
    for _ in 0..100 {
        step(&mut mainloop);
        if *done.borrow() {
            break;
        }
    }

    // sinks
    let done = Rc::new(RefCell::new(false));
    let d2 = done.clone();
    inspect.get_sink_info_list(move |res| match res {
        ListResult::Item(info) => {
            println!(
                "sink #{}: {:?}\n    desc: {:?}\n    monitor source: {} ({:?})\n    state: {:?}",
                info.index,
                info.name.as_deref(),
                info.description.as_deref(),
                info.monitor_source,
                info.monitor_source_name.as_deref(),
                info.state,
            );
        }
        ListResult::End => *d2.borrow_mut() = true,
        ListResult::Error => {
            println!("sink list error");
            *d2.borrow_mut() = true;
        }
    });
    for _ in 0..300 {
        step(&mut mainloop);
        if *done.borrow() {
            break;
        }
    }

    // sources
    let done = Rc::new(RefCell::new(false));
    let d2 = done.clone();
    inspect.get_source_info_list(move |res| match res {
        ListResult::Item(info) => {
            println!(
                "source #{}: {:?}\n    desc: {:?}\n    monitor of sink: {:?}\n    state: {:?}",
                info.index,
                info.name.as_deref(),
                info.description.as_deref(),
                info.monitor_of_sink,
                info.state,
            );
        }
        ListResult::End => *d2.borrow_mut() = true,
        ListResult::Error => {
            println!("source list error");
            *d2.borrow_mut() = true;
        }
    });
    for _ in 0..300 {
        step(&mut mainloop);
        if *done.borrow() {
            break;
        }
    }
}
