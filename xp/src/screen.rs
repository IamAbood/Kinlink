//! Screen capture with GDI, the only way XP has.
use crate::proto::Msg;
use anyhow::{Result, bail};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub struct Screen {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *const u8,
    /// Real screen size, and the (even) size of the pictures we make.
    pub screen: (i32, i32),
    pub size: (i32, i32),
    max_h: u32,
}

pub fn screen_size() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

/// Fits the screen into `max_h` lines (0 = as is), with the even sides H.264 needs.
fn fit((w, h): (i32, i32), max_h: u32) -> (i32, i32) {
    let (w2, h2) = if max_h > 0 && h > max_h as i32 { (w * max_h as i32 / h, max_h as i32) } else { (w, h) };
    (w2 & !1, h2 & !1)
}

impl Screen {
    pub fn new(max_h: u32) -> Result<Self> {
        let screen = screen_size();
        let size = fit(screen, max_h);
        if size.0 < 16 || size.1 < 16 {
            bail!("no screen");
        }
        unsafe {
            let dc = CreateCompatibleDC(None);
            let mut bi = BITMAPINFO::default();
            bi.bmiHeader = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: size.0, biHeight: -size.1, biPlanes: 1, biBitCount: 32, ..Default::default() };
            let mut bits = std::ptr::null_mut();
            let bmp = match CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(b) if !bits.is_null() => b,
                _ => {
                    let _ = DeleteDC(dc);
                    bail!("couldn't make a picture buffer");
                }
            };
            let old = SelectObject(dc, bmp.into());
            SetStretchBltMode(dc, HALFTONE);
            Ok(Self { dc, bmp, old, bits: bits as _, screen, size, max_h })
        }
    }

    /// The resolution or the wanted size changed: make a new one.
    pub fn stale(&self, max_h: u32) -> bool {
        self.max_h != max_h || screen_size() != self.screen
    }

    /// Takes a picture (BGRA, tightly packed), with the mouse cursor drawn in if asked.
    pub fn grab(&mut self, out: &mut Vec<u8>, cursor: bool) -> bool {
        let ((sw, sh), (w, h)) = (self.screen, self.size);
        unsafe {
            let src = GetDC(None);
            let rop = ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0); // CAPTUREBLT: see-through windows too
            let ok = if (w, h) == (sw & !1, sh & !1) { BitBlt(self.dc, 0, 0, w, h, Some(src), 0, 0, rop).is_ok() } else { StretchBlt(self.dc, 0, 0, w, h, Some(src), 0, 0, sw, sh, rop).as_bool() };
            ReleaseDC(None, src);
            if !ok {
                return false; // lock screen: try again later
            }
            let mut ci = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
            if cursor && GetCursorInfo(&mut ci).is_ok() && ci.flags == CURSOR_SHOWING {
                let mut ii = ICONINFO::default();
                if GetIconInfo(ci.hCursor.into(), &mut ii).is_ok() {
                    let x = (ci.ptScreenPos.x * w / sw) - ii.xHotspot as i32;
                    let y = (ci.ptScreenPos.y * h / sh) - ii.yHotspot as i32;
                    let _ = DrawIconEx(self.dc, x, y, ci.hCursor.into(), 0, 0, 0, None, DI_NORMAL);
                    let _ = DeleteObject(ii.hbmMask.into());
                    if !ii.hbmColor.is_invalid() {
                        let _ = DeleteObject(ii.hbmColor.into());
                    }
                }
            }
            let _ = GdiFlush();
            out.clear();
            out.extend_from_slice(std::slice::from_raw_parts(self.bits, (w * h * 4) as usize));
        }
        true
    }
}

/// The mouse cursor, for the friend's app to draw.
#[derive(Default)]
pub struct Cursor {
    shape: isize,
    version: u32,
    sent: Option<std::time::Instant>,
}

impl Cursor {
    /// The shape, if it's new, asked for, or 2 s old (a lost packet must not leave them without one).
    pub fn changed(&mut self, again: bool) -> Option<Msg> {
        let mut ci = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
        unsafe { GetCursorInfo(&mut ci).ok()? };
        let h = ci.hCursor.0 as isize;
        if h == 0 || (h == self.shape && !again && self.sent.is_some_and(|t| t.elapsed().as_secs() < 2)) {
            return None;
        }
        let (w, hh, hx, hy, rgba) = draw(ci.hCursor)?;
        if h != self.shape {
            (self.shape, self.version) = (h, self.version + 1);
        }
        self.sent = Some(std::time::Instant::now());
        Some(Msg::CursorShape { version: self.version, w: w as u16, h: hh as u16, hx: hx as u16, hy: hy as u16, rgba })
    }

    pub fn position(&self, (w, h): (i32, i32)) -> Msg {
        let mut ci = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
        let ok = unsafe { GetCursorInfo(&mut ci).is_ok() };
        Msg::CursorPos { x: ci.ptScreenPos.x as f32 / w as f32, y: ci.ptScreenPos.y as f32 / h as f32, visible: ok && ci.flags == CURSOR_SHOWING, version: self.version }
    }
}

/// (width, height, hotspot x, y, RGBA), cut down to the part that shows: fits in one packet.
fn draw(c: HCURSOR) -> Option<(usize, usize, usize, usize, Vec<u8>)> {
    const N: usize = 64;
    unsafe {
        let mut ii = ICONINFO::default();
        GetIconInfo(c.into(), &mut ii).ok()?;
        let _ = DeleteObject(ii.hbmMask.into());
        if !ii.hbmColor.is_invalid() {
            let _ = DeleteObject(ii.hbmColor.into());
        }
        let dc = CreateCompatibleDC(None);
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: N as i32, biHeight: -(N as i32), biPlanes: 1, biBitCount: 32, ..Default::default() };
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default();
        let mut on = [Vec::new(), Vec::new()];
        if !bits.is_null() {
            let old = SelectObject(dc, bmp.into());
            // Once on black and once on white: the difference tells how see-through each pixel is.
            for (out, back) in on.iter_mut().zip([0u8, 255]) {
                std::ptr::write_bytes(bits as *mut u8, back, N * N * 4);
                let _ = DrawIconEx(dc, 0, 0, c.into(), 0, 0, 0, None, DI_NORMAL);
                let _ = GdiFlush();
                out.extend_from_slice(std::slice::from_raw_parts(bits as *const u8, N * N * 4));
            }
            SelectObject(dc, old);
            let _ = DeleteObject(bmp.into());
        }
        let _ = DeleteDC(dc);
        (!on[1].is_empty()).then(|| cut(&on[0], &on[1], N, (ii.xHotspot as usize).min(N - 1), (ii.yHotspot as usize).min(N - 1)))
    }
}

/// `black` / `white`: the cursor drawn on each (BGRA, n x n).
fn cut(black: &[u8], white: &[u8], n: usize, hx: usize, hy: usize) -> (usize, usize, usize, usize, Vec<u8>) {
    let pixel = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * n + x) * 4;
        let (b, w) = (&black[i..i + 3], &white[i..i + 3]);
        if b[1] > w[1] {
            return [128, 128, 128, 255]; // inverts what's under it (the text cursor): grey shows on anything
        }
        let a = 255 - (w[1] - b[1]);
        let c = |v: u8| if a == 0 { 0 } else { (v as u32 * 255 / a as u32).min(255) as u8 };
        [c(b[2]), c(b[1]), c(b[0]), a]
    };
    let (mut x0, mut y0, mut x1, mut y1) = (hx, hy, hx, hy);
    for (x, y) in (0..n * n).map(|i| (i % n, i / n)).filter(|&(x, y)| pixel(x, y)[3] > 0) {
        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
    }
    let rgba = (y0..=y1).flat_map(|y| (x0..=x1).flat_map(move |x| pixel(x, y))).collect();
    (x1 - x0 + 1, y1 - y0 + 1, hx - x0, hy - y0, rgba)
}

impl Drop for Screen {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn cursor() {
        // 4x4: one red, one half see-through white, one inverting pixel; the rest is empty.
        let (mut b, mut w) = (vec![0u8; 64], vec![255u8; 64]);
        let mut set = |x: usize, y: usize, on_b: [u8; 3], on_w: [u8; 3]| {
            b[(y * 4 + x) * 4..][..3].copy_from_slice(&on_b);
            w[(y * 4 + x) * 4..][..3].copy_from_slice(&on_w);
        };
        set(1, 1, [0, 0, 255], [0, 0, 255]);
        set(2, 1, [128; 3], [255; 3]);
        set(1, 2, [255; 3], [0; 3]);
        let (cw, ch, hx, hy, px) = super::cut(&b, &w, 4, 1, 1);
        assert_eq!((cw, ch, hx, hy), (2, 2, 0, 0));
        assert_eq!(px, [255, 0, 0, 255, 255, 255, 255, 128, 128, 128, 128, 255, 0, 0, 0, 0]);
        // The real arrow: something shows, and it fits in one packet.
        use windows::Win32::UI::WindowsAndMessaging::{IDC_ARROW, LoadCursorW};
        let (cw, ch, _, _, px) = super::draw(unsafe { LoadCursorW(None, IDC_ARROW).unwrap() }).unwrap();
        println!("arrow {cw}x{ch}");
        assert!(cw > 5 && ch > 10 && px.len() == cw * ch * 4 && px.chunks(4).any(|p| p[3] == 255));
    }

    #[test]
    fn fits() {
        assert_eq!(super::fit((1024, 768), 0), (1024, 768));
        assert_eq!(super::fit((1366, 767), 1080), (1366, 766));
        assert_eq!(super::fit((1280, 1024), 720), (900, 720));
    }
}
