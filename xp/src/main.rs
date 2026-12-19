//! Kinlink for Windows XP, test version: friends can see and control this PC.
//! A plain console window; the friends, encryption and video code is the real app's.
#![allow(dead_code)]
#[path = "../../native/src/applog.rs"]
mod applog;
#[path = "../../native/src/codec.rs"]
mod codec;
#[path = "../../native/src/crypto.rs"]
mod crypto;
#[path = "../../native/src/net.rs"]
mod net;
#[path = "../../native/src/proto.rs"]
mod proto;
#[path = "../../native/src/signal.rs"]
mod signal;
#[path = "../../native/src/stun.rs"]
mod stun;
mod clock;
/// No hardware encoders on XP: codec.rs gets the software one under that name.
mod mf {
    pub use crate::codec::SoftEncoder as HwEncoder;
}
mod input;
mod refused;
mod report;
mod screen;
mod session;
mod settings;
mod shims;

use crypto::{Ephemeral, Identity, Pub};
use signal::{Event, Sig, Signal};
use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;

struct Request {
    from: Pub,
    req: u64,
    eph: Pub,
    addrs: Vec<SocketAddr>,
}

fn pick_name() -> Identity {
    loop {
        print!("\nPick a username (2-20 letters or numbers): ");
        let _ = std::io::stdout().flush();
        let mut name = String::new();
        match std::io::stdin().lock().read_line(&mut name) {
            Ok(0) => report::fatal("Couldn't read the name you typed (empty)."),
            Err(e) => report::fatal(&format!("Couldn't read the name you typed: {e}")),
            Ok(_) => report::note("name typed"),
        }
        if crypto::valid_new_name(name.trim()) {
            let id = Identity::new(name.trim());
            report::note("keys made");
            if !id.save() {
                println!("(Couldn't save it: you'll be asked again next time.)");
            }
            return id;
        }
    }
}

fn main() {
    applog::init();
    report::init();
    if std::env::args().any(|a| a == "--crashtest") {
        unsafe { std::arch::asm!("ud2") };
    }
    no_click_freeze();
    println!("Kinlink for Windows XP - test {}", env!("CARGO_PKG_VERSION"));
    let me = Identity::load().unwrap_or_else(pick_name);
    println!("\nThis PC's ID:  {}\nAdd it as a friend in Kinlink on your other PC.\nClose this window to stop.\n", me.id());

    // Testing: pretend this PC's clock is off by this many seconds.
    if let Some(s) = std::env::var("KINLINK_XP_CLOCK").ok().and_then(|s| s.parse::<i64>().ok()) {
        shims::CLOCK_SHIFT.store(s * 10_000_000, SeqCst);
    }
    clock::start();
    report::note("going online");
    let sig = Signal::start(me, settings::data_dir().map(|d| d.join("friends.json")), || {});
    report::note("online part started");
    let (tx, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for l in std::io::stdin().lock().lines().map_while(Result::ok) {
            let _ = tx.send(l.trim().to_lowercase());
        }
    });

    let busy = Arc::new(AtomicBool::new(false));
    let quit = Arc::new(AtomicBool::new(false));
    let mut asking: Option<Request> = None;
    let mut friend_asked: Option<Pub> = None;
    loop {
        for e in sig.take_events() {
            match e {
                Event::IncomingConnect { from, req, eph, addrs } => {
                    let Some(f) = sig.friend(&from) else { continue };
                    let r = Request { from, req, eph, addrs };
                    if busy.load(SeqCst) {
                        sig.send(&from, Sig::ConnectNo { req, reason: "already has someone watching".into() });
                    } else if f.auto_connect && f.allow_mouse {
                        accept(&sig, r, true, &busy, &quit);
                    } else {
                        println!("\n{} wants to see and control this PC.\n  y = yes,  a = always allow them,  v = only let them watch,  n = no   (then press Enter)", f.display());
                        asking = Some(r);
                    }
                }
                Event::Cancelled { req, .. } if asking.as_ref().is_some_and(|r| r.req == req) => {
                    println!("They stopped waiting.");
                    asking = None;
                }
                Event::GuestConnect { from, name, req, .. } => sig.send_to(&name, &from, Sig::ConnectNo { req, reason: "can't use invite links (Windows XP)".into() }),
                Event::Toast(m) => println!("{m}"),
                _ => {}
            }
        }
        if asking.is_none() && friend_asked.is_none() {
            if let Some((name, public)) = sig.incoming().into_iter().next() {
                println!("\n{name} wants to be friends.\nSafety code: {}  (must be the same on their screen)\n  y = accept,  n = decline   (then press Enter)", sig.safety_code(&public));
                friend_asked = Some(public);
            }
        }
        let Ok(l) = lines.recv_timeout(Duration::from_millis(100)) else {
            std::thread::sleep(Duration::from_millis(20)); // input closed: don't spin
            continue;
        };
        let yes = matches!(l.as_str(), "y" | "yes" | "a");
        if let Some(r) = asking.take() {
            if l == "a" {
                if let Some(mut f) = sig.friend(&r.from) {
                    (f.auto_connect, f.allow_mouse, f.allow_keyboard) = (true, true, true);
                    sig.update(f);
                }
            }
            if yes || l == "v" {
                accept(&sig, r, yes, &busy, &quit);
            } else {
                sig.send(&r.from, Sig::ConnectNo { req: r.req, reason: "declined".into() });
            }
        } else if let Some(p) = friend_asked.take() {
            if yes {
                sig.accept(p);
                println!("Friend added. They can connect now.");
            } else {
                sig.decline(p);
            }
        } else if l == "stop" {
            quit.store(true, SeqCst);
        }
    }
}

/// Clicking in a console window can pause the whole app ("QuickEdit"), and a friend may click there.
fn no_click_freeze() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n: i32) -> *mut std::ffi::c_void;
        fn GetConsoleMode(h: *mut std::ffi::c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(h: *mut std::ffi::c_void, mode: u32) -> i32;
    }
    const QUICK_EDIT: u32 = 0x40;
    const EXTENDED_FLAGS: u32 = 0x80;
    let mut mode = 0;
    unsafe {
        let h = GetStdHandle(-10);
        if GetConsoleMode(h, &mut mode) != 0 {
            SetConsoleMode(h, mode & !QUICK_EDIT | EXTENDED_FLAGS);
        }
    }
}

fn accept(sig: &Signal, r: Request, control: bool, busy: &Arc<AtomicBool>, quit: &Arc<AtomicBool>) {
    let Some(name) = sig.friend(&r.from).map(|f| f.display()) else { return };
    busy.store(true, SeqCst);
    quit.store(false, SeqCst);
    let (sig, busy, quit) = (sig.clone(), busy.clone(), quit.clone());
    std::thread::spawn(move || {
        match session::open() {
            Ok((sock, addrs)) => {
                let (id, eph) = (rand::random::<u64>(), Ephemeral::new());
                let cipher = eph.cipher(&r.eph, id, false);
                sig.send(&r.from, Sig::ConnectOk { req: r.req, session: id, eph: eph.public, addrs });
                println!("{name} is connecting. Type stop and press Enter to end it.");
                report::note(&format!("session started (control: {control})"));
                let why = session::run(sock, cipher, r.addrs, control, &quit);
                report::note(&format!("session ended: {why}"));
                println!("Session with {name} ended: {why}");
            }
            Err(e) => {
                println!("Network problem: {e:#}");
                sig.send(&r.from, Sig::ConnectNo { req: r.req, reason: "has a network problem".into() });
            }
        }
        busy.store(false, SeqCst);
    });
}

/// The shared protocol test needs this from the main app.
#[cfg(test)]
mod files {
    pub const CHUNK: usize = 1100;
}
