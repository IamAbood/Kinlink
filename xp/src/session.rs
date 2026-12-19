//! One friend watching this PC: answers their Kinlink app and streams the screen to it.
//! Their mouse and keyboard only work if this PC's owner allowed control.
use crate::crypto::{self, Cipher, PKT_PUNCH};
use crate::input::Hands;
use crate::proto::{CHUNK, Input, Msg, VERSION, decode, encode};
use crate::screen::{Cursor, Screen};
use crate::video::{Video, changed};
use crate::{net, stun};
use anyhow::Result;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const FPS: u32 = 20;
/// Looks per second while nothing moves.
const IDLE_FPS: u32 = 8;
/// Old CPUs and old networks: never more than this, whatever the guest asks for.
const MAX_MBPS: u32 = 6;

struct Shared {
    sock: UdpSocket,
    cipher: Cipher,
    guest: Mutex<Option<SocketAddr>>,
    keyframe: AtomicBool,
    stop: AtomicBool,
    max_h: AtomicU32,
    mbps: AtomicU32,
    control: bool,
    /// Something is about to happen on screen (they clicked or typed): look now.
    poke: AtomicBool,
}

impl Shared {
    fn send(&self, m: &Msg) {
        if let Some(a) = *self.guest.lock().unwrap() {
            let _ = self.sock.send_to(&self.cipher.seal(&encode(m)), a);
        }
    }
}

/// A fresh socket and the addresses the guest can try to reach it on.
pub fn open() -> Result<(UdpSocket, Vec<SocketAddr>)> {
    let sock = UdpSocket::bind("0.0.0.0:0")?;
    let port = sock.local_addr()?.port();
    let mut addrs: Vec<SocketAddr> = stun::query(&sock, Duration::from_millis(1500)).into_iter().collect();
    addrs.extend(net::local_ip(false).map(|ip| SocketAddr::new(ip, port)));
    Ok((sock, addrs))
}

/// Streams until the guest leaves; returns why it ended.
pub fn run(sock: UdpSocket, cipher: Cipher, guest_addrs: Vec<SocketAddr>, control: bool, quit: &AtomicBool) -> String {
    let sid = cipher.session;
    let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
    let sh = Arc::new(Shared { sock, cipher, guest: Mutex::new(None), keyframe: AtomicBool::new(true), stop: AtomicBool::new(false), max_h: AtomicU32::new(0), mbps: AtomicU32::new(4), control, poke: AtomicBool::new(false) });
    let punch = crypto::punch_packet(sid);
    let (start, mut seen) = (Instant::now(), Instant::now());
    let mut video: Option<thread::JoinHandle<()>> = None;
    let mut buf = vec![0u8; 65536];
    let (mut hands, mut reported) = (Hands::default(), Instant::now());
    let why = loop {
        if quit.load(SeqCst) {
            sh.send(&Msg::Bye);
            break "you stopped it";
        }
        if video.is_none() {
            for a in &guest_addrs {
                let _ = sh.sock.send_to(&punch, a); // opens both routers
            }
            if start.elapsed() > Duration::from_secs(20) {
                break "they couldn't reach this PC";
            }
        } else if seen.elapsed() > Duration::from_secs(6) {
            break "connection lost";
        }
        if reported.elapsed() > Duration::from_secs(5) {
            reported = Instant::now();
            keep_awake();
            let (n, line, refused) = hands.report();
            if n > 0 {
                crate::plog!("{line}");
            }
            if let Some(e) = refused {
                sh.send(&Msg::Info(format!("The XP PC is blocking the mouse and keyboard (error {e}): allow Kinlink in its antivirus")));
            }
        }
        let Ok((n, from)) = sh.sock.recv_from(&mut buf) else { continue };
        let pkt = &buf[..n];
        if crypto::session_of(pkt) != Some(sid) {
            continue;
        }
        if pkt[0] == PKT_PUNCH {
            let _ = sh.sock.send_to(&punch, from);
            continue;
        }
        let Some(m) = sh.cipher.open(pkt).and_then(|p| decode(&p)) else { continue };
        seen = Instant::now();
        *sh.guest.lock().unwrap() = Some(from);
        match m {
            Msg::Hello { version } if version != VERSION => {
                sh.send(&Msg::Reject { reason: "Different app versions: update both PCs".into() });
                break "they use a different Kinlink version";
            }
            Msg::Hello { .. } => {
                sh.send(&Msg::Welcome { monitors: vec!["Windows XP screen".into()], current: 0, audio_rate: 0, mouse: control, keyboard: control, gamepad: false });
                if video.is_none() {
                    crate::plog!("guest connected from {from}");
                    let s = sh.clone();
                    video = Some(thread::spawn(move || {
                        if let Err(e) = stream(&s) {
                            crate::plog!("video stopped: {e:#}");
                            s.send(&Msg::Info(format!("The XP PC can't send its screen: {e}")));
                        }
                    }));
                }
            }
            Msg::Ping { t, .. } => sh.send(&Msg::Pong { t }),
            Msg::Input(i) if control => {
                hands.apply(i);
                sh.poke.store(true, SeqCst);
                if i == Input::CtrlAltDel {
                    sh.send(&Msg::Info("Windows XP doesn't let apps press Ctrl+Alt+Del: opened the Task Manager instead".into()));
                }
            }
            Msg::KeyframeRequest => sh.keyframe.store(true, SeqCst),
            Msg::SetQuality { max_height, mbps } => {
                sh.max_h.store(max_height, SeqCst);
                sh.mbps.store(mbps.clamp(1, MAX_MBPS), SeqCst);
            }
            Msg::Bye => break "they left",
            _ => {}
        }
    };
    sh.stop.store(true, SeqCst);
    if let Some(v) = video {
        let _ = v.join();
    }
    why.to_string()
}

/// No sleep and no screen saver while someone is connected.
fn keep_awake() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(f: u32) -> u32;
    }
    unsafe { SetThreadExecutionState(1 | 2) }; // system and display are in use
}

/// This thread gives way to the PC's own programs.
fn be_nice() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut std::ffi::c_void;
        fn SetThreadPriority(t: *mut std::ffi::c_void, p: i32) -> i32;
    }
    unsafe { SetThreadPriority(GetCurrentThread(), -1) };
}

fn stream(sh: &Shared) -> Result<()> {
    be_nice();
    let (mut now, mut last) = (Vec::new(), Vec::new());
    let mut cur: Option<(Screen, Video)> = None;
    let (mut frame, mut mbps, mut still) = (0u32, 0, 0);
    let mut cursor = Cursor::default();
    let mut lively = Instant::now();
    let (mut report, mut frames, mut busy, mut looking, mut encoding) = (Instant::now(), 0, Duration::ZERO, Duration::ZERO, Duration::ZERO);
    while !sh.stop.load(SeqCst) {
        let t0 = Instant::now();
        let (max_h, want) = (sh.max_h.load(SeqCst), sh.mbps.load(SeqCst));
        if cur.as_ref().is_none_or(|(s, _)| s.stale(max_h)) {
            let s = Screen::new(max_h)?;
            let e = Video::new(s.size.0 as usize, s.size.1 as usize, FPS, want * 1_000_000)?;
            crate::plog!("video: screen {}x{}, sending {}x{}", s.screen.0, s.screen.1, s.size.0, s.size.1);
            (cur, mbps) = (Some((s, e)), want);
            last.clear(); // the new encoder starts with an empty picture
            sh.keyframe.store(true, SeqCst);
        }
        let (screen, enc) = cur.as_mut().unwrap();
        if want != mbps {
            enc.set_bitrate(want * 1_000_000);
            mbps = want;
        }
        if sh.control {
            // Their app draws the cursor itself, so it moves without any delay.
            if let Some(c) = cursor.changed(sh.keyframe.load(SeqCst)) {
                sh.send(&c);
            }
            sh.send(&cursor.position(screen.screen));
        }
        let t1 = Instant::now();
        let got = screen.grab(&mut now, !sh.control);
        looking += t1.elapsed();
        if got {
            let t1 = Instant::now();
            match changed(&last, &now, screen.size.0 as usize * 4) {
                Some(rows) => {
                    still = 0;
                    enc.update(&now, rows);
                    std::mem::swap(&mut now, &mut last);
                }
                None => still += 1,
            }
            encoding += t1.elapsed();
            let key = sh.keyframe.swap(false, SeqCst);
            // A still screen: a few more frames to sharpen it, then nothing until it changes.
            if key || still < 8 {
                let t = net::now_us();
                let t1 = Instant::now();
                let (data, key) = enc.encode(key)?;
                encoding += t1.elapsed();
                if !data.is_empty() {
                    frame = frame.wrapping_add(1);
                    let count = data.len().div_ceil(CHUNK) as u16;
                    for (i, c) in data.chunks(CHUNK).enumerate() {
                        sh.send(&Msg::Video { frame, idx: i as u16, count, key, t, data: c.to_vec() });
                        if i % 32 == 31 {
                            thread::sleep(Duration::from_millis(1)); // don't flood old network cards
                        }
                    }
                    frames += 1;
                }
            }
        }
        busy += t0.elapsed();
        if report.elapsed() > Duration::from_secs(10) {
            crate::plog!("video: {frames} frames in 10 s, {:.0}% busy, {}x{}, capture {} ms, encode {} ms", busy.as_secs_f32() * 10.0, screen.size.0, screen.size.1, looking.as_millis(), encoding.as_millis());
            (report, frames, busy, looking, encoding) = (Instant::now(), 0, Duration::ZERO, Duration::ZERO, Duration::ZERO);
        }
        // Slow PC: rest half as long as each frame took, so its own programs still get to run.
        let took = t0.elapsed();
        let gap = Duration::from_millis(1000 / if still < 8 || lively.elapsed() < Duration::from_millis(400) { FPS } else { IDLE_FPS } as u64);
        thread::sleep(Duration::from_millis(1000 / FPS as u64).saturating_sub(took).max(took / 2).max(Duration::from_millis(1)));
        while t0.elapsed() < gap && !sh.poke.load(SeqCst) && !sh.keyframe.load(SeqCst) && !sh.stop.load(SeqCst) {
            thread::sleep(Duration::from_millis(10));
        }
        if sh.poke.swap(false, SeqCst) {
            lively = Instant::now(); // what they did may show a moment later: look often for a bit
        }
    }
    Ok(())
}
