//! Kinlink for Windows XP: friends can see and control this PC. A small window (ui.rs); the
//! friends, encryption and connection code is the real app's.
#![cfg_attr(not(test), windows_subsystem = "windows")]
#![allow(dead_code)]
#[path = "../../native/src/applog.rs"]
mod applog;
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
mod input;
mod report;
mod screen;
mod session;
mod settings;
mod shims;
mod ui;
mod update;
mod video;

use crypto::{Ephemeral, Pub};
use signal::{Sig, Signal};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{CloseHandle, HANDLE, ERROR_ALREADY_EXISTS, GetLastError, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};
use windows::core::PCWSTR;

/// For Windows functions.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// A friend asking to connect.
pub struct Request {
    from: Pub,
    name: String,
    req: u64,
    eph: Pub,
    addrs: Vec<SocketAddr>,
}

/// The one connection there can be.
#[derive(Default)]
pub struct Session {
    /// (name, may control) while someone is connected.
    now: Mutex<Option<(String, bool)>>,
    ended: Mutex<Option<String>>,
    quit: AtomicBool,
}

impl Session {
    fn who(&self) -> Option<(String, bool)> {
        self.now.lock().unwrap().clone()
    }

    /// Why the last one ended (once).
    fn ended(&self) -> Option<String> {
        self.ended.lock().unwrap().take()
    }

    fn start(self: &Arc<Self>, sig: &Signal, r: Request, control: bool) {
        *self.now.lock().unwrap() = Some((r.name.clone(), control));
        self.quit.store(false, SeqCst);
        let (me, sig) = (self.clone(), sig.clone());
        std::thread::spawn(move || {
            let why = match session::open() {
                Ok((sock, addrs)) => {
                    let (id, eph) = (rand::random::<u64>(), Ephemeral::new());
                    let cipher = eph.cipher(&r.eph, id, false);
                    sig.send(&r.from, Sig::ConnectOk { req: r.req, session: id, eph: eph.public, addrs });
                    plog!("session started (control: {control})");
                    session::run(sock, cipher, r.addrs, control, &me.quit)
                }
                Err(e) => {
                    plog!("network problem: {e:#}");
                    sig.send(&r.from, Sig::ConnectNo { req: r.req, reason: "has a network problem".into() });
                    "network problem".into()
                }
            };
            plog!("session ended: {why}");
            *me.ended.lock().unwrap() = Some(format!("{} disconnected: {why}.", r.name));
            *me.now.lock().unwrap() = None;
            ui::news();
        });
    }
}

fn main() {
    let has = |a: &str| std::env::args().any(|x| x == a);
    if has("--selfcheck") {
        return; // a downloaded update proves that it starts here (update.rs)
    }
    if !only_copy(has("--restarted")) {
        return;
    }
    applog::init();
    report::init();
    if has("--crashtest") {
        unsafe { std::arch::asm!("ud2") };
    }
    // Testing: pretend this PC's clock is off by this many seconds.
    if let Some(s) = std::env::var("KINLINK_XP_CLOCK").ok().and_then(|s| s.parse::<i64>().ok()) {
        shims::CLOCK_SHIFT.store(s * 10_000_000, SeqCst);
    }
    clock::start();
    update::start();
    if let Some(hidden) = ui::run(crypto::Identity::load(), has("--minimized")) {
        update::restart(hidden);
    }
}

/// Already running? Then bring that one up instead. After an update, wait for the old one to end.
fn only_copy(wait: bool) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateMutexW(sec: *const u8, own: i32, name: *const u16) -> HANDLE;
    }
    let name = ui::class_name();
    for _ in 0..if wait { 100 } else { 1 } {
        unsafe {
            let m = CreateMutexW(std::ptr::null(), 0, name.as_ptr()); // kept until we exit
            if GetLastError() != ERROR_ALREADY_EXISTS {
                return true;
            }
            let _ = CloseHandle(m);
        }
        if wait {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    unsafe {
        if let Ok(h) = FindWindowW(PCWSTR(name.as_ptr()), None) {
            let _ = PostMessageW(Some(h), ui::WM_SHOW, WPARAM(0), LPARAM(0));
        }
    }
    false
}

/// The shared protocol test needs this from the main app.
#[cfg(test)]
mod files {
    pub const CHUNK: usize = 1100;
}
