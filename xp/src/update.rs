//! Updates itself from the repo's GitHub Releases. Each release has Kinlink-XP.exe and
//! Kinlink-XP.txt ("<version> <sha256>", both made by CI). A new version must prove that it
//! starts on this PC before it takes the old one's place: nobody may be near to repair it.
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};
use windows::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode};

const FROM: &str = "https://github.com/IamAbood/Kinlink/releases/latest/download/";
const EVERY: Duration = Duration::from_secs(6 * 3600);
const MAX: usize = 32 << 20;

static READY: AtomicBool = AtomicBool::new(false);

/// The new version is in place: restart at a quiet moment.
pub fn ready() -> bool {
    READY.load(SeqCst)
}

pub fn start() {
    std::thread::spawn(|| {
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::fs::remove_file(exe.with_extension("old")); // the version before this one
        }
        std::thread::sleep(Duration::from_secs(20)); // let the PC start up first
        let mut bad = String::new();
        loop {
            let wait = match check(&mut bad) {
                Ok(true) => return READY.store(true, SeqCst),
                Ok(false) => EVERY,
                Err(e) => {
                    crate::plog!("update: {e:#}");
                    EVERY / 12
                }
            };
            std::thread::sleep(wait);
        }
    });
}

/// True when a new version was put in place. `bad`: the one that didn't work here (don't fetch it again).
fn check(bad: &mut String) -> Result<bool> {
    let info = String::from_utf8(get(&format!("{FROM}Kinlink-XP.txt"), 1000)?)?;
    let (version, hash) = read_info(&info).context("the release's version file is damaged")?;
    let mine = std::env::var("KINLINK_XP_FAKE_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").into());
    if number(version) <= number(&mine) || *bad == hash {
        return Ok(false);
    }
    crate::plog!("update: getting {version}");
    let data = get(&format!("{FROM}Kinlink-XP.exe"), MAX)?;
    let got: String = Sha256::digest(&data).iter().map(|b| format!("{b:02x}")).collect();
    if got != hash {
        bail!("the download was damaged");
    }
    let exe = std::env::current_exe()?;
    if let Err(e) = put(&exe, &data) {
        *bad = hash.into();
        return Err(e);
    }
    crate::plog!("update: {version} is in place");
    Ok(true)
}

fn put(exe: &Path, data: &[u8]) -> Result<()> {
    let (new, old) = (exe.with_extension("new.exe"), exe.with_extension("old"));
    std::fs::write(&new, data).context("can't write next to the app")?;
    if let Err(e) = starts(&new) {
        let _ = std::fs::remove_file(&new);
        return Err(e.context("the new version doesn't start on this PC, keeping this one"));
    }
    let _ = std::fs::remove_file(&old);
    // Windows lets a running program be renamed, not overwritten.
    std::fs::rename(exe, &old).context("can't move the old version aside")?;
    if let Err(e) = std::fs::rename(&new, exe) {
        std::fs::rename(&old, exe).context("can't put the old version back")?;
        return Err(e).context("can't put the new version in place");
    }
    Ok(())
}

fn starts(exe: &Path) -> Result<()> {
    // No error boxes if it can't start (the new process inherits this).
    let before = unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    let child = Command::new(exe).arg("--selfcheck").spawn();
    unsafe { SetErrorMode(before) };
    let (mut child, t) = (child?, Instant::now());
    while t.elapsed() < Duration::from_secs(60) {
        if let Some(s) = child.try_wait()? {
            return if s.success() { Ok(()) } else { bail!("it ended with {s}") };
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = child.kill();
    let _ = child.wait();
    bail!("no answer")
}

/// Called as the very last thing, when the window is gone.
pub fn restart(hidden: bool) {
    let Ok(exe) = std::env::current_exe() else { return };
    let run = |e: &Path| Command::new(e).arg("--restarted").args(hidden.then_some("--minimized")).spawn();
    if let Err(e) = run(&exe) {
        crate::plog!("update: the new version didn't start ({e}), going back");
        let old = exe.with_extension("old");
        let _ = std::fs::remove_file(&exe);
        let _ = std::fs::rename(&old, &exe);
        let _ = run(&exe);
    }
}

fn read_info(s: &str) -> Option<(&str, &str)> {
    let (version, hash) = s.trim().split_once(' ')?;
    number(version)?;
    (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some((version, hash))
}

fn number(v: &str) -> Option<[u32; 3]> {
    let n: Vec<u32> = v.split('.').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    n.try_into().ok()
}

/// Windows XP's own HTTPS is too old for GitHub, so: the same TLS the friend network uses.
fn get(url: &str, max: usize) -> Result<Vec<u8>> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let cfg = Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let mut url = url.to_string();
    for _ in 0..5 {
        let (host, path) = url.strip_prefix("https://").and_then(|u| u.split_once('/')).context("not a secure address")?;
        let wait = Duration::from_secs(20);
        let addr = (host, 443).to_socket_addrs()?.find(|a| a.is_ipv4()).context("address not found")?;
        let sock = TcpStream::connect_timeout(&addr, wait)?;
        sock.set_read_timeout(Some(wait))?;
        sock.set_write_timeout(Some(wait))?;
        let mut s = rustls::StreamOwned::new(rustls::ClientConnection::new(cfg.clone(), host.to_string().try_into()?)?, sock);
        write!(s, "GET /{path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: kinlink-updater\r\nAccept: */*\r\nConnection: close\r\n\r\n")?;
        let (mut data, mut buf) = (Vec::new(), [0u8; 16384]);
        let (code, length, location, body) = loop {
            let n = s.read(&mut buf)?;
            data.extend_from_slice(&buf[..n]);
            if let Some(h) = head(&data) {
                break h;
            }
            if n == 0 || data.len() > 65536 {
                bail!("strange answer from {host}");
            }
        };
        match (code, location) {
            (301..=308, Some(to)) => url = to,
            (200, _) => {
                let length = length.filter(|l| *l <= max).context("strange size")?;
                data.drain(..body);
                while data.len() < length {
                    match s.read(&mut buf)? {
                        0 => bail!("the download stopped halfway"),
                        n => data.extend_from_slice(&buf[..n]),
                    }
                }
                data.truncate(length);
                return Ok(data);
            }
            _ => bail!("{host} answered {code}"),
        }
    }
    bail!("sent around in circles")
}

/// (status, content length, location, where the body starts) once the whole head is here.
fn head(d: &[u8]) -> Option<(u32, Option<usize>, Option<String>, usize)> {
    let end = d.windows(4).position(|w| w == b"\r\n\r\n")?;
    let h = String::from_utf8_lossy(&d[..end]);
    let mut lines = h.lines();
    let code = lines.next()?.split(' ').nth(1)?.parse().ok()?;
    let (mut length, mut location) = (None, None);
    for (k, v) in lines.filter_map(|l| l.split_once(':')) {
        match k.to_ascii_lowercase().as_str() {
            "content-length" => length = v.trim().parse().ok(),
            "location" => location = Some(v.trim().to_string()),
            _ => {}
        }
    }
    Some((code, length, location, end + 4))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_answers() {
        assert!(number("0.10.0") > number("0.9.9"));
        assert_eq!(number("0.3.x"), None);
        let h = "a".repeat(64);
        assert_eq!(read_info(&format!("0.3.1 {h}\r\n")), Some(("0.3.1", h.as_str())));
        assert_eq!(read_info("<html> not found"), None);
        assert_eq!(head(b"HTTP/1.1 200 OK\r\nCONTENT-Length: 5\r\n\r\nhello"), Some((200, Some(5), None, 38)));
        assert_eq!(head(b"HTTP/1.1 200 OK\r\nContent-Le"), None);
    }

    /// The real GitHub, with its redirects.
    #[test]
    #[ignore]
    fn download() {
        let d = get(&format!("{FROM}Kinlink-x86.exe"), 64 << 20).unwrap();
        assert!(d.starts_with(b"MZ") && d.len() > 1 << 20);
    }

    /// Only a program that starts may replace the app.
    #[test]
    fn swap() {
        let dir = std::env::temp_dir().join(format!("kinlink-swap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("app.exe");
        std::fs::write(&exe, b"old").unwrap();
        assert!(put(&exe, b"MZ not a program").is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing left behind");
        // A real program that ends with an error.
        let fails = std::fs::read("C:/Windows/System32/hostname.exe").unwrap();
        assert!(put(&exe, &fails).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
