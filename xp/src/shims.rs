//! Our own versions of the Windows functions that Rust and the C runtime expect but XP doesn't
//! have. Each is published as the import symbol itself (`__imp__Name@bytes`), so the linker uses
//! it instead of importing from a DLL: one missing import and XP refuses to start the exe.
//! They are in use on every Windows, so testing anywhere tests them. check_imports.py finds gaps.
//!
//! No std locks, threads or allocation in here: std itself is built on these.
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicU32, Ordering::SeqCst};

/// Added to the PC's clock, in 0.1 microseconds (see clock.rs).
pub static CLOCK_SHIFT: AtomicI64 = AtomicI64::new(0);

type Ptr = *mut c_void;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(sec: Ptr, manual: i32, set: i32, name: *const u16) -> Ptr;
    fn SetEvent(h: Ptr) -> i32;
    fn CloseHandle(h: Ptr) -> i32;
    fn WaitForSingleObject(h: Ptr, ms: u32) -> u32;
    fn Sleep(ms: u32);
    fn SetLastError(e: u32);
    fn GetSystemTimeAsFileTime(t: Ptr);
    fn InitializeCriticalSectionAndSpinCount(cs: Ptr, spin: u32) -> i32;
    fn SetFilePointerEx(h: Ptr, to: i64, now: *mut i64, how: u32) -> i32;
    fn SetEndOfFile(h: Ptr) -> i32;
    fn GetModuleHandleA(name: *const u8) -> Ptr;
    fn GetProcAddress(m: Ptr, name: *const u8) -> Ptr;
    fn TlsAlloc() -> u32;
    fn TlsFree(i: u32) -> i32;
    fn TlsGetValue(i: u32) -> Ptr;
    fn TlsSetValue(i: u32, v: Ptr) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    /// RtlGenRandom, the system's secure random numbers.
    fn SystemFunction036(buf: *mut u8, len: u32) -> u8;
}

#[link(name = "ws2_32")]
unsafe extern "system" {
    fn WSASocketA(af: i32, ty: i32, proto: i32, info: Ptr, group: u32, flags: u32) -> usize;
}

const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_TIMEOUT: u32 = 1460;

macro_rules! import {
    ($($sym:literal, $slot:ident: $f:ident($($t:ty),*) $(-> $r:ty)?;)*) => {$(
        #[used]
        #[unsafe(export_name = $sym)]
        static $slot: unsafe extern "system" fn($($t),*) $(-> $r)? = $f;
    )*};
}

// 32-bit Windows puts one more _ in front of every name.
import! {
    "_imp__ProcessPrng@8", I0: process_prng(*mut u8, usize) -> i32;
    "_imp__BCryptGenRandom@16", I1: bcrypt_gen_random(Ptr, *mut u8, u32, u32) -> i32;
    "_imp__WaitOnAddress@16", I2: wait_on_address(*const c_void, *const c_void, usize, u32) -> i32;
    "_imp__WakeByAddressSingle@4", I3: wake_one(*const c_void);
    "_imp__WakeByAddressAll@4", I4: wake_all(*const c_void);
    "_imp__AcquireSRWLockExclusive@4", I5: srw_lock(*const AtomicU32);
    "_imp__ReleaseSRWLockExclusive@4", I6: srw_unlock(*const AtomicU32);
    "_imp__SleepConditionVariableSRW@16", I7: cv_sleep(*const AtomicU32, *const AtomicU32, u32, u32) -> i32;
    "_imp__WakeAllConditionVariable@4", I8: cv_wake_all(*const AtomicU32);
    "_imp__InitializeCriticalSectionEx@12", I9: init_cs(Ptr, u32, u32) -> i32;
    "_imp__GetSystemTimePreciseAsFileTime@4", I10: precise_time(Ptr);
    "_imp__SetFileInformationByHandle@16", I11: set_file_info(Ptr, u32, *const c_void, u32) -> i32;
    "_imp__GetFileInformationByHandleEx@16", I12: get_file_info(Ptr, u32, Ptr, u32) -> i32;
    "_imp__CreateWaitableTimerExW@16", I13: timer(Ptr, *const u16, u32, u32) -> Ptr;
    "_imp__IsThreadAFiber@0", I14: no_fiber() -> i32;
    "_imp__SetThreadStackGuarantee@4", I15: stack_guarantee(*mut u32) -> i32;
    "_imp__FlsAlloc@4", I16: fls_alloc(Option<FlsCallback>) -> u32;
    "_imp__FlsFree@4", I17: fls_free(u32) -> i32;
    "_imp__FlsGetValue@4", I18: fls_get(u32) -> Ptr;
    "_imp__FlsSetValue@8", I19: fls_set(u32, Ptr) -> i32;
    "_imp__ReadConsoleW@20", I21: read_console(Ptr, Ptr, u32, *mut u32, Ptr) -> i32;
    "_imp__WideCharToMultiByte@32", I22: to_utf8(u32, u32, Ptr, i32, Ptr, i32, Ptr, Ptr) -> i32;
    "_imp__CompareStringOrdinal@20", I23: compare_ordinal(*const u16, i32, *const u16, i32, i32) -> i32;
    "_imp__WSASocketW@24", I20: wsa_socket(i32, i32, i32, Ptr, u32, u32) -> usize;
}

// ---------------------------------------------------------------- random numbers

unsafe extern "system" fn process_prng(buf: *mut u8, len: usize) -> i32 {
    // Keys are made from this: never carry on without real random numbers.
    if len > 0 && unsafe { SystemFunction036(buf, len as u32) } == 0 {
        std::process::abort();
    }
    1
}

unsafe extern "system" fn bcrypt_gen_random(_alg: Ptr, buf: *mut u8, len: u32, _flags: u32) -> i32 {
    unsafe { process_prng(buf, len as usize) };
    0 // STATUS_SUCCESS
}

// ---------------------------------------------------------------- waiting on an address

/// A thread waiting for `addr`; lives on that thread's stack while it's in LIST.
struct Waiter {
    addr: *const c_void,
    event: Ptr,
    next: *mut Waiter,
    woken: bool,
}

static LIST_LOCK: AtomicBool = AtomicBool::new(false);
static LIST: AtomicPtr<Waiter> = AtomicPtr::new(null_mut());

struct Locked;

/// Held for a few instructions only. Sleep(0/1) lets the holder run on single-core PCs.
fn lock_list() -> Locked {
    let mut n = 0;
    while LIST_LOCK.swap(true, SeqCst) {
        n += 1;
        unsafe { Sleep((n > 20) as u32) };
    }
    Locked
}

impl Drop for Locked {
    fn drop(&mut self) {
        LIST_LOCK.store(false, SeqCst);
    }
}

unsafe fn same(a: *const c_void, b: *const c_void, size: usize) -> bool {
    unsafe {
        match size {
            1 => (a as *const u8).read_volatile() == *(b as *const u8),
            2 => (a as *const u16).read_volatile() == *(b as *const u16),
            4 => (a as *const u32).read_volatile() == *(b as *const u32),
            _ => (a as *const u64).read_volatile() == (b as *const u64).read_unaligned(),
        }
    }
}

unsafe extern "system" fn wait_on_address(addr: *const c_void, old: *const c_void, size: usize, ms: u32) -> i32 {
    unsafe {
        let event = CreateEventW(null_mut(), 0, 0, null());
        if event.is_null() {
            Sleep(1);
            return 1; // callers check again: waking up for nothing is allowed
        }
        let w = UnsafeCell::new(Waiter { addr, event, next: null_mut(), woken: false });
        let me = w.get();
        let guard = lock_list();
        if !same(addr, old, size) {
            drop(guard);
            CloseHandle(event);
            return 1;
        }
        (*me).next = LIST.load(SeqCst);
        LIST.store(me, SeqCst);
        drop(guard);

        WaitForSingleObject(event, ms);

        let guard = lock_list();
        let woken = (*me).woken;
        if !woken {
            remove(me);
        }
        drop(guard);
        CloseHandle(event);
        if !woken {
            SetLastError(ERROR_TIMEOUT);
        }
        woken as i32
    }
}

/// Takes `w` out of LIST (which must be locked).
unsafe fn remove(w: *mut Waiter) {
    unsafe {
        let head = LIST.load(SeqCst);
        if head == w {
            LIST.store((*w).next, SeqCst);
            return;
        }
        let mut p = head;
        while !p.is_null() {
            if (*p).next == w {
                (*p).next = (*w).next;
                return;
            }
            p = (*p).next;
        }
    }
}

unsafe fn wake(addr: *const c_void, all: bool) {
    unsafe {
        let _guard = lock_list();
        loop {
            // The list is newest first: the last match has waited longest.
            let (mut p, mut oldest) = (LIST.load(SeqCst), null_mut::<Waiter>());
            while !p.is_null() {
                if (*p).addr == addr {
                    oldest = p;
                }
                p = (*p).next;
            }
            if oldest.is_null() {
                return;
            }
            remove(oldest);
            (*oldest).woken = true;
            SetEvent((*oldest).event); // still open: its owner needs the lock before closing it
            if !all {
                return;
            }
        }
    }
}

unsafe extern "system" fn wake_one(addr: *const c_void) {
    unsafe { wake(addr, false) }
}

unsafe extern "system" fn wake_all(addr: *const c_void) {
    unsafe { wake(addr, true) }
}

unsafe fn wait_u32(a: *const AtomicU32, old: u32, ms: u32) -> i32 {
    unsafe { wait_on_address(a as _, &old as *const u32 as _, 4, ms) }
}

/// 0 = free, 1 = locked, 2 = locked and someone is waiting.
unsafe extern "system" fn srw_lock(l: *const AtomicU32) {
    unsafe {
        if (*l).compare_exchange(0, 1, SeqCst, SeqCst).is_ok() {
            return;
        }
        while (*l).swap(2, SeqCst) != 0 {
            wait_u32(l, 2, u32::MAX);
        }
    }
}

unsafe extern "system" fn srw_unlock(l: *const AtomicU32) {
    unsafe {
        if (*l).swap(0, SeqCst) == 2 {
            wake(l as _, false);
        }
    }
}

/// The condition variable is a counter that goes up with every wake.
unsafe extern "system" fn cv_sleep(cv: *const AtomicU32, l: *const AtomicU32, ms: u32, _flags: u32) -> i32 {
    unsafe {
        let seen = (*cv).load(SeqCst);
        srw_unlock(l);
        let ok = wait_u32(cv, seen, ms);
        srw_lock(l);
        if ok == 0 {
            SetLastError(ERROR_TIMEOUT);
        }
        ok
    }
}

unsafe extern "system" fn cv_wake_all(cv: *const AtomicU32) {
    unsafe {
        (*cv).fetch_add(1, SeqCst);
        wake(cv as _, true);
    }
}

unsafe extern "system" fn init_cs(cs: Ptr, spin: u32, _flags: u32) -> i32 {
    unsafe { InitializeCriticalSectionAndSpinCount(cs, spin) }
}

// ---------------------------------------------------------------- time, files, sockets

unsafe extern "system" fn precise_time(t: Ptr) {
    unsafe {
        GetSystemTimeAsFileTime(t);
        let t = t as *mut i64;
        t.write_unaligned(t.read_unaligned() + CLOCK_SHIFT.load(SeqCst));
    }
}

/// "Not supported": std falls back to a normal Sleep.
unsafe extern "system" fn timer(_: Ptr, _: *const u16, _: u32, _: u32) -> Ptr {
    unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
    null_mut()
}

/// Only what std needs to empty a file it's about to overwrite (allocation / end of file).
unsafe extern "system" fn set_file_info(h: Ptr, class: u32, info: *const c_void, _len: u32) -> i32 {
    unsafe {
        let mut at = 0;
        if matches!(class, 5 | 6) && SetFilePointerEx(h, 0, &mut at, 1) != 0 {
            let end = (info as *const i64).read_unaligned();
            let ok = SetFilePointerEx(h, end, null_mut(), 0) != 0 && SetEndOfFile(h) != 0;
            SetFilePointerEx(h, at, null_mut(), 0);
            return ok as i32;
        }
        SetLastError(ERROR_INVALID_PARAMETER);
        0
    }
}

unsafe extern "system" fn get_file_info(_: Ptr, _: u32, _: Ptr, _: u32) -> i32 {
    unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
    0
}

/// XP doesn't know WSA_FLAG_NO_HANDLE_INHERIT. We never start other programs, so it's not needed.
unsafe extern "system" fn wsa_socket(af: i32, ty: i32, proto: i32, info: Ptr, group: u32, flags: u32) -> usize {
    unsafe { WSASocketA(af, ty, proto, info, group, flags & !0x80) }
}

/// The real kernel32 function behind one of ours.
unsafe fn real(name: &std::ffi::CStr) -> Ptr {
    unsafe { GetProcAddress(GetModuleHandleA(c"kernel32.dll".as_ptr() as _), name.as_ptr() as _) }
}

/// std passes extra settings (for Ctrl+Z) that came after XP; documented there as "must be null".
unsafe extern "system" fn read_console(h: Ptr, buf: Ptr, n: u32, got: *mut u32, _control: Ptr) -> i32 {
    unsafe {
        let f: unsafe extern "system" fn(Ptr, Ptr, u32, *mut u32, Ptr) -> i32 = std::mem::transmute(real(c"ReadConsoleW"));
        f(h, buf, n, got, null_mut())
    }
}

/// Used to sort the names of environment variables when starting a program.
/// ponytail: ignores case for plain English letters only, which is what those names are.
unsafe extern "system" fn compare_ordinal(a: *const u16, an: i32, b: *const u16, bn: i32, no_case: i32) -> i32 {
    let text = |p: *const u16, n: i32| {
        let n = if n < 0 { (0..).take_while(|i| unsafe { *p.add(*i) } != 0).count() } else { n as usize };
        (0..n).map(move |i| match unsafe { *p.add(i) } {
            c @ 97..=122 if no_case != 0 => c - 32,
            c => c,
        })
    };
    text(a, an).cmp(text(b, bn)) as i32 + 2
}

/// XP fails on WC_ERR_INVALID_CHARS (0x80), which std uses for everything typed in the console.
unsafe extern "system" fn to_utf8(cp: u32, flags: u32, from: Ptr, n: i32, to: Ptr, cap: i32, default: Ptr, used: Ptr) -> i32 {
    unsafe {
        let f: unsafe extern "system" fn(u32, u32, Ptr, i32, Ptr, i32, Ptr, Ptr) -> i32 = std::mem::transmute(real(c"WideCharToMultiByte"));
        f(cp, flags & !0x80, from, n, to, cap, default, used)
    }
}

// ---------------------------------------------------------------- per-thread data

unsafe extern "system" fn no_fiber() -> i32 {
    0
}

unsafe extern "system" fn stack_guarantee(_: *mut u32) -> i32 {
    1
}

type FlsCallback = unsafe extern "system" fn(*const c_void);

/// Fls* = Tls* plus a cleanup callback when a thread ends. Entry = (slot + 1, callback).
static FLS: [(AtomicU32, AtomicPtr<c_void>); 32] = [const { (AtomicU32::new(0), AtomicPtr::new(null_mut())) }; 32];

unsafe extern "system" fn fls_alloc(cb: Option<FlsCallback>) -> u32 {
    unsafe {
        let i = TlsAlloc();
        if let (Some(cb), true) = (cb, i != u32::MAX) {
            for (slot, f) in &FLS {
                // MAX marks the entry as taken until its callback is in place.
                if slot.compare_exchange(0, u32::MAX, SeqCst, SeqCst).is_ok() {
                    f.store(cb as Ptr, SeqCst);
                    slot.store(i + 1, SeqCst);
                    break;
                }
            }
        }
        i
    }
}

unsafe extern "system" fn fls_free(i: u32) -> i32 {
    for (slot, _) in &FLS {
        let _ = slot.compare_exchange(i + 1, 0, SeqCst, SeqCst);
    }
    unsafe { TlsFree(i) }
}

unsafe extern "system" fn fls_get(i: u32) -> Ptr {
    unsafe { TlsGetValue(i) }
}

unsafe extern "system" fn fls_set(i: u32, v: Ptr) -> i32 {
    unsafe { TlsSetValue(i, v) }
}

/// Windows calls this when threads start and end.
#[used]
#[unsafe(link_section = ".CRT$XLY")]
static ON_THREAD: unsafe extern "system" fn(Ptr, u32, Ptr) = on_thread;

unsafe extern "system" fn on_thread(_: Ptr, reason: u32, _: Ptr) {
    const THREAD_DETACH: u32 = 3;
    if reason != THREAD_DETACH {
        return;
    }
    for (slot, f) in &FLS {
        let (i, f) = (slot.load(SeqCst), f.load(SeqCst));
        if i == 0 || i == u32::MAX || f.is_null() {
            continue;
        }
        unsafe {
            let v = TlsGetValue(i - 1);
            if !v.is_null() {
                TlsSetValue(i - 1, null_mut());
                std::mem::transmute::<Ptr, FlsCallback>(f)(v);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::time::{Duration, Instant};

    /// std's own locks run on our wait/wake here: many threads, nothing lost, nothing stuck.
    #[test]
    fn locks() {
        let m = Arc::new((Mutex::new(0u32), Condvar::new()));
        let t: Vec<_> = (0..8)
            .map(|_| {
                let m = m.clone();
                std::thread::spawn(move || {
                    for _ in 0..5000 {
                        *m.0.lock().unwrap() += 1;
                    }
                    m.1.notify_all();
                })
            })
            .collect();
        let g = m.1.wait_timeout_while(m.0.lock().unwrap(), Duration::from_secs(60), |n| *n < 40_000).unwrap().0;
        assert_eq!(*g, 40_000);
        drop(g);
        t.into_iter().for_each(|t| t.join().unwrap());
        let (_tx, rx) = mpsc::channel::<()>();
        let t0 = Instant::now();
        assert!(rx.recv_timeout(Duration::from_millis(80)).is_err());
        assert!(t0.elapsed() >= Duration::from_millis(75), "timeouts still wait");
    }

    /// The CRT-style lock and condition variable, used directly.
    #[test]
    fn srw() {
        static L: AtomicU32 = AtomicU32::new(0);
        static CV: AtomicU32 = AtomicU32::new(0);
        static N: AtomicU32 = AtomicU32::new(0);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..5000 {
                        unsafe { super::srw_lock(&L) };
                        N.store(N.load(SeqCst) + 1, SeqCst); // only right if the lock holds
                        unsafe { super::srw_unlock(&L) };
                    }
                    unsafe { super::cv_wake_all(&CV) };
                });
            }
            unsafe {
                super::srw_lock(&L);
                while N.load(SeqCst) < 20_000 {
                    super::cv_sleep(&CV, &L, 5000, 0);
                }
                super::srw_unlock(&L);
            }
        });
        assert_eq!(N.load(SeqCst), 20_000);
    }

    /// Thread-local destructors run when a thread ends.
    #[test]
    fn thread_end() {
        static GONE: AtomicU32 = AtomicU32::new(0);
        struct D;
        impl Drop for D {
            fn drop(&mut self) {
                GONE.fetch_add(1, SeqCst);
            }
        }
        thread_local!(static X: D = const { D });
        for _ in 0..3 {
            std::thread::spawn(|| X.with(|_| ())).join().unwrap();
        }
        assert_eq!(GONE.load(SeqCst), 3);
    }

    /// The flag XP refuses is gone: a lone surrogate would fail with it.
    #[test]
    fn utf8_flag() {
        let (from, mut to) = ([0x61u16, 0xD800], [0u8; 8]);
        let n = unsafe { super::to_utf8(65001, 0x80, from.as_ptr() as _, 2, to.as_mut_ptr() as _, 8, super::null_mut(), super::null_mut()) };
        assert!(n > 1 && to[0] == b'a');
    }

    /// Overwriting a file with something shorter leaves nothing of the old one.
    #[test]
    fn overwrite_and_random() {
        let p = std::env::temp_dir().join(format!("kinlink-xp-test-{}", std::process::id()));
        std::fs::write(&p, "a long first version").unwrap();
        std::fs::write(&p, "short").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "short");
        let _ = std::fs::remove_file(&p);
        assert_ne!(rand::random::<[u8; 32]>(), rand::random::<[u8; 32]>());
    }
}
