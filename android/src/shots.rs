//! The last picture of each PC, for the home screen: small, and only in this app's own storage.
//! No dependencies, so its tests run on the PC: `rustc --edition 2024 --test src/shots.rs`.
use std::path::Path;

/// Width of a kept picture (a card on the home screen is about this many pixels wide).
const W: usize = 720;

/// A small RGB copy of an I420 picture (BT.601 limited, like the video shader).
pub fn thumb(w: usize, h: usize, y: &[u8], u: &[u8], v: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    let (cw, ch) = (w / 2, h / 2);
    if cw == 0 || ch == 0 || y.len() < w * h || u.len() < cw * ch || v.len() < cw * ch {
        return None;
    }
    let tw = W.min(w);
    let th = (h * tw / w).max(1);
    let mut out = Vec::with_capacity(tw * th * 3);
    for ty in 0..th {
        let (y0, y1) = (ty * h / th, ((ty + 1) * h / th).max(ty * h / th + 1).min(h));
        for tx in 0..tw {
            let (x0, x1) = (tx * w / tw, ((tx + 1) * w / tw).max(tx * w / tw + 1).min(w));
            // Average the brightness: skipping pixels makes small text look broken.
            let sum: u32 = (y0..y1).flat_map(|r| &y[r * w + x0..r * w + x1]).map(|p| *p as u32).sum();
            let l = 1.164 * (sum as f32 / ((y1 - y0) * (x1 - x0)) as f32 - 16.0);
            let c = (y0 / 2).min(ch - 1) * cw + (x0 / 2).min(cw - 1);
            let (cu, cv) = (u[c] as f32 - 128.0, v[c] as f32 - 128.0);
            for p in [l + 1.596 * cv, l - 0.392 * cu - 0.813 * cv, l + 2.017 * cu] {
                out.push(p.round().clamp(0.0, 255.0) as u8);
            }
        }
    }
    Some((tw, th, out))
}

pub fn save(file: &Path, w: usize, h: usize, rgb: &[u8]) -> std::io::Result<()> {
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut data = Vec::with_capacity(4 + rgb.len());
    data.extend_from_slice(&(w as u16).to_le_bytes());
    data.extend_from_slice(&(h as u16).to_le_bytes());
    data.extend_from_slice(rgb);
    std::fs::write(file, data)
}

/// None if there is no picture, or only part of one (the app was killed while saving).
pub fn load(file: &Path) -> Option<(usize, usize, Vec<u8>)> {
    let mut data = std::fs::read(file).ok()?;
    let head: [u8; 4] = data.get(..4)?.try_into().ok()?;
    let (w, h) = (u16::from_le_bytes([head[0], head[1]]) as usize, u16::from_le_bytes([head[2], head[3]]) as usize);
    data.drain(..4);
    (w > 0 && h > 0 && data.len() == w * h * 3).then_some((w, h, data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_and_size() {
        // R=50 G=100 B=200 in BT.601 limited.
        let (w, h) = (1920, 1080);
        let (tw, th, rgb) = thumb(w, h, &vec![99; w * h], &vec![182; w * h / 4], &vec![96; w * h / 4]).unwrap();
        assert_eq!((tw, th, rgb.len()), (720, 405, 720 * 405 * 3));
        for (got, want) in rgb[..3].iter().zip([50i32, 100, 200]) {
            assert!((*got as i32 - want).abs() <= 8, "{:?}", &rgb[..3]);
        }
        // Smaller than a card, odd sizes, and planes that are too short.
        assert_eq!(thumb(5, 3, &[16; 15], &[128; 2], &[128; 2]).unwrap().2, vec![0; 45]);
        assert!(thumb(4, 4, &[0; 15], &[0; 4], &[0; 4]).is_none());
        assert!(thumb(0, 0, &[], &[], &[]).is_none());
    }

    #[test]
    fn keeps_whole_files_only() {
        let f = std::env::temp_dir().join(format!("kinlink-shot-{}", std::process::id())).join("a.rgb");
        assert!(load(&f).is_none());
        save(&f, 2, 1, &[1, 2, 3, 4, 5, 6]).unwrap();
        assert_eq!(load(&f), Some((2, 1, vec![1, 2, 3, 4, 5, 6])));
        std::fs::write(&f, [2, 0, 1, 0, 9]).unwrap();
        assert!(load(&f).is_none());
        std::fs::remove_dir_all(f.parent().unwrap()).unwrap();
    }
}
