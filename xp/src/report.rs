//! When something goes wrong on an old PC: say what, in a box that stays until
//! it was read, and in the log.
use crate::wide;
use std::ffi::c_void;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetUnhandledExceptionFilter(f: unsafe extern "system" fn(*const Pointers) -> i32) -> *mut c_void;
    fn GetModuleHandleW(name: *const u16) -> usize;
    fn GetVersion() -> u32;
    fn IsProcessorFeaturePresent(f: u32) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn MessageBoxW(wnd: *mut c_void, text: *const u16, title: *const u16, kind: u32) -> i32;
}

#[repr(C)]
struct Pointers {
    record: *const Record,
    context: *const u8,
}

#[repr(C)]
struct Record {
    code: u32,
    flags: u32,
    next: *const Record,
    address: usize,
    params: u32,
    info: [usize; 15],
}

/// Shows it in a box (which waits for OK), notes it in the log, then quits.
pub fn fatal(msg: &str) -> ! {
    let log = crate::applog::path().map(|p| p.display().to_string()).unwrap_or_default();
    let text = wide(&format!("{msg}\n\nPlease take a photo of this, or send this file:\n{log}"));
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), wide("Kinlink stopped").as_ptr(), 0x10) };
    crate::plog!("{msg}");
    std::process::exit(1)
}

/// Call after applog::init, which has its own panic hook.
pub fn init() {
    std::panic::set_hook(Box::new(|i| fatal(&format!("Error: {i}"))));
    unsafe {
        SetUnhandledExceptionFilter(crashed);
        let v = GetVersion();
        crate::plog!("Kinlink XP {}, Windows {}.{} build {}, SSE2 {}", env!("CARGO_PKG_VERSION"), v & 255, v >> 8 & 255, v >> 16, IsProcessorFeaturePresent(10));
    }
}

unsafe extern "system" fn crashed(p: *const Pointers) -> i32 {
    unsafe {
        let (r, base) = (&*(*p).record, GetModuleHandleW(std::ptr::null()));
        let mut s = format!("Crash {:08X} at {:X} (app starts at {base:X}) info {:X} {:X}\nCalled from:", r.code, r.address, r.info[0], r.info[1]);
        // Numbers on the stack that point into the app's code: enough to find the way there.
        let mut sp = ((*p).context.add(0xC4) as *const usize).read();
        let top: usize;
        std::arch::asm!("mov {}, fs:[4]", out(reg) top);
        let mut found = 0;
        while sp + 4 <= top && found < 24 {
            let v = (sp as *const usize).read();
            if (base + 0x1000..base + 0x200000).contains(&v) {
                s += &format!(" {:X}", v - base);
                found += 1;
            }
            sp += 4;
        }
        fatal(&s)
    }
}
