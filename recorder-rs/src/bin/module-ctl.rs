//! Test helper: load or unload a PulseAudio module (module-null-sink) through
//! libpulse, for device-removal simulation on machines without pactl.
//!
//! Usage: module-ctl load <name>      — loads module-null-sink with sink_name=<name>
//!        module-ctl unload <name>    — unloads the module that owns sink <name>

use libpulse_binding::callbacks::ListResult;
use libpulse_binding::mainloop::standard::IterateResult;
use std::cell::RefCell;
use std::rc::Rc;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).cloned().unwrap_or_default();
    let name = args.get(2).cloned().unwrap_or_default();
    if name.is_empty() || !["load", "unload"].contains(&cmd.as_str()) {
        eprintln!("usage: module-ctl load|unload <sink-name>");
        std::process::exit(2);
    }

    let (mut mainloop, mut context) = mn_recorder::devicelist::connect().expect("connect");
    mn_recorder::devicelist::wait_ready(&mut mainloop, &context).expect("ready");
    let mut inspect = context.introspect();

    if cmd.as_str() == "load" {
        let done = Rc::new(RefCell::new(false));
        let d2 = done.clone();
        inspect.load_module("module-null-sink", &format!("sink_name={name}"), move |idx| {
            println!("loaded module index {idx}");
            *d2.borrow_mut() = true;
        });
        while !*done.borrow() {
            if let IterateResult::Err(_) = mainloop.iterate(true) {
                break;
            }
        }
        return;
    }

    // unload: find the module index owning the sink
    let found = Rc::new(RefCell::new(None::<u32>));
    let done = Rc::new(RefCell::new(false));
    {
        let f = found.clone();
        let d = done.clone();
        let name2 = name.clone();
        inspect.get_sink_info_list(move |res| match res {
            ListResult::Item(info) => {
                if info.name.as_deref() == Some(name2.as_str()) {
                    *f.borrow_mut() = info.owner_module;
                }
            }
            ListResult::End => *d.borrow_mut() = true,
            _ => {}
        });
    }
    while !*done.borrow() {
        if let IterateResult::Err(_) = mainloop.iterate(true) {
            break;
        }
    }
    let owner = *found.borrow();
    let Some(module) = owner else {
        eprintln!("sink {name} not found or has no owner module");
        std::process::exit(1);
    };
    let done2 = Rc::new(RefCell::new(false));
    let d2 = done2.clone();
    inspect.unload_module(module, move |ok| {
        println!("unload module {module}: {ok}");
        *d2.borrow_mut() = true;
    });
    while !*done2.borrow() {
        if let IterateResult::Err(_) = mainloop.iterate(true) {
            break;
        }
    }
    let _ = context;
}
