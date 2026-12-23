//! Test helper: print every PulseAudio subscription event for N seconds.
use libpulse_binding::context::subscribe::{Facility, InterestMaskSet, Operation};
use libpulse_binding::mainloop::standard::IterateResult;
use std::cell::RefCell;
use std::rc::Rc;

fn main() {
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(8);
    let (mut mainloop, mut context) = mn_recorder::devicelist::connect().expect("connect");
    mn_recorder::devicelist::wait_ready(&mut mainloop, &context).expect("ready");

    let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let ev = events.clone();
    context.set_subscribe_callback(Some(Box::new(move |facility, operation, index| {
        let f = match facility {
            Some(Facility::Sink) => "sink",
            Some(Facility::Source) => "source",
            Some(Facility::Server) => "server",
            Some(Facility::Module) => "module",
            Some(Facility::Card) => "card",
            _ => "other",
        };
        let o = match operation {
            Some(Operation::New) => "new",
            Some(Operation::Removed) => "removed",
            Some(Operation::Changed) => "changed",
            _ => "?",
        };
        ev.borrow_mut().push(format!("{f} {o} idx={index}"));
    })));
    let mask = InterestMaskSet::from_bits_truncate(
        Facility::Source.to_interest_mask().bits()
            | Facility::Sink.to_interest_mask().bits()
            | Facility::Server.to_interest_mask().bits()
            | Facility::Module.to_interest_mask().bits()
            | Facility::Card.to_interest_mask().bits(),
    );
    let subbed = Rc::new(RefCell::new(false));
    let sb = subbed.clone();
    context.subscribe(mask, move |ok| {
        println!("subscribe success: {ok}");
        *sb.borrow_mut() = true;
    });

    let t0 = std::time::Instant::now();
    while t0.elapsed().as_secs() < secs {
        if let IterateResult::Err(_) = mainloop.iterate(false) {
            break;
        }
        while let Some(e) = events.borrow_mut().pop() {
            println!("event: {e}");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    println!("done");
}
