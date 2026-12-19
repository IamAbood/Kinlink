//! The window: plain Win32 drawing (GDI), so it costs nothing on a slow PC. Everything is painted
//! in one go by `Ui::paint`, which also lists the buttons it drew; only the text box is a real
//! Windows control. Closing the window hides it next to the clock.
use crate::crypto::{self, Identity, Pub};
use crate::signal::{Event, Friend, Sig, Signal};
use crate::{Request, Session, wide};
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering::SeqCst};
use std::time::Instant;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const W: i32 = 400;
const H: i32 = 580;
const PAD: i32 = 16;

// Not in the window features we use.
const EM_LIMITTEXT: u32 = 0xC5;
const WM_MOUSELEAVE: u32 = 0x2A3;

const WM_NEWS: u32 = WM_APP; // the friend network or the session has something
const WM_TRAY: u32 = WM_APP + 1;
pub const WM_SHOW: u32 = WM_APP + 2; // started a second time
const WM_ENTER: u32 = WM_APP + 3;
const WM_TAB: u32 = WM_APP + 4;

const M_OPEN: usize = 1;
const M_STOP: usize = 2;
const M_LOG: usize = 3;
const M_QUIT: usize = 4;

const fn rgb(c: u32) -> COLORREF {
    COLORREF((c & 0xFF) << 16 | (c & 0xFF00) | c >> 16)
}
// The app's dark look (native/src/theme.rs).
const BG: COLORREF = rgb(0x0B1020);
const CARD: COLORREF = rgb(0x121A2E);
const FIELD: COLORREF = rgb(0x1B2340);
const LINE: COLORREF = rgb(0x2A3557);
const TEXT: COLORREF = rgb(0xE8ECF8);
const MUTED: COLORREF = rgb(0x8E9AB9);
const ACCENT: COLORREF = rgb(0x6A5AF0);
const ACCENT_HOT: COLORREF = rgb(0x7C6CFF);
const ACCENT_BG: COLORREF = rgb(0x17163A);
const MINT: COLORREF = rgb(0x3DDC97);
const DANGER: COLORREF = rgb(0xFF9DB5);
const DANGER_BG: COLORREF = rgb(0x3A1426);

#[derive(Clone, PartialEq, Debug)]
enum Act {
    Start,
    Copy,
    Add,
    FriendYes(Pub),
    FriendNo(Pub),
    Control,
    Always,
    Watch,
    Deny,
    Stop,
    Auto(Pub),
    Remove(Pub, String),
    Cancel(String),
    Autostart,
}

/// What has to happen after the window's state is free again (these show windows of their own).
enum After {
    Nothing,
    AskRemove(Pub, String),
    Show,
}

#[derive(Clone, Copy, PartialEq)]
enum Look {
    Main,
    Plain,
    Danger,
    /// Text only.
    Quiet,
}

#[derive(Clone, Copy)]
enum Font {
    Title,
    Bold,
    Body,
    Small,
}

struct Ui {
    hwnd: HWND,
    edit: HWND,
    /// Where the text box should be (it follows the layout).
    edit_at: RECT,
    fonts: [HFONT; 4],
    sig: Option<Signal>,
    id: String,
    asking: Option<Request>,
    session: Arc<Session>,
    buttons: Vec<(RECT, Act)>,
    hover: Option<Act>,
    /// The button chosen with the Tab key.
    focus: Option<usize>,
    scroll: i32,
    said: Option<(String, Instant)>,
    autostart: bool,
    told_hidden: bool,
}

thread_local!(static UI: RefCell<Option<Ui>> = const { RefCell::new(None) });
thread_local!(static RESTART: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) });
static WINDOW: AtomicIsize = AtomicIsize::new(0);

/// Tells the window that something changed (any thread).
pub fn news() {
    let h = WINDOW.load(SeqCst);
    if h != 0 {
        let _ = unsafe { PostMessageW(Some(HWND(h as _)), WM_NEWS, WPARAM(0), LPARAM(0)) };
    }
}

/// None while the state is in use: a message that arrived in the middle of something.
fn with<T>(f: impl FnOnce(&mut Ui) -> T) -> Option<T> {
    UI.with(|u| u.try_borrow_mut().ok()?.as_mut().map(f))
}

fn rect(left: i32, top: i32, w: i32, h: i32) -> RECT {
    RECT { left, top, right: left + w, bottom: top + h }
}

fn inside(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

pub fn class_name() -> Vec<u16> {
    wide(&format!("KinlinkXP{}", std::env::var("KINLINK_XP_PROFILE").unwrap_or_default()))
}

/// Runs until the app quits. Some = start again (updated), hidden or not.
pub fn run(me: Option<Identity>, hidden: bool) -> Option<bool> {
    unsafe {
        let module = GetModuleHandleW(None).unwrap_or_default();
        let class = class_name();
        let icon = |size| LoadImageW(Some(module.into()), PCWSTR(1 as _), IMAGE_ICON, size, size, LR_DEFAULTCOLOR).map(|h| HICON(h.0)).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: module.into(),
            hIcon: icon(32),
            hIconSm: icon(16),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        let mut r = rect(0, 0, W, H);
        let _ = AdjustWindowRect(&mut r, style, false);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let (sw, sh) = crate::screen::screen_size();
        let made = CreateWindowExW(WINDOW_EX_STYLE(0), PCWSTR(class.as_ptr()), w!("Kinlink"), style, (sw - w) / 2, ((sh - h) / 2).max(0), w, h, None, None, Some(module.into()), None);
        let hwnd = match made {
            Ok(h) => h,
            Err(e) => crate::report::fatal(&format!("Couldn't open the window: {e}")),
        };
        WINDOW.store(hwnd.0 as isize, SeqCst);
        let edit = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), None, WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 0, 0, 10, 10, Some(hwnd), None, Some(module.into()), None).unwrap_or_default();
        let font = |px: i32, weight: FONT_WEIGHT| CreateFontW(-px, 0, 0, 0, weight.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Tahoma"));
        let fonts = [font(20, FW_BOLD), font(13, FW_BOLD), font(13, FW_NORMAL), font(11, FW_NORMAL)];
        SendMessageW(edit, WM_SETFONT, Some(WPARAM(fonts[2].0 as usize)), None);
        let mut ui = Ui {
            hwnd,
            edit,
            edit_at: RECT::default(),
            fonts,
            sig: None,
            id: String::new(),
            asking: None,
            session: Arc::default(),
            buttons: Vec::new(),
            hover: None,
            focus: None,
            scroll: 0,
            said: None,
            autostart: crate::settings::autostart(),
            told_hidden: hidden,
        };
        let first_run = me.is_none();
        if let Some(me) = me {
            ui.go_online(me);
        }
        ui.limit_edit();
        UI.with(|u| *u.borrow_mut() = Some(ui));
        tray(NIM_ADD, None);
        SetTimer(Some(hwnd), 1, 1000, None);
        if !hidden || first_run {
            show();
            let _ = SetFocus(Some(if first_run { edit } else { hwnd }));
        }
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            if m.message == WM_KEYDOWN && m.wParam.0 == VK_TAB.0 as usize {
                SendMessageW(hwnd, WM_TAB, None, None);
                continue;
            }
            if m.message == WM_KEYDOWN && m.wParam.0 == VK_RETURN.0 as usize {
                SendMessageW(hwnd, WM_ENTER, None, None);
                continue;
            }
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
    RESTART.take()
}

fn show() {
    let h = HWND(WINDOW.load(SeqCst) as _);
    unsafe {
        let _ = ShowWindow(h, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(h);
        let _ = InvalidateRect(Some(h), None, false);
    }
}

/// Text in a fixed space, cut to fit, with the ending zero Windows wants.
fn fixed<const N: usize>(s: &str) -> [u16; N] {
    let mut b = [0; N];
    b.iter_mut().zip(s.encode_utf16().take(N - 1)).for_each(|(b, c)| *b = c);
    b
}

/// The icon next to the clock; `say` shows a balloon (title, text).
fn tray(what: NOTIFY_ICON_MESSAGE, say: Option<(&str, &str)>) {
    unsafe {
        let module = GetModuleHandleW(None).unwrap_or_default();
        let mut d = NOTIFYICONDATAW {
            // XP only knows the structure without its last field.
            cbSize: (size_of::<NOTIFYICONDATAW>() - size_of::<HICON>()) as u32,
            hWnd: HWND(WINDOW.load(SeqCst) as _),
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: LoadImageW(Some(module.into()), PCWSTR(1 as _), IMAGE_ICON, 16, 16, LR_SHARED).map(|h| HICON(h.0)).unwrap_or_default(),
            ..Default::default()
        };
        d.szTip = fixed("Kinlink");
        if let Some((title, text)) = say {
            d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_INFO;
            d.dwInfoFlags = NIIF_INFO;
            d.szInfoTitle = fixed(title);
            d.szInfo = fixed(text);
        }
        let _ = Shell_NotifyIconW(what, &d);
    }
}

unsafe extern "system" fn window_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = (lp.0 as i16 as i32, (lp.0 >> 16) as i16 as i32);
    let act = |a: Act| after(with(|u| u.act(a)).unwrap_or(After::Nothing));
    unsafe {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(h, &mut ps);
                let moved = with(|u| u.draw(dc)).flatten();
                let _ = EndPaint(h, &ps);
                if let Some((edit, r)) = moved {
                    let _ = MoveWindow(edit, r.left, r.top, r.right - r.left, r.bottom - r.top, true);
                }
            }
            WM_ERASEBKGND => return LRESULT(1),
            WM_CTLCOLOREDIT => {
                let dc = HDC(wp.0 as _);
                SetTextColor(dc, TEXT);
                SetBkColor(dc, FIELD);
                SetDCBrushColor(dc, FIELD);
                return LRESULT(GetStockObject(DC_BRUSH).0 as isize);
            }
            WM_MOUSEMOVE => {
                with(|u| u.hover(x, y));
                let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut t);
            }
            WM_MOUSELEAVE => {
                with(|u| u.hover(-1, -1));
            }
            WM_LBUTTONDOWN => {
                let _ = SetFocus(Some(h));
                with(|u| u.focus = None);
            }
            WM_LBUTTONUP => {
                if let Some(a) = with(|u| u.buttons.iter().find(|(r, _)| inside(r, x, y)).map(|b| b.1.clone())).flatten() {
                    act(a);
                }
            }
            WM_MOUSEWHEEL => {
                with(|u| {
                    u.scroll = (u.scroll - ((wp.0 >> 16) as i16).signum() as i32).max(0);
                    u.redraw();
                });
            }
            WM_TAB => {
                if let Some(to) = with(|u| u.tab(GetKeyState(VK_SHIFT.0 as i32) < 0)) {
                    let _ = SetFocus(Some(to));
                }
            }
            WM_ENTER => {
                let a = with(|u| {
                    if GetFocus() == u.edit {
                        return Some(if u.sig.is_some() { Act::Add } else { Act::Start });
                    }
                    u.focus.and_then(|i| u.buttons.get(i)).map(|b| b.1.clone())
                });
                if let Some(a) = a.flatten() {
                    act(a);
                }
            }
            WM_KEYDOWN if wp.0 == VK_SPACE.0 as usize => {
                SendMessageW(h, WM_ENTER, None, None);
            }
            WM_NEWS => after(with(|u| u.news()).unwrap_or(After::Nothing)),
            WM_TIMER => {
                // Also looks for news: one could have come while the state was in use.
                after(with(|u| {
                    if u.said.as_ref().is_some_and(|s| s.1.elapsed().as_secs() >= 8) {
                        u.said = None;
                    }
                    u.news()
                }).unwrap_or(After::Nothing));
                // Updated: start again when nobody is connected or using the window.
                if crate::update::ready() && GetForegroundWindow() != h && with(|u| u.session.who().is_none() && u.asking.is_none()).unwrap_or(false) {
                    RESTART.set(Some(!IsWindowVisible(h).as_bool()));
                    quit(h);
                }
            }
            WM_TRAY => match lp.0 as u32 {
                WM_LBUTTONUP | NIN_BALLOONUSERCLICK => show(),
                WM_RBUTTONUP => menu(h),
                _ => {}
            },
            WM_SHOW => show(),
            WM_CLOSE => {
                let _ = ShowWindow(h, SW_HIDE);
                if with(|u| !std::mem::replace(&mut u.told_hidden, true)).unwrap_or(false) {
                    tray(NIM_MODIFY, Some(("Kinlink is still running", "Friends can still connect. Click this icon to open it, or right-click it to quit.")));
                }
            }
            WM_ENDSESSION if wp.0 != 0 => {
                with(|u| u.session.quit.store(true, SeqCst));
            }
            WM_DESTROY => PostQuitMessage(0),
            m if m != 0 && m == taskbar_made() => tray(NIM_ADD, None),
            _ => return DefWindowProcW(h, msg, wp, lp),
        }
    }
    LRESULT(0)
}

/// Explorer (re)started: the icon has to be added again. At a slow startup we can be first.
fn taskbar_made() -> u32 {
    thread_local!(static M: u32 = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) });
    M.with(|m| *m)
}

fn after(a: After) {
    match a {
        After::Nothing => {}
        After::Show => show(),
        After::AskRemove(p, name) => {
            let text = wide(&format!("Remove {name} from your friends?\nThey won't be able to connect any more."));
            let h = HWND(WINDOW.load(SeqCst) as _);
            if unsafe { MessageBoxW(Some(h), PCWSTR(text.as_ptr()), w!("Kinlink"), MB_YESNO | MB_ICONQUESTION) } == IDYES {
                with(|u| {
                    if let Some(s) = &u.sig {
                        s.remove(p);
                    }
                    u.redraw();
                });
            }
        }
    }
}

fn menu(h: HWND) {
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(m, MF_STRING, M_OPEN, w!("Open Kinlink"));
        if with(|u| u.session.who().is_some()).unwrap_or(false) {
            let _ = AppendMenuW(m, MF_STRING, M_STOP, w!("Disconnect"));
        }
        let _ = AppendMenuW(m, MF_STRING, M_LOG, w!("Open log"));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(m, MF_STRING, M_QUIT, w!("Quit"));
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = SetForegroundWindow(h); // or the menu wouldn't close when clicking elsewhere
        let pick = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.x, p.y, None, h, None).0 as usize;
        let _ = DestroyMenu(m);
        match pick {
            M_OPEN => show(),
            M_STOP => {
                with(|u| u.session.quit.store(true, SeqCst));
            }
            M_LOG => {
                if let Some(p) = crate::applog::path() {
                    let p = wide(&format!("\"{}\"", p.display()));
                    ShellExecuteW(None, None, w!("notepad.exe"), PCWSTR(p.as_ptr()), None, SW_SHOWNORMAL);
                }
            }
            M_QUIT => quit(h),
            _ => {}
        }
    }
}

fn quit(h: HWND) {
    let _ = unsafe { ShowWindow(h, SW_HIDE) };
    tray(NIM_DELETE, None);
    let got = with(|u| {
        u.session.quit.store(true, SeqCst);
        (u.sig.take(), u.session.clone())
    });
    if let Some((sig, session)) = got {
        // Give the session a moment to let go of every key they hold.
        for _ in 0..20 {
            if session.who().is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if let Some(s) = sig {
            s.shutdown();
        }
    }
    let _ = unsafe { DestroyWindow(h) };
}

impl Ui {
    fn redraw(&self) {
        let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
    }

    fn say(&mut self, s: impl Into<String>) {
        self.said = Some((s.into(), Instant::now()));
        self.redraw();
    }

    fn go_online(&mut self, me: Identity) {
        self.id = me.id();
        self.sig = Some(Signal::start(me, crate::settings::data_dir().map(|d| d.join("friends.json")), news));
    }

    /// A username is at most 20 letters; an ID is longer.
    fn limit_edit(&self) {
        let n = if self.sig.is_some() { 40 } else { 20 };
        unsafe { SendMessageW(self.edit, EM_LIMITTEXT, Some(WPARAM(n)), None) };
    }

    fn typed(&self) -> String {
        let mut b = [0u16; 64];
        let n = unsafe { GetWindowTextW(self.edit, &mut b) }.max(0) as usize;
        String::from_utf16_lossy(&b[..n]).trim().to_string()
    }

    fn tab(&mut self, back: bool) -> HWND {
        let n = self.buttons.len();
        // The text box counts as one more stop, after the last button.
        let at = self.focus.unwrap_or(n);
        let to = (at + if back { n } else { 1 }) % (n + 1);
        self.focus = (to < n).then_some(to);
        self.redraw();
        if to < n { self.hwnd } else { self.edit }
    }

    fn hover(&mut self, x: i32, y: i32) {
        let on = self.buttons.iter().find(|(r, _)| inside(r, x, y)).map(|b| b.1.clone());
        if on != self.hover {
            self.hover = on;
            self.redraw();
        }
    }

    /// Something arrived from the friend network, or a session started or ended.
    fn news(&mut self) -> After {
        let mut then = After::Nothing;
        let Some(sig) = self.sig.clone() else { return then };
        for e in sig.take_events() {
            match e {
                Event::IncomingConnect { from, req, eph, addrs } => {
                    let Some(f) = sig.friend(&from) else { continue };
                    let r = Request { from, name: f.name.clone(), req, eph, addrs };
                    if self.session.who().is_some() {
                        sig.send(&from, Sig::ConnectNo { req, reason: "already has someone connected".into() });
                    } else if allowed(&f) {
                        tray(NIM_MODIFY, Some(("Kinlink", &format!("{} is connecting to this PC", f.name))));
                        self.session.start(&sig, r, true);
                    } else if self.asking.as_ref().is_some_and(|a| a.from != from) {
                        sig.send(&from, Sig::ConnectNo { req, reason: "is answering someone else".into() });
                    } else {
                        tray(NIM_MODIFY, Some(("Kinlink", &format!("{} wants to connect", f.name))));
                        self.asking = Some(r);
                        then = After::Show;
                    }
                }
                Event::Cancelled { req, .. } if self.asking.as_ref().is_some_and(|r| r.req == req) => self.asking = None,
                Event::GuestConnect { from, name, req, .. } => sig.send_to(&name, &from, Sig::ConnectNo { req, reason: "can't use invite links (Windows XP)".into() }),
                Event::FriendRequest(id) => {
                    tray(NIM_MODIFY, Some(("Kinlink", &format!("{id} wants to be friends"))));
                    then = After::Show;
                }
                Event::Toast(m) => self.say(m),
                _ => {}
            }
        }
        if let Some(why) = self.session.ended() {
            self.say(why);
        }
        self.redraw();
        then
    }

    fn act(&mut self, a: Act) -> After {
        self.focus = None;
        if a == Act::Start {
            let name = self.typed();
            if !crypto::valid_new_name(&name) {
                self.say("Use 2 to 20 English letters or numbers, without spaces.");
                return After::Nothing;
            }
            let me = Identity::new(&name);
            let saved = me.save();
            self.go_online(me);
            self.clear_edit();
            self.limit_edit();
            self.say(if saved { "You're ready. Give your ID to a friend." } else { "Couldn't save your name: you'll be asked again next time." });
            return After::Nothing;
        }
        let Some(sig) = self.sig.clone() else { return After::Nothing };
        match a {
            Act::Start => {}
            Act::Copy => {
                let ok = copy(self.hwnd, &self.id);
                self.say(if ok { "ID copied." } else { "Couldn't copy it. Try again." });
            }
            Act::Add => match sig.add_friend(&self.typed()) {
                Ok(()) => {
                    self.clear_edit();
                    self.say("Request sent. They have to accept it.");
                }
                Err(e) => self.say(e),
            },
            Act::FriendYes(p) => {
                sig.accept(p);
                self.say("Friend added.");
            }
            Act::FriendNo(p) => sig.decline(p),
            Act::Control | Act::Always | Act::Watch | Act::Deny => {
                let Some(r) = self.asking.take() else { return After::Nothing };
                if a == Act::Always {
                    set_auto(&sig, r.from, true);
                }
                if a == Act::Deny {
                    sig.send(&r.from, Sig::ConnectNo { req: r.req, reason: "declined".into() });
                } else {
                    self.session.start(&sig, r, a != Act::Watch);
                }
            }
            Act::Stop => self.session.quit.store(true, SeqCst),
            Act::Auto(p) => {
                let on = !sig.friend(&p).is_some_and(|f| allowed(&f));
                set_auto(&sig, p, on);
            }
            Act::Remove(p, name) => return After::AskRemove(p, name),
            Act::Cancel(id) => sig.cancel_request(&id),
            Act::Autostart => match crate::settings::set_autostart(!self.autostart) {
                Ok(()) => self.autostart = !self.autostart,
                Err(e) => self.say(e),
            },
        }
        self.redraw();
        After::Nothing
    }

    fn clear_edit(&self) {
        let _ = unsafe { SetWindowTextW(self.edit, None) };
    }

    /// Draws to a picture first (no flicker). Returns where to move the text box, if it must move.
    fn draw(&mut self, dc: HDC) -> Option<(HWND, RECT)> {
        unsafe {
            let mem = CreateCompatibleDC(Some(dc));
            let bmp = CreateCompatibleBitmap(dc, W, H);
            let old = SelectObject(mem, bmp.into());
            SetBkMode(mem, TRANSPARENT);
            let was = self.edit_at;
            self.paint(mem);
            let _ = BitBlt(dc, 0, 0, W, H, Some(mem), 0, 0, SRCCOPY);
            SelectObject(mem, old);
            let _ = DeleteDC(mem);
            let _ = DeleteObject(bmp.into());
            (self.edit_at != was).then_some((self.edit, self.edit_at))
        }
    }

    fn fill(&self, dc: HDC, r: &RECT, fill: COLORREF, line: COLORREF, round: i32) {
        unsafe {
            SelectObject(dc, GetStockObject(DC_BRUSH));
            SelectObject(dc, GetStockObject(DC_PEN));
            SetDCBrushColor(dc, fill);
            SetDCPenColor(dc, line);
            let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, round, round);
        }
    }

    fn text(&self, dc: HDC, mut r: RECT, s: &str, font: Font, color: COLORREF, how: DRAW_TEXT_FORMAT) {
        unsafe {
            SelectObject(dc, self.fonts[font as usize].into());
            SetTextColor(dc, color);
            let mut s: Vec<u16> = s.encode_utf16().collect();
            let lines = if how.contains(DT_WORDBREAK) { DRAW_TEXT_FORMAT(0) } else { DT_SINGLELINE | DT_VCENTER };
            DrawTextW(dc, &mut s, &mut r, how | lines | DT_END_ELLIPSIS | DT_NOPREFIX);
        }
    }

    fn button(&mut self, dc: HDC, r: RECT, label: &str, look: Look, a: Act) {
        let hot = self.hover.as_ref() == Some(&a);
        let (fill, line, color) = match look {
            Look::Main if hot => (ACCENT_HOT, ACCENT_HOT, rgb(0xFFFFFF)),
            Look::Main => (ACCENT, ACCENT, rgb(0xFFFFFF)),
            Look::Plain => (if hot { LINE } else { FIELD }, LINE, TEXT),
            Look::Danger => (DANGER_BG, if hot { DANGER } else { DANGER_BG }, DANGER),
            Look::Quiet => (CARD, CARD, if hot { TEXT } else { MUTED }),
        };
        let line = if self.focus == Some(self.buttons.len()) { TEXT } else { line };
        self.fill(dc, &r, fill, line, 10);
        self.text(dc, r, label, if look == Look::Quiet { Font::Body } else { Font::Bold }, color, DT_CENTER);
        self.buttons.push((r, a));
    }

    /// The text box's frame, with a button to its right.
    fn input(&mut self, dc: HDC, y: i32, label: &str, a: Act) {
        let r = rect(PAD, y, W - 2 * PAD - 98, 34);
        self.fill(dc, &r, FIELD, LINE, 10);
        self.edit_at = rect(r.left + 10, r.top + 9, r.right - r.left - 20, 17);
        self.button(dc, rect(W - PAD - 90, y, 90, 34), label, Look::Main, a);
    }

    fn paint(&mut self, dc: HDC) {
        self.buttons.clear();
        let wide = W - 2 * PAD;
        unsafe {
            SetDCBrushColor(dc, BG);
            FillRect(dc, &rect(0, 0, W, H), HBRUSH(GetStockObject(DC_BRUSH).0));
            // The logo: two linked rings.
            SelectObject(dc, GetStockObject(NULL_BRUSH));
            for (x, c) in [(16, ACCENT_HOT), (30, MINT)] {
                let pen = CreatePen(PS_SOLID, 4, c);
                let old = SelectObject(dc, pen.into());
                let _ = Ellipse(dc, x, 17, x + 22, 39);
                SelectObject(dc, old);
                let _ = DeleteObject(pen.into());
            }
        }
        self.text(dc, rect(64, 12, 160, 32), "Kinlink", Font::Title, TEXT, DT_LEFT);
        let Some(sig) = self.sig.clone() else { return self.paint_welcome(dc) };

        let online = sig.online();
        self.text(dc, rect(W - PAD - 120, 12, 104, 32), if online { "Online" } else { "Connecting..." }, Font::Body, if online { MINT } else { MUTED }, DT_RIGHT);
        self.fill(dc, &rect(W - PAD - 10, 24, 9, 9), if online { MINT } else { MUTED }, BG, 9);

        // This PC's ID
        let mut y = 56;
        self.fill(dc, &rect(PAD, y, wide, 62), CARD, LINE, 14);
        self.text(dc, rect(PAD + 14, y + 9, 250, 16), "This PC's ID", Font::Small, MUTED, DT_LEFT);
        self.text(dc, rect(PAD + 14, y + 29, wide - 110, 20), &self.id, Font::Bold, TEXT, DT_LEFT);
        self.button(dc, rect(W - PAD - 84, y + 15, 72, 32), "Copy", Look::Plain, Act::Copy);
        y += 74;

        // Who is connected
        if let Some((name, control)) = self.session.who() {
            self.fill(dc, &rect(PAD, y, wide, 48), ACCENT_BG, ACCENT, 14);
            let what = if control { "controls this PC" } else { "sees this screen" };
            self.text(dc, rect(PAD + 14, y, wide - 130, 48), &format!("{name} {what}"), Font::Bold, TEXT, DT_LEFT);
            self.button(dc, rect(W - PAD - 106, y + 8, 96, 32), "Disconnect", Look::Danger, Act::Stop);
            y += 60;
        }

        // Questions
        if let Some(name) = self.asking.as_ref().map(|r| r.name.clone()) {
            self.fill(dc, &rect(PAD, y, wide, 124), ACCENT_BG, ACCENT, 14);
            self.text(dc, rect(PAD + 14, y + 8, wide - 28, 24), &format!("{name} wants to connect"), Font::Bold, TEXT, DT_LEFT);
            self.button(dc, rect(PAD + 14, y + 38, 164, 34), "Let them control", Look::Main, Act::Control);
            self.button(dc, rect(PAD + 186, y + 38, 168, 34), "Always allow them", Look::Plain, Act::Always);
            self.button(dc, rect(PAD + 14, y + 80, 164, 34), "Only watch", Look::Plain, Act::Watch);
            self.button(dc, rect(PAD + 186, y + 80, 168, 34), "No", Look::Danger, Act::Deny);
            y += 136;
        } else if let Some((id, p)) = sig.incoming().into_iter().next() {
            self.fill(dc, &rect(PAD, y, wide, 124), ACCENT_BG, ACCENT, 14);
            self.text(dc, rect(PAD + 14, y + 8, wide - 28, 22), &format!("{id} wants to be friends"), Font::Bold, TEXT, DT_LEFT);
            self.text(dc, rect(PAD + 14, y + 32, wide - 28, 20), &format!("Safety code:  {}", sig.safety_code(&p)), Font::Bold, MINT, DT_LEFT);
            self.text(dc, rect(PAD + 14, y + 52, wide - 28, 18), "It must be the same on their screen.", Font::Small, MUTED, DT_LEFT);
            self.button(dc, rect(PAD + 14, y + 80, 164, 34), "Accept", Look::Main, Act::FriendYes(p));
            self.button(dc, rect(PAD + 186, y + 80, 168, 34), "No", Look::Danger, Act::FriendNo(p));
            y += 136;
        }

        self.input(dc, y, "Add friend", Act::Add);
        y += 46;
        self.paint_friends(dc, &sig, y, H - 64);

        // Bottom line
        if let Some((s, _)) = &self.said {
            self.text(dc, rect(PAD, H - 60, wide, 20), s, Font::Body, MINT, DT_LEFT);
        }
        let tick = rect(PAD, H - 31, 15, 15);
        self.fill(dc, &tick, if self.autostart { ACCENT } else { FIELD }, if self.focus == Some(self.buttons.len()) { TEXT } else { LINE }, 4);
        if self.autostart {
            self.fill(dc, &rect(tick.left + 4, tick.top + 4, 7, 7), TEXT, TEXT, 2);
        }
        let color = if self.hover == Some(Act::Autostart) { TEXT } else { MUTED };
        self.text(dc, rect(PAD + 22, H - 34, 138, 20), "Start with Windows", Font::Body, color, DT_LEFT);
        self.buttons.push((rect(PAD, H - 34, 160, 22), Act::Autostart));
        self.text(dc, rect(W - PAD - 160, H - 34, 160, 20), concat!("version ", env!("CARGO_PKG_VERSION")), Font::Small, MUTED, DT_RIGHT);
    }

    fn paint_welcome(&mut self, dc: HDC) {
        let wide = W - 2 * PAD;
        self.text(dc, rect(PAD, 190, wide, 28), "Welcome to Kinlink", Font::Title, TEXT, DT_LEFT);
        self.text(dc, rect(PAD, 224, wide, 40), "Your friends will be able to see and control this PC, when you allow it. Pick a username:", Font::Body, MUTED, DT_LEFT | DT_WORDBREAK);
        self.input(dc, 274, "Start", Act::Start);
        if let Some((s, _)) = &self.said {
            self.text(dc, rect(PAD, 318, wide, 40), s, Font::Body, DANGER, DT_LEFT | DT_WORDBREAK);
        }
    }

    fn paint_friends(&mut self, dc: HDC, sig: &Signal, mut y: i32, bottom: i32) {
        const ROW: i32 = 52;
        let wide = W - 2 * PAD;
        let (friends, waiting) = (sig.friends(), sig.outgoing_info());
        let total = (friends.len() + waiting.len()) as i32;
        self.text(dc, rect(PAD, y, wide, 18), "Friends", Font::Small, MUTED, DT_LEFT);
        y += 22;
        if total == 0 {
            self.text(dc, rect(PAD, y, wide, 60), "Nobody yet. Give your ID to a friend, or type theirs above.", Font::Body, MUTED, DT_LEFT | DT_WORDBREAK);
            return;
        }
        let fit = ((bottom - y) / ROW).max(1);
        self.scroll = self.scroll.clamp(0, (total - fit).max(0));
        if total > fit {
            let shown = format!("{}-{} of {total}, scroll with the wheel", self.scroll + 1, (self.scroll + fit).min(total));
            self.text(dc, rect(PAD + 80, y - 22, wide - 80, 18), &shown, Font::Small, MUTED, DT_RIGHT);
        }
        for i in self.scroll..(self.scroll + fit).min(total) {
            self.fill(dc, &rect(PAD, y, wide, ROW - 6), CARD, LINE, 14);
            let name_at = rect(PAD + 30, y + 5, 190, 18);
            let small_at = rect(PAD + 30, y + 24, 196, 16);
            if let Some((f, online)) = friends.get(i as usize) {
                self.fill(dc, &rect(PAD + 12, y + 18, 9, 9), if *online { MINT } else { LINE }, CARD, 9);
                self.text(dc, name_at, &f.name, Font::Bold, TEXT, DT_LEFT);
                let auto = allowed(f);
                self.text(dc, small_at, if auto { "Can connect without asking" } else { "Has to ask to connect" }, Font::Small, if auto { MINT } else { MUTED }, DT_LEFT);
                self.button(dc, rect(W - PAD - 138, y + 8, 94, 30), if auto { "Make ask" } else { "Always allow" }, Look::Plain, Act::Auto(f.public));
                self.button(dc, rect(W - PAD - 38, y + 8, 30, 30), "X", Look::Quiet, Act::Remove(f.public, f.name.clone()));
            } else {
                let o = &waiting[i as usize - friends.len()];
                self.text(dc, name_at, &o.id, Font::Bold, TEXT, DT_LEFT);
                let code = o.code.as_ref().map_or("Looking for them...".into(), |c| format!("Asked. Safety code: {c}"));
                self.text(dc, small_at, &code, Font::Small, MUTED, DT_LEFT);
                self.button(dc, rect(W - PAD - 86, y + 8, 76, 30), "Cancel", Look::Plain, Act::Cancel(o.id.clone()));
            }
            y += ROW;
        }
    }
}

/// May connect and control without asking. (Older test versions had "always" for watching only:
/// that alone doesn't count.)
fn allowed(f: &Friend) -> bool {
    f.auto_connect && f.allow_mouse && f.allow_keyboard
}

fn set_auto(sig: &Signal, p: Pub, on: bool) {
    if let Some(mut f) = sig.friend(&p) {
        (f.auto_connect, f.allow_mouse, f.allow_keyboard) = (on, on, on);
        sig.update(f);
    }
}

fn copy(h: HWND, s: &str) -> bool {
    let s = wide(s);
    unsafe {
        if OpenClipboard(Some(h)).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let done = GlobalAlloc(GMEM_MOVEABLE, s.len() * 2).is_ok_and(|m| {
            let p = GlobalLock(m) as *mut u16;
            if p.is_null() {
                return false;
            }
            p.copy_from_nonoverlapping(s.as_ptr(), s.len());
            let _ = GlobalUnlock(m);
            SetClipboardData(13, Some(HANDLE(m.0))).is_ok() // 13 = Unicode text
        });
        let _ = CloseClipboard();
        done
    }
}
