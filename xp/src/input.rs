//! A friend's mouse and keyboard, pressed on this PC (the small XP version of the app's input.rs).
//! Remembers what is held down, so leaving never leaves a key stuck.
use crate::proto::Input;
use std::collections::HashSet;
use std::ffi::c_void;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetForegroundWindow, SetCursorPos};

#[derive(Default)]
pub struct Hands {
    keys: HashSet<(u16, bool)>,
    buttons: HashSet<u8>,
    /// Since the last report: events sent, events Windows refused, and its last error.
    sent: u32,
    refused: u32,
    /// Only worked from a new thread.
    fresh: u32,
    error: u32,
    explained: u8,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> *mut c_void;
    fn SetThreadDesktop(d: *mut c_void) -> i32;
    fn CloseDesktop(d: *mut c_void) -> i32;
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 } } }
}

fn key(scan: u16, ext: bool, down: bool) -> INPUT {
    let mut flags = KEYEVENTF_SCANCODE;
    if ext {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } } }
}

fn button(b: u8, down: bool) -> Option<INPUT> {
    let (on, off, data) = match b {
        0 => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        1 => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        2 => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        3 | 4 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, b as i32 - 2),
        _ => return None,
    };
    Some(mouse(0, 0, data, if down { on } else { off }))
}

impl Hands {
    pub fn apply(&mut self, i: Input) {
        let ins = self.events(i);
        if std::env::var_os("KINLINK_XP_DRY").is_some() {
            return crate::plog!("INPUT {i:?} ({} events)", ins.len()); // testing: don't touch the real mouse
        }
        if !ins.is_empty() {
            self.press(&ins);
        }
    }

    /// Windows refuses input while another desktop is in front (screen saver, lock screen):
    /// move over to that one and try again.
    fn press(&mut self, ins: &[INPUT]) {
        const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
        let go = || unsafe { SendInput(ins, size_of::<INPUT>() as i32) == ins.len() as u32 };
        self.sent += 1;
        if go() {
            return;
        }
        self.error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
        unsafe {
            let d = OpenInputDesktop(0, 0, MAXIMUM_ALLOWED);
            if !d.is_null() {
                let moved = SetThreadDesktop(d) != 0;
                if moved && go() {
                    return; // `d` stays open: this thread lives on it now
                }
                if !moved {
                    CloseDesktop(d);
                }
            }
        }
        // Maybe it's only this thread: try from a fresh one, and with moves the plain way.
        let copy = ins.to_vec();
        if std::thread::spawn(move || unsafe { SendInput(&copy, size_of::<INPUT>() as i32) == copy.len() as u32 }).join().unwrap_or(false) {
            self.fresh += 1;
            return;
        }
        if let [i] = ins {
            let m = unsafe { i.Anonymous.mi };
            if i.r#type == INPUT_MOUSE && m.dwFlags == MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE {
                let (w, h) = crate::screen::screen_size();
                let _ = unsafe { SetCursorPos(m.dx * (w - 1) / 65535, m.dy * (h - 1) / 65535) };
            }
        }
        self.refused += 1;
        // At the first refusal, and once more after it has gone on for a while.
        if self.explained == 0 || (self.explained == 1 && self.refused > 50) {
            self.explained += 1;
            std::thread::spawn(|| crate::report::note(&crate::refused::explain()));
        }
    }

    /// What happened since the last call, for the log; and whether Windows is refusing input.
    pub fn report(&mut self) -> (String, Option<u32>) {
        let (n, bad, e) = (std::mem::take(&mut self.sent), std::mem::take(&mut self.refused), self.error);
        let mut name = [0u16; 64];
        let len = unsafe { GetClassNameW(GetForegroundWindow(), &mut name) }.max(0) as usize;
        let fresh = std::mem::take(&mut self.fresh);
        let line = format!("input: {n} sent, {fresh} by a new thread, {bad} refused (error {e}), held keys {:x?} buttons {:?}, in front: {}", self.keys, self.buttons, String::from_utf16_lossy(&name[..len]));
        (line, (bad > 0).then_some(e))
    }

    fn events(&mut self, i: Input) -> Vec<INPUT> {
        match i {
            // 0..65535 covers the main screen, which is the one we send.
            Input::MouseAbs { x, y } => {
                let at = |v: f32| (v.clamp(0.0, 1.0) * 65535.0).round() as i32;
                vec![mouse(at(x), at(y), 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE)]
            }
            Input::MouseRel { dx, dy } => vec![mouse(dx, dy, 0, MOUSEEVENTF_MOVE)],
            Input::Button { b, down } => {
                if down { self.buttons.insert(b) } else { self.buttons.remove(&b) };
                button(b, down).into_iter().collect()
            }
            // Sideways scrolling came after XP.
            Input::Wheel { dy, .. } if dy != 0 => vec![mouse(0, 0, dy, MOUSEEVENTF_WHEEL)],
            Input::Key { scan, ext, down } => {
                let ext = ext && scan != 0x36; // Right Shift arrives marked as extended, but isn't
                if down { self.keys.insert((scan, ext)) } else { self.keys.remove(&(scan, ext)) };
                vec![key(scan, ext, down)]
            }
            Input::ReleaseAll => {
                let mut v: Vec<INPUT> = self.keys.drain().map(|(s, e)| key(s, e, false)).collect();
                v.extend(self.buttons.drain().filter_map(|b| button(b, false)));
                v
            }
            // Programs can't press Ctrl+Alt+Del: Ctrl+Shift+Esc opens the Task Manager too.
            Input::CtrlAltDel => [(0x1D, true), (0x2A, true), (0x01, true), (0x01, false), (0x2A, false), (0x1D, false)].map(|(s, d)| key(s, false, d)).to_vec(),
            _ => Vec::new(),
        }
    }
}

/// However the session ends (even by an error), nothing stays pressed.
impl Drop for Hands {
    fn drop(&mut self) {
        self.apply(Input::ReleaseAll);
    }
}

#[cfg(test)]
#[test]
fn nothing_stays_pressed() {
    let mut h = Hands::default();
    for i in [Input::Key { scan: 0x1E, ext: false, down: true }, Input::Key { scan: 0x1D, ext: true, down: true }, Input::Key { scan: 0x1E, ext: false, down: false }, Input::Button { b: 1, down: true }] {
        assert_eq!(h.events(i).len(), 1);
    }
    let up = h.events(Input::ReleaseAll);
    assert_eq!(up.len(), 2);
    unsafe {
        let k = up[0].Anonymous.ki;
        assert_eq!((k.wScan, k.dwFlags), (0x1D, KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP));
        assert_eq!(up[1].Anonymous.mi.dwFlags, MOUSEEVENTF_RIGHTUP);
        let m = h.events(Input::MouseAbs { x: 1.0, y: 0.5 })[0].Anonymous.mi;
        assert_eq!((m.dx, m.dy), (65535, 32768));
        // Windows takes our events (a move of nothing, so the real mouse stays put).
        assert_eq!(SendInput(&[mouse(0, 0, 0, MOUSEEVENTF_MOVE)], size_of::<INPUT>() as i32), 1);
    }
    assert!(h.events(Input::ReleaseAll).is_empty());
}
