//! Windows says "access denied" to our mouse and keyboard: find out who or what is behind it.
//! Goes to the log file only.
use std::ffi::c_void;
use windows::Win32::System::Diagnostics::ToolHelp::*;

type Ptr = *mut c_void;

#[link(name = "user32")]
unsafe extern "system" {
    fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> Ptr;
    fn CloseDesktop(d: Ptr) -> i32;
    fn GetThreadDesktop(thread: u32) -> Ptr;
    fn GetUserObjectInformationW(h: Ptr, what: i32, out: Ptr, size: u32, need: *mut u32) -> i32;
    fn BlockInput(on: i32) -> i32;
    fn SetCursorPos(x: i32, y: i32) -> i32;
    fn GetCursorPos(p: *mut [i32; 2]) -> i32;
    fn SendInput(n: u32, ins: *const c_void, size: i32) -> u32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn SetLastError(e: u32);
    fn GetLastError() -> u32;
}

/// Runs `f` and says what it returned and the error it left (0 = none).
fn call<T: std::fmt::Debug>(f: impl FnOnce() -> T) -> (T, String) {
    unsafe { SetLastError(0) };
    let r = f();
    let e = unsafe { GetLastError() };
    let s = format!("{r:?}, error {e}");
    (r, s)
}

fn desktop_name(d: Ptr) -> String {
    let mut b = [0u16; 64];
    let mut n = 0;
    let ok = unsafe { GetUserObjectInformationW(d, 2, b.as_mut_ptr() as _, 128, &mut n) } != 0;
    if ok { text(&b) } else { "?".into() }
}

fn text(b: &[u16]) -> String {
    String::from_utf16_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())])
}

/// DLLs other programs put into this one (security software does), and what's running.
fn others() -> (Vec<String>, Vec<String>) {
    let (mut dlls, mut programs) = (Vec::new(), Vec::new());
    unsafe {
        if let Ok(s) = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, 0) {
            let mut m = MODULEENTRY32W { dwSize: size_of::<MODULEENTRY32W>() as u32, ..Default::default() };
            let mut ok = Module32FirstW(s, &mut m).is_ok();
            while ok {
                dlls.push(text(&m.szModule));
                ok = Module32NextW(s, &mut m).is_ok();
            }
            let _ = windows::Win32::Foundation::CloseHandle(s);
        }
        if let Ok(s) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut p = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut ok = Process32FirstW(s, &mut p).is_ok();
            while ok {
                programs.push(text(&p.szExeFile));
                ok = Process32NextW(s, &mut p).is_ok();
            }
            let _ = windows::Win32::Foundation::CloseHandle(s);
        }
    }
    programs.sort();
    programs.dedup();
    (dlls, programs)
}

pub fn explain() -> String {
    unsafe {
        let (d, open) = call(|| OpenInputDesktop(0, 0, 0x0200_0000));
        let names = format!("input desktop {:?} ({open}), ours {:?}", desktop_name(d), desktop_name(GetThreadDesktop(GetCurrentThreadId())));
        if !d.is_null() {
            CloseDesktop(d);
        }
        // A function that starts with a jump was taken over by other software.
        let start = std::slice::from_raw_parts(SendInput as *const () as *const u8, 8);
        let mut at = [0i32; 2];
        GetCursorPos(&mut at);
        let (_, set) = call(|| SetCursorPos(at[0], at[1]));
        let (_, block) = call(|| BlockInput(0));
        let (dlls, programs) = others();
        format!("refused: {names}\n  SendInput starts {start:02x?}; SetCursorPos {set}; BlockInput off {block}\n  in our app: {}\n  running: {}", dlls.join(" "), programs.join(" "))
    }
}

#[cfg(test)]
#[test]
fn explains() {
    let s = explain();
    println!("{s}");
    assert!(s.contains("\"Default\"") && s.to_lowercase().contains("user32.dll") && s.contains("explorer.exe"), "{s}");
}
