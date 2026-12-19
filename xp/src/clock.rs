//! Old PCs often have a wrong clock or time zone, and Kinlink ignores messages more than 5 minutes
//! off (secure connections need the date too). So ask the internet for the time and use that
//! inside this app only: the PC's own clock isn't touched.
use crate::shims::CLOCK_SHIFT;
use std::net::UdpSocket;
use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SERVERS: [&str; 3] = ["time.cloudflare.com:123", "pool.ntp.org:123", "time.windows.com:123"];
const SINCE_1900: i64 = 2_208_988_800;

/// Seconds since 1970 from a time server's answer to the question we marked with `mark`.
fn parse(b: &[u8], mark: [u8; 8]) -> Option<i64> {
    let good = b.len() >= 48 && b[0] & 7 == 4 && (1..16).contains(&b[1]) && b[24..32] == mark;
    good.then(|| u32::from_be_bytes([b[40], b[41], b[42], b[43]]) as i64 - SINCE_1900).filter(|t| *t > 0)
}

fn ask(server: &str) -> Option<i64> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.set_read_timeout(Some(Duration::from_millis(1500))).ok()?;
    s.connect(server).ok()?;
    let mark: [u8; 8] = rand::random();
    let mut q = [0u8; 48];
    q[0] = 0x23; // version 4, client
    q[40..].copy_from_slice(&mark);
    s.send(&q).ok()?;
    let mut b = [0u8; 128];
    let n = s.recv(&mut b).ok()?;
    parse(&b[..n], mark)
}

/// True once the time is known.
fn fix() -> bool {
    let Some(real) = SERVERS.iter().find_map(|s| ask(s)) else { return false };
    let here = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let off = real - here;
    crate::report::note(&format!("clock: off by {off} s"));
    if off.abs() > 30 {
        CLOCK_SHIFT.fetch_add(off * 10_000_000, SeqCst);
        println!("This PC's clock or time zone is wrong by {} minutes. Kinlink uses the internet's time instead.\n", (off.abs() + 30) / 60);
    }
    true
}

pub fn start() {
    if !fix() {
        crate::report::note("clock: no answer yet");
        std::thread::spawn(|| {
            while !fix() {
                std::thread::sleep(Duration::from_secs(20));
            }
        });
    }
}

#[cfg(test)]
#[test]
fn answers() {
    let mark = [7u8; 8];
    let mut b = [0u8; 48];
    (b[0], b[1]) = (0x24, 2);
    b[24..32].copy_from_slice(&mark);
    b[40..44].copy_from_slice(&((SINCE_1900 + 1000) as u32).to_be_bytes());
    assert_eq!(parse(&b, mark), Some(1000));
    assert_eq!(parse(&b, [8; 8]), None, "not an answer to our question");
    assert_eq!(parse(&b[..40], mark), None);
}
