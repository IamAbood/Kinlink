//! Screen capture with GDI, the only way XP has.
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

    /// Takes a picture (BGRA, tightly packed) with the mouse cursor drawn in.
    pub fn grab(&mut self, out: &mut Vec<u8>) -> bool {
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
            if GetCursorInfo(&mut ci).is_ok() && ci.flags == CURSOR_SHOWING {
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
    fn fits() {
        assert_eq!(super::fit((1024, 768), 0), (1024, 768));
        assert_eq!(super::fit((1366, 767), 1080), (1366, 766));
        assert_eq!(super::fit((1280, 1024), 720), (900, 720));
    }
}
