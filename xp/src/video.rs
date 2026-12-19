//! H.264 for slow PCs: openh264, fed only with the rows of the screen that changed.
use anyhow::{Result, anyhow};
use openh264::OpenH264API;
use openh264::encoder::{BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, RateControlMode, UsageType};
use openh264::formats::YUVSlices;
use std::ops::Range;

pub struct Video {
    enc: Encoder,
    yuv: Vec<u8>,
    w: usize,
    h: usize,
}

/// The rows that differ between two pictures (all of them if the sizes differ); None = the same.
pub fn changed(a: &[u8], b: &[u8], row: usize) -> Option<Range<usize>> {
    if a.len() != b.len() {
        return Some(0..b.len() / row);
    }
    let differs = |(x, y): (&[u8], &[u8])| x != y;
    let first = a.chunks_exact(row).zip(b.chunks_exact(row)).position(differs)?;
    let last = a.chunks_exact(row).zip(b.chunks_exact(row)).rposition(differs)?;
    Some(first..last + 1)
}

impl Video {
    pub fn new(w: usize, h: usize, fps: u32, bps: u32) -> Result<Self> {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get()).min(4);
        let cfg = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bps))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .skip_frames(true)
            .complexity(Complexity::Low)
            .intra_frame_period(IntraFramePeriod::from_num_frames(0)) // keyframes only on request
            .num_threads(cores as u16);
        let enc = Encoder::with_api_config(OpenH264API::from_source(), cfg).map_err(|e| anyhow!("openh264: {e}"))?;
        Ok(Self { enc, yuv: vec![0; w * h * 3 / 2], w, h })
    }

    /// Takes over these rows of a new picture (BGRA, tightly packed, even sides).
    pub fn update(&mut self, bgra: &[u8], rows: Range<usize>) {
        let (w, h) = (self.w, self.h);
        let (ys, uv) = self.yuv.split_at_mut(w * h);
        let (us, vs) = uv.split_at_mut(w * h / 4);
        // BT.601, whole numbers only. Two rows at a time: colour is stored once per 2x2 pixels.
        for p in rows.start / 2..rows.end.div_ceil(2) {
            let (top, bottom) = bgra[p * 2 * w * 4..][..w * 8].split_at(w * 4);
            let (y0, y1) = ys[p * 2 * w..][..w * 2].split_at_mut(w);
            for (src, dst) in [(top, y0), (bottom, y1)] {
                for (c, y) in src.chunks_exact(4).zip(dst) {
                    *y = ((25 * c[0] as u32 + 129 * c[1] as u32 + 66 * c[2] as u32 + 4224) >> 8) as u8;
                }
            }
            let (u, v) = (&mut us[p * w / 2..][..w / 2], &mut vs[p * w / 2..][..w / 2]);
            for (((a, b), u), v) in top.chunks_exact(8).zip(bottom.chunks_exact(8)).zip(u).zip(v) {
                let sum = |i: usize| a[i] as i32 + a[i + 4] as i32 + b[i] as i32 + b[i + 4] as i32;
                let (b, g, r) = (sum(0), sum(1), sum(2));
                *u = ((112 * b - 74 * g - 38 * r + 131584) >> 10) as u8;
                *v = ((112 * r - 94 * g - 18 * b + 131584) >> 10) as u8;
            }
        }
    }

    /// (data, is keyframe); empty = the encoder skipped this one.
    pub fn encode(&mut self, key: bool) -> Result<(Vec<u8>, bool)> {
        if key {
            self.enc.force_intra_frame();
        }
        let (w, h) = (self.w, self.h);
        let (y, uv) = self.yuv.split_at(w * h);
        let (u, v) = uv.split_at(w * h / 4);
        let bs = self.enc.encode(&YUVSlices::new((y, u, v), (w, h), (w, w / 2, w / 2))).map_err(|e| anyhow!("encode: {e}"))?;
        let key = matches!(bs.frame_type(), FrameType::IDR | FrameType::I);
        Ok((bs.to_vec(), key))
    }

    pub fn set_bitrate(&mut self, bps: u32) {
        use openh264_sys2::{ENCODER_OPTION_BITRATE, SBitrateInfo, SPATIAL_LAYER_ALL};
        let mut info = SBitrateInfo { iLayer: SPATIAL_LAYER_ALL, iBitrate: bps as i32 };
        unsafe { self.enc.raw_api().set_option(ENCODER_OPTION_BITRATE, &mut info as *mut _ as *mut _) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::formats::YUVSource;

    /// Only the changed rows are sent on, and the friend still sees the right colours everywhere.
    #[test]
    fn changed_rows_arrive() {
        let (w, h) = (320usize, 240usize);
        let fill = |p: &mut [u8], c: [u8; 4]| p.chunks_exact_mut(4).for_each(|x| x.copy_from_slice(&c));
        let mut a = vec![0u8; w * h * 4];
        fill(&mut a, [200, 100, 50, 255]);
        let mut b = a.clone();
        fill(&mut b[101 * w * 4..140 * w * 4], [0, 0, 255, 255]); // a red band
        assert_eq!(changed(&a, &a, w * 4), None);
        assert_eq!(changed(&[], &a, w * 4), Some(0..h));
        let rows = changed(&a, &b, w * 4).unwrap();
        assert_eq!(rows, 101..140);

        let mut v = Video::new(w, h, 20, 4_000_000).unwrap();
        let mut dec = openh264::decoder::Decoder::new().unwrap();
        v.update(&a, 0..h);
        let (data, key) = v.encode(true).unwrap();
        assert!(key);
        dec.decode(&data).unwrap().unwrap();
        v.update(&b, rows);
        let mut got = [0; 4];
        for _ in 0..5 {
            let (data, _) = v.encode(false).unwrap();
            if let Ok(Some(f)) = dec.decode(&data) {
                let at = |x: usize, y: usize| f.y()[y * f.strides().0 + x] as i32;
                got = [at(160, 20), at(160, 120), f.u()[60 * f.strides().1 + 80] as i32, f.v()[60 * f.strides().2 + 80] as i32];
            }
        }
        // Blue-ish Y 99; red: Y 82, U 90, V 240.
        for (g, want) in got.iter().zip([99, 82, 90, 240]) {
            assert!((g - want).abs() <= 6, "{got:?}");
        }
    }

    /// cargo test --release speed -- --ignored --nocapture
    #[test]
    #[ignore]
    fn speed() {
        let mut s = crate::screen::Screen::new(0).unwrap();
        let (w, h) = (s.size.0 as usize, s.size.1 as usize);
        let mut v = Video::new(w, h, 20, 4_000_000).unwrap();
        let (mut now, mut last) = (Vec::new(), Vec::new());
        for (name, size) in [("whole screen", h), ("300 rows", 300), ("30 rows", 30)] {
            let (mut grab, mut rest) = (0.0, 0.0);
            for i in 0..30usize {
                let t = std::time::Instant::now();
                s.grab(&mut now, false);
                grab += t.elapsed().as_secs_f32();
                for y in 0..size {
                    for x in 0..w / 3 {
                        now[(y * w + x) * 4] = (x * y * 7 + i * 9) as u8;
                    }
                }
                let t = std::time::Instant::now();
                if let Some(r) = changed(&last, &now, w * 4) {
                    v.update(&now, r);
                }
                v.encode(i == 0).unwrap();
                rest += t.elapsed().as_secs_f32();
                std::mem::swap(&mut now, &mut last);
            }
            println!("{w}x{h}, {name} changing: capture {:.1} ms, rest {:.1} ms", grab * 1000. / 30., rest * 1000. / 30.);
        }
    }
}
