//! Hardware H.264 encoder through Media Foundation (NVENC / AMF / QuickSync expose themselves as async MFTs).
use crate::codec::{Frame, VideoEncoder};
use anyhow::{bail, Context, Result};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Foundation::{HANDLE, LUID};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4, IDXGIResource1, DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4};

fn var_u32(v: u32) -> VARIANT {
    VARIANT { Anonymous: VARIANT_0 { Anonymous: ManuallyDrop::new(VARIANT_0_0 { vt: VT_UI4, wReserved1: 0, wReserved2: 0, wReserved3: 0, Anonymous: VARIANT_0_0_0 { ulVal: v } }) } }
}

fn var_bool(v: bool) -> VARIANT {
    let b = windows::Win32::Foundation::VARIANT_BOOL(if v { -1 } else { 0 });
    VARIANT { Anonymous: VARIANT_0 { Anonymous: ManuallyDrop::new(VARIANT_0_0 { vt: VT_BOOL, wReserved1: 0, wReserved2: 0, wReserved3: 0, Anonymous: VARIANT_0_0_0 { boolVal: b } }) } }
}

pub struct HwEncoder {
    mft: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Option<ICodecAPI>,
    w: usize,
    h: usize,
    fps: u32,
    frame_no: i64,
    need_input: u32,
    provides_samples: bool,
    out_size: u32,
    seq_header: Vec<u8>,
    name: String,
    /// Set when the encoder reads frames straight from the capture GPU (no copies through RAM).
    gpu: Option<GpuInput>,
    _mgr: Option<IMFDXGIDeviceManager>,
}

/// Scales and converts pictures on the GPU: BGRA to NV12 for encoding, or the other way for showing.
struct Converter {
    video: ID3D11VideoDevice,
    ctx: ID3D11VideoContext,
    penum: ID3D11VideoProcessorEnumerator,
    proc_: ID3D11VideoProcessor,
    size: (usize, usize),
}

/// Feeds an encoder on the capture's GPU.
struct GpuInput {
    conv: Converter,
    /// Used in turn: the encoder may still be reading the previous one.
    ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
}

/// Lets Media Foundation share this Direct3D device.
unsafe fn device_manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager> {
    let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
    let (mut token, mut mgr) = (0, None);
    MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
    let mgr = mgr.context("no device manager")?;
    mgr.ResetDevice(device, token)?;
    Ok(mgr)
}

impl Converter {
    /// `to_rgb`: NV12 to BGRA, cutting the padding off; else BGRA to NV12.
    unsafe fn new(device: &ID3D11Device, src: (usize, usize), w: usize, h: usize, fps: u32, to_rgb: bool) -> Result<Self> {
        let video: ID3D11VideoDevice = device.cast()?;
        let ctx: ID3D11VideoContext = device.GetImmediateContext()?.cast()?;
        let rate = DXGI_RATIONAL { Numerator: fps, Denominator: 1 };
        let penum = video.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: src.0 as u32,
            InputHeight: src.1 as u32,
            OutputFrameRate: rate,
            OutputWidth: w as u32,
            OutputHeight: h as u32,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        })?;
        let proc_ = video.CreateVideoProcessor(&penum, 0)?;
        // Full-range RGB on one side, BT.601 limited on the other: the same colors as bgra_to_nv12.
        let (rgb, yuv) = (D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 }, D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 4 });
        ctx.VideoProcessorSetStreamColorSpace(&proc_, 0, if to_rgb { &yuv } else { &rgb });
        ctx.VideoProcessorSetOutputColorSpace(&proc_, if to_rgb { &rgb } else { &yuv });
        ctx.VideoProcessorSetStreamFrameFormat(&proc_, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        ctx.VideoProcessorSetStreamAutoProcessingMode(&proc_, 0, false); // no driver "enhancements"
        // Odd source sizes: the encoder drops the last row/column, as the RAM path does.
        if to_rgb || (w, h) == (src.0 & !1, src.1 & !1) {
            let r = windows::Win32::Foundation::RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
            ctx.VideoProcessorSetStreamSourceRect(&proc_, 0, true, Some(&r));
        }
        Ok(Self { video, ctx, penum, proc_, size: (w, h) })
    }

    unsafe fn target(&self, device: &ID3D11Device, format: DXGI_FORMAT, bind: u32, misc: u32) -> Result<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: self.size.0 as u32,
            Height: self.size.1 as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32 | bind,
            CPUAccessFlags: 0,
            MiscFlags: misc,
        };
        let (mut t, mut v) = (None, None);
        device.CreateTexture2D(&desc, None, Some(&mut t))?;
        let t = t.context("no texture")?;
        let vd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC { ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D, ..Default::default() };
        self.video.CreateVideoProcessorOutputView(&t, &self.penum, &vd, Some(&mut v))?;
        Ok((t, v.context("no output view")?))
    }

    unsafe fn run(&self, tex: &ID3D11Texture2D, slice: u32, out: &ID3D11VideoProcessorOutputView) -> Result<()> {
        let mut vd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC { ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D, ..Default::default() };
        vd.Anonymous.Texture2D.ArraySlice = slice;
        let mut view = None;
        self.video.CreateVideoProcessorInputView(tex, &self.penum, &vd, Some(&mut view))?;
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM { Enable: true.into(), pInputSurface: ManuallyDrop::new(view), ..Default::default() };
        let r = self.ctx.VideoProcessorBlt(&self.proc_, out, 0, std::slice::from_ref(&stream));
        ManuallyDrop::drop(&mut stream.pInputSurface);
        Ok(r?)
    }
}

impl GpuInput {
    unsafe fn new(device: &ID3D11Device, src: (usize, usize), w: usize, h: usize, fps: u32) -> Result<Self> {
        let conv = Converter::new(device, src, w, h, fps, false)?;
        let ring = (0..4).map(|_| conv.target(device, DXGI_FORMAT_NV12, 0, 0)).collect::<Result<_>>()?;
        Ok(Self { conv, ring, next: 0 })
    }

    unsafe fn convert(&mut self, tex: &ID3D11Texture2D) -> Result<&ID3D11Texture2D> {
        self.next = (self.next + 1) % self.ring.len();
        let (out, view) = &self.ring[self.next];
        self.conv.run(tex, 0, view)?;
        Ok(out)
    }
}

/// The graphics card our window draws with (its LUID), when it can take decoded pictures directly.
/// 0 = it can't: the decoder copies them to memory instead.
pub static SCREEN_GPU: AtomicI64 = AtomicI64::new(0);

/// Tests that decode take turns: one of them changes SCREEN_GPU.
#[cfg(test)]
pub static TEST_TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A finished BGRA picture on the graphics card that the window's renderer can open (render.rs).
pub struct GpuTex {
    pub id: u64,
    pub handle: HANDLE,
    pub w: usize,
    pub h: usize,
    tex: ID3D11Texture2D,
    view: ID3D11VideoProcessorOutputView,
    device: ID3D11Device,
}

// The device is multithread-protected (device_manager).
unsafe impl Send for GpuTex {}
unsafe impl Sync for GpuTex {}

impl GpuTex {
    unsafe fn new(device: &ID3D11Device, conv: &Converter) -> Result<Self> {
        static ID: AtomicU64 = AtomicU64::new(1);
        let misc = D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0;
        let (tex, view) = conv.target(device, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_SHADER_RESOURCE.0 as u32, misc as u32)?;
        let handle = tex.cast::<IDXGIResource1>()?.CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0, None)?;
        Ok(Self { id: ID.fetch_add(1, SeqCst), handle, w: conv.size.0, h: conv.size.1, tex, view, device: device.clone() })
    }

    /// Copies the picture to memory (screenshots).
    pub fn read_bgra(&self) -> Result<Vec<u8>> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            self.tex.GetDesc(&mut desc);
            let sd = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, MiscFlags: 0, ..desc };
            let mut t = None;
            self.device.CreateTexture2D(&sd, None, Some(&mut t))?;
            let t = t.context("no texture")?;
            let ctx = self.device.GetImmediateContext()?;
            ctx.CopyResource(&t, &self.tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&t, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let mut out = Vec::with_capacity(self.w * self.h * 4);
            for r in 0..self.h {
                out.extend_from_slice(std::slice::from_raw_parts((m.pData as *const u8).add(r * m.RowPitch as usize), self.w * 4));
            }
            ctx.Unmap(&t, 0);
            Ok(out)
        }
    }
}

impl Drop for GpuTex {
    fn drop(&mut self) {
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.handle) };
    }
}

/// Turns decoded pictures into GpuTex.
struct Direct {
    conv: Converter,
    src: (u32, u32),
    /// Reused once nobody else (window, screenshots) holds them.
    ring: Vec<Arc<GpuTex>>,
    /// One pixel in memory, to wait for the GPU with.
    pixel: ID3D11Texture2D,
}

// MFT is created and used on one thread at a time (MTA); moving it between threads is fine.
unsafe impl Send for HwEncoder {}

fn set_attr_size(t: &IMFMediaType, key: &GUID, a: u32, b: u32) -> windows::core::Result<()> {
    unsafe { t.SetUINT64(key, ((a as u64) << 32) | b as u64) }
}

impl HwEncoder {
    pub fn new(w: usize, h: usize, fps: u32, bps: u32) -> Result<Self> {
        Self::open(None, w, h, fps, bps)
    }

    /// Encoder fed with `encode_texture` from textures of size `src` on this device; scales to w x h.
    pub fn new_gpu(device: &ID3D11Device, src: (usize, usize), w: usize, h: usize, fps: u32, bps: u32) -> Result<Self> {
        Self::open(Some((device, src)), w, h, fps, bps)
    }

    fn open(gpu: Option<(&ID3D11Device, (usize, usize))>, w: usize, h: usize, fps: u32, bps: u32) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup")?;

            let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
            let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
            let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut list,
                &mut count,
            )
            .context("MFTEnumEx")?;
            let activates: Vec<IMFActivate> = (0..count as usize).filter_map(|i| (*list.add(i)).take()).collect();
            CoTaskMemFree(Some(list as _));

            let mut last_err = anyhow::anyhow!("no hardware H.264 encoder found");
            for act in activates {
                let mut name = String::from("hardware encoder");
                let mut buf = [0u16; 256];
                let mut len = 0;
                if act.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut len)).is_ok() {
                    name = String::from_utf16_lossy(&buf[..len as usize]);
                }
                match Self::setup(&act, gpu, w, h, fps, bps, name.clone()) {
                    Ok(e) => return Ok(e),
                    Err(e) => last_err = e.context(name),
                }
            }
            Err(last_err)
        }
    }

    unsafe fn setup(act: &IMFActivate, gpu: Option<(&ID3D11Device, (usize, usize))>, w: usize, h: usize, fps: u32, bps: u32, name: String) -> Result<Self> {
        let mft: IMFTransform = act.ActivateObject()?;
        let attrs = mft.GetAttributes()?;
        attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).context("async unlock")?;
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        let mut _mgr = None;
        let gpu = match gpu {
            Some((device, src)) => {
                let g = GpuInput::new(device, src, w, h, fps).context("GPU conversion")?;
                // Fails when the encoder belongs to another GPU; the next one is tried then.
                let mgr = _mgr.insert(device_manager(device)?);
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize).context("encoder can't use the screen's GPU")?;
                Some(g)
            }
            None => None,
        };

        // Before SetOutputType: later the encoder says OK to these and ignores them.
        let codec: Option<ICodecAPI> = mft.cast().ok();
        if let Some(c) = &codec {
            let set = |k: &GUID, v: VARIANT| {
                let _ = c.SetValue(k, &v);
            };
            set(&CODECAPI_AVLowLatencyMode, var_bool(true));
            set(&CODECAPI_AVEncCommonRateControlMode, var_u32(eAVEncCommonRateControlMode_CBR.0 as u32));
            set(&CODECAPI_AVEncCommonMeanBitRate, var_u32(bps));
            // Caps single frames: a sudden new picture comes a little blurry and sharpens over the
            // next frames, instead of one huge frame that takes a second to arrive.
            set(&CODECAPI_AVEncCommonBufferSize, var_u32(bps / 20));
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, var_u32(0u32));
            set(&CODECAPI_AVEncMPVGOPSize, var_u32(fps * 30)); // guests ask for keyframes; these only help seeking in recordings
        }

        let out = MFCreateMediaType()?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, bps)?;
        set_attr_size(&out, &MF_MT_FRAME_SIZE, w as u32, h as u32)?;
        set_attr_size(&out, &MF_MT_FRAME_RATE, fps, 1)?;
        out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        // High profile: ~17% less error than Baseline at the same bitrate (see hw_roundtrip);
        // the openh264 decoder reads it fine.
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
        mft.SetOutputType(0, &out, 0).context("SetOutputType")?;

        let mut set_in = false;
        for i in 0.. {
            let Ok(t) = mft.GetInputAvailableType(0, i) else { break };
            if t.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                set_attr_size(&t, &MF_MT_FRAME_SIZE, w as u32, h as u32)?;
                set_attr_size(&t, &MF_MT_FRAME_RATE, fps, 1)?;
                mft.SetInputType(0, &t, 0).context("SetInputType")?;
                set_in = true;
                break;
            }
        }
        if !set_in {
            bail!("encoder does not accept NV12");
        }

        let info = mft.GetOutputStreamInfo(0)?;
        let provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32) != 0;

        let mut seq_header = Vec::new();
        if let Ok(cur) = mft.GetOutputCurrentType(0) {
            if let Ok(n) = cur.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                seq_header.resize(n as usize, 0);
                if cur.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut seq_header, None).is_err() {
                    seq_header.clear();
                }
            }
        }

        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        let events: IMFMediaEventGenerator = mft.cast()?;
        Ok(Self {
            mft,
            events,
            codec,
            w,
            h,
            fps,
            frame_no: 0,
            need_input: 0,
            provides_samples,
            out_size: info.cbSize.max((w * h) as u32),
            seq_header,
            name,
            gpu,
            _mgr,
        })
    }

    /// Non-blocking poll of the MFT's async events; collects encoded output into `out`.
    unsafe fn pump(&mut self, out: &mut Vec<u8>, key: &mut bool) -> Result<bool> {
        let ev = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
            Ok(e) => e,
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let t = ev.GetType()?;
        if t == METransformNeedInput.0 as u32 {
            self.need_input += 1;
        } else if t == METransformHaveOutput.0 as u32 {
            self.collect_output(out, key)?;
            return Ok(true);
        }
        Ok(false)
    }

    unsafe fn collect_output(&mut self, out: &mut Vec<u8>, key: &mut bool) -> Result<()> {
        let sample = if self.provides_samples {
            None
        } else {
            let s = MFCreateSample()?;
            s.AddBuffer(&MFCreateMemoryBuffer(self.out_size)?)?;
            Some(s)
        };
        let mut buf = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(sample), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
        let mut status = 0;
        let r = self.mft.ProcessOutput(0, &mut buf, &mut status);
        let sample = ManuallyDrop::take(&mut buf[0].pSample);
        drop(ManuallyDrop::take(&mut buf[0].pEvents));
        match r {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let t = self.mft.GetOutputAvailableType(0, 0)?;
                self.mft.SetOutputType(0, &t, 0)?;
                return Ok(());
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        let Some(sample) = sample else { return Ok(()) };
        let is_key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
        let mb = sample.ConvertToContiguousBuffer()?;
        let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
        mb.Lock(&mut p, None, Some(&mut len))?;
        let data = std::slice::from_raw_parts(p, len as usize);
        if is_key && !starts_with_sps(data) && !self.seq_header.is_empty() {
            out.extend_from_slice(&self.seq_header);
        }
        out.extend_from_slice(data);
        mb.Unlock()?;
        *key |= is_key;
        Ok(())
    }
}

/// Every H.264 / HEVC / AV1 encoder and decoder Windows offers (for the codec probe).
pub fn list_codecs() -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        let codecs = [("H.264", MFVideoFormat_H264), ("HEVC", MFVideoFormat_HEVC), ("AV1", MFVideoFormat_AV1)];
        for (cat, cat_name) in [(MFT_CATEGORY_VIDEO_ENCODER, "encoder"), (MFT_CATEGORY_VIDEO_DECODER, "decoder")] {
            for (name, guid) in codecs {
                let reg = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: guid };
                let (inp, outp) = if cat_name == "encoder" { (None, Some(&reg as *const _)) } else { (Some(&reg as *const _), None) };
                for (flags, kind) in [(MFT_ENUM_FLAG_HARDWARE, "hardware"), (MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT, "software")] {
                    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
                    let mut count = 0u32;
                    if MFTEnumEx(cat, flags | MFT_ENUM_FLAG_SORTANDFILTER, inp, outp, &mut list, &mut count).is_err() {
                        continue;
                    }
                    for i in 0..count as usize {
                        if let Some(act) = (*list.add(i)).take() {
                            let mut buf = [0u16; 256];
                            let mut len = 0;
                            let n = if act.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut len)).is_ok() { String::from_utf16_lossy(&buf[..len as usize]) } else { "?".into() };
                            out.push(format!("{name:5} {cat_name} ({kind}): {n}"));
                        }
                    }
                    if !list.is_null() {
                        CoTaskMemFree(Some(list as _));
                    }
                }
            }
        }
    }
    out
}

/// True if the first NAL unit of an Annex-B stream is an SPS.
fn starts_with_sps(d: &[u8]) -> bool {
    let i = if d.starts_with(&[0, 0, 0, 1]) { 4 } else if d.starts_with(&[0, 0, 1]) { 3 } else { return false };
    d.get(i).is_some_and(|b| b & 0x1F == 7)
}

impl HwEncoder {
    /// Encodes one captured texture (needs `new_gpu`).
    pub fn encode_texture(&mut self, tex: &ID3D11Texture2D, force_key: bool) -> Result<(Vec<u8>, bool)> {
        self.run(force_key, |e| unsafe {
            let nv12 = e.gpu.as_mut().context("not a GPU encoder")?.convert(tex)?;
            let mb = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12, 0, false)?;
            mb.SetCurrentLength(mb.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
            Ok(mb)
        })
    }

    fn run(&mut self, force_key: bool, input: impl FnOnce(&mut Self) -> Result<IMFMediaBuffer>) -> Result<(Vec<u8>, bool)> {
        let (mut out, mut key) = (Vec::new(), false);
        unsafe {
            // Wait (briefly) until the MFT asks for input.
            let deadline = Instant::now() + Duration::from_millis(50);
            while self.need_input == 0 {
                if !self.pump(&mut out, &mut key)? {
                    if Instant::now() > deadline {
                        return Ok((out, key)); // encoder busy: drop this frame
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
            if force_key {
                if let Some(c) = &self.codec {
                    let _ = c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &var_u32(1u32));
                }
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&input(self)?)?;
            let dur = 10_000_000 / self.fps as i64;
            sample.SetSampleTime(self.frame_no * dur)?;
            sample.SetSampleDuration(dur)?;
            self.frame_no += 1;
            self.mft.ProcessInput(0, &sample, 0)?;
            self.need_input -= 1;

            // Low-latency mode yields the frame almost immediately; wait a bit for it.
            let deadline = Instant::now() + Duration::from_millis(40);
            while out.is_empty() && Instant::now() < deadline {
                if !self.pump(&mut out, &mut key)? {
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
        }
        Ok((out, key))
    }
}

impl VideoEncoder for HwEncoder {
    fn encode(&mut self, bgra: &[u8], force_key: bool) -> Result<(Vec<u8>, bool)> {
        self.run(force_key, |e| unsafe {
            let n = e.w * e.h * 3 / 2;
            let mb = MFCreateMemoryBuffer(n as u32)?;
            let mut p = std::ptr::null_mut();
            mb.Lock(&mut p, None, None)?;
            bgra_to_nv12(bgra, e.w, e.h, std::slice::from_raw_parts_mut(p, n)); // straight in, no extra copy
            mb.Unlock()?;
            mb.SetCurrentLength(n as u32)?;
            Ok(mb)
        })
    }

    fn set_bitrate(&mut self, bps: u32) {
        if let Some(c) = &self.codec {
            unsafe {
                let _ = c.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &var_u32(bps));
            }
        }
    }

    fn name(&self) -> String {
        format!("hardware ({}{})", self.name, if self.gpu.is_some() { ", zero-copy" } else { "" })
    }
}

impl Drop for HwEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}

/// H.264 decoding on the graphics card (Windows' own decoder with a Direct3D device).
pub struct HwDecoder {
    mft: IMFTransform,
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    _mgr: IMFDXGIDeviceManager,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    size: (usize, usize),
    frame_no: i64,
    /// The GPU this runs on, to compare with SCREEN_GPU.
    luid: i64,
    direct: Option<Direct>,
}

unsafe impl Send for HwDecoder {}

impl HwDecoder {
    pub fn new() -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup")?;
            let (mut device, mut ctx) = (None, None);
            // The window's GPU if there are several, so pictures needn't travel between them.
            let screen = SCREEN_GPU.load(SeqCst);
            let adapter: Option<IDXGIAdapter> = match screen {
                0 => None,
                l => CreateDXGIFactory1::<IDXGIFactory4>()?.EnumAdapterByLuid(LUID { LowPart: l as u32, HighPart: (l >> 32) as i32 }).ok(),
            };
            let kind = if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE };
            D3D11CreateDevice(adapter.as_ref(), kind, Default::default(), D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx)).context("D3D11CreateDevice")?;
            let device = device.context("no device")?;
            // Without this the "GPU" decoder would quietly run on the processor, slower than openh264.
            let vd: ID3D11VideoDevice = device.cast()?;
            if !vd.CheckVideoDecoderFormat(&D3D11_DECODER_PROFILE_H264_VLD_NOFGT, DXGI_FORMAT_NV12)?.as_bool() {
                bail!("this GPU doesn't decode H.264");
            }
            let mgr = device_manager(&device)?;
            let mft: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER).context("H.264 decoder")?;
            mft.GetAttributes()?.SetUINT32(&CODECAPI_AVLowLatencyMode, 1)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize).context("decoder can't use the GPU")?;
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            mft.SetInputType(0, &t, 0).context("SetInputType")?;
            let mut d = Self { mft, device, ctx: ctx.context("no context")?, _mgr: mgr, staging: None, size: (0, 0), frame_no: 0, luid: if adapter.is_some() { screen } else { 0 }, direct: None };
            d.pick_output()?;
            d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(d)
        }
    }

    unsafe fn pick_output(&mut self) -> Result<()> {
        for i in 0.. {
            let t = self.mft.GetOutputAvailableType(0, i).context("no NV12 output")?;
            if t.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                self.mft.SetOutputType(0, &t, 0)?;
                let s = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                self.size = ((s >> 32) as usize, s as u32 as usize);
                // The coded size is a multiple of 16 (1088 for 1080p); the aperture is the picture.
                let mut a = MFVideoArea::default();
                let bytes = std::slice::from_raw_parts_mut(&mut a as *mut _ as *mut u8, size_of::<MFVideoArea>());
                if t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None).is_ok() && a.Area.cx > 0 {
                    self.size = (a.Area.cx as usize, a.Area.cy as usize);
                }
                return Ok(());
            }
        }
        unreachable!()
    }

    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Frame>> {
        unsafe {
            let mb = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut p = std::ptr::null_mut();
            mb.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            mb.Unlock()?;
            mb.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&mb)?;
            sample.SetSampleTime(self.frame_no * 166_667)?;
            sample.SetSampleDuration(166_667)?;
            self.frame_no += 1;
            self.mft.ProcessInput(0, &sample, 0)?;
            let mut last = None;
            loop {
                let mut buf = [MFT_OUTPUT_DATA_BUFFER::default()];
                let mut status = 0;
                let r = self.mft.ProcessOutput(0, &mut buf, &mut status);
                let out = ManuallyDrop::take(&mut buf[0].pSample);
                drop(ManuallyDrop::take(&mut buf[0].pEvents));
                match r {
                    Ok(()) => last = out.or(last),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.pick_output()?,
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => return Err(e.into()),
                }
            }
            last.map(|s| self.read(&s)).transpose()
        }
    }

    unsafe fn read(&mut self, sample: &IMFSample) -> Result<Frame> {
        let b: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
        let mut tex: Option<ID3D11Texture2D> = None;
        b.GetResource(&ID3D11Texture2D::IID, &mut tex as *mut _ as *mut _)?;
        let tex = tex.context("no texture")?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut desc);
        if self.luid != 0 && SCREEN_GPU.load(SeqCst) == self.luid {
            match self.to_screen(&tex, b.GetSubresourceIndex()?, (desc.Width, desc.Height)) {
                Ok(g) => return Ok(Frame { w: g.w, h: g.h, gpu: Some(g), ..Default::default() }),
                Err(e) => {
                    crate::plog!("video: can't show pictures straight from the GPU, copying instead: {e:#}");
                    self.luid = 0;
                }
            }
        }
        if self.staging.as_ref().is_none_or(|s| (s.1, s.2) != (desc.Width, desc.Height)) {
            let sd = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, MiscFlags: 0, MipLevels: 1, ArraySize: 1, ..desc };
            let mut t = None;
            self.device.CreateTexture2D(&sd, None, Some(&mut t))?;
            self.staging = Some((t.context("no texture")?, desc.Width, desc.Height));
        }
        let staging = &self.staging.as_ref().unwrap().0;
        self.ctx.CopySubresourceRegion(staging, 0, 0, 0, 0, &tex, b.GetSubresourceIndex()?, None);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        self.ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
        let (w, h) = (self.size.0.min(desc.Width as usize) & !1, self.size.1.min(desc.Height as usize) & !1);
        let pitch = m.RowPitch as usize;
        let row = |r: usize| std::slice::from_raw_parts((m.pData as *const u8).add(r * pitch), w);
        let mut y = Vec::with_capacity(w * h);
        for r in 0..h {
            y.extend_from_slice(row(r));
        }
        let (mut u, mut v) = (vec![0; w * h / 4], vec![0; w * h / 4]);
        for r in 0..h / 2 {
            let (at, uv) = (r * w / 2, row(desc.Height as usize + r));
            for ((c, u), v) in uv.chunks_exact(2).zip(&mut u[at..at + w / 2]).zip(&mut v[at..at + w / 2]) {
                (*u, *v) = (c[0], c[1]);
            }
        }
        self.ctx.Unmap(staging, 0);
        Ok(Frame { w, h, y, u, v, gpu: None })
    }

    unsafe fn to_screen(&mut self, tex: &ID3D11Texture2D, slice: u32, src: (u32, u32)) -> Result<Arc<GpuTex>> {
        let (w, h) = (self.size.0.min(src.0 as usize) & !1, self.size.1.min(src.1 as usize) & !1);
        if self.direct.as_ref().is_none_or(|d| d.src != src || d.conv.size != (w, h)) {
            let conv = Converter::new(&self.device, (src.0 as usize, src.1 as usize), w, h, 60, true)?;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: 1,
                Height: 1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut pixel = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut pixel))?;
            self.direct = Some(Direct { conv, src, ring: Vec::new(), pixel: pixel.context("no texture")? });
        }
        let d = self.direct.as_mut().unwrap();
        let slot = match d.ring.iter().find(|t| Arc::strong_count(t) == 1) {
            Some(t) => t.clone(),
            None if d.ring.len() < 8 => {
                d.ring.push(Arc::new(GpuTex::new(&self.device, &d.conv)?));
                d.ring.last().unwrap().clone()
            }
            None => bail!("no free picture"),
        };
        d.conv.run(tex, slice, &slot.view)?;
        // The window uses another graphics API that knows nothing of our work: hand the picture
        // over only when it's really finished. Reading a pixel of it back waits for exactly that; an
        // event query doesn't (it fires before the video engine is done: the window showed the
        // previous picture every time).
        let px = D3D11_BOX { left: 0, top: 0, front: 0, right: 1, bottom: 1, back: 1 };
        self.ctx.CopySubresourceRegion(&d.pixel, 0, 0, 0, 0, &slot.tex, 0, Some(&px));
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        self.ctx.Map(&d.pixel, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
        self.ctx.Unmap(&d.pixel, 0);
        Ok(slot)
    }
}

/// BGRA -> NV12 (BT.601 limited range, same matrix as openh264 so colors match either path).
pub fn bgra_to_nv12(bgra: &[u8], w: usize, h: usize, nv12: &mut [u8]) {
    let (y_plane, uv_plane) = nv12.split_at_mut(w * h);
    let bands = 8;
    let rows_per = (h / 2).div_ceil(bands) * 2; // even rows per band
    std::thread::scope(|s| {
        for (band, (ys, uvs)) in y_plane.chunks_mut(rows_per * w).zip(uv_plane.chunks_mut(rows_per / 2 * w)).enumerate() {
            let y0 = band * rows_per;
            s.spawn(move || {
                let rows = ys.len() / w;
                for r in 0..rows {
                    let src = &bgra[(y0 + r) * w * 4..(y0 + r + 1) * w * 4];
                    for x in 0..w {
                        let (b, g, rr) = (src[x * 4] as i32, src[x * 4 + 1] as i32, src[x * 4 + 2] as i32);
                        ys[r * w + x] = (((66 * rr + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
                    }
                    if r % 2 == 0 {
                        let uv = &mut uvs[(r / 2) * w..(r / 2) * w + w];
                        for x in (0..w).step_by(2) {
                            let (b, g, rr) = (src[x * 4] as i32, src[x * 4 + 1] as i32, src[x * 4 + 2] as i32);
                            uv[x] = (((-38 * rr - 74 * g + 112 * b + 128) >> 8) + 128) as u8;
                            uv[x + 1] = (((112 * rr - 94 * g - 18 * b + 128) >> 8) + 128) as u8;
                        }
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::VideoDecoder;

    #[test]
    fn nv12_colors() {
        let (w, h) = (4, 4);
        let bgra: Vec<u8> = (0..w * h).flat_map(|_| [200u8, 100, 50, 255]).collect();
        let mut nv = vec![0; w * h * 3 / 2];
        bgra_to_nv12(&bgra, w, h, &mut nv);
        assert!((nv[0] as i32 - 99).abs() <= 2, "Y={}", nv[0]);
        // openh264's matrix: 0.4375*200 - 0.1484*50 - 0.2891*100 + 128 = 179
        assert!((nv[w * h] as i32 - 179).abs() <= 2, "U={}", nv[w * h]);
    }

    /// The GPU path (convert, scale, encode, decode on the GPU) must give the same colors as the
    /// one through memory. Runs only where the first GPU has an encoder.
    #[test]
    fn gpu_path_colors() {
        let _turn = crate::mf::TEST_TURN.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = (1280usize, 720usize);
        // Four flat color blocks, BGRA.
        let colors = [[200u8, 100, 50, 255], [20, 20, 230, 255], [30, 210, 40, 255], [255, 255, 255, 255]];
        let bgra: Vec<u8> = (0..w * h).flat_map(|p| colors[(p % w) * 2 / w + (p / w) * 2 / h * 2]).collect();
        unsafe {
            let (mut device, mut tex) = (None, None);
            if D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, Default::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, None).is_err() {
                return;
            }
            let device = device.unwrap();
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let init = D3D11_SUBRESOURCE_DATA { pSysMem: bgra.as_ptr() as _, SysMemPitch: w as u32 * 4, SysMemSlicePitch: 0 };
            device.CreateTexture2D(&desc, Some(&init), Some(&mut tex)).unwrap();
            let tex = tex.unwrap();
            for (ow, oh) in [(w, h), (960, 540)] {
                let mut enc = match HwEncoder::new_gpu(&device, (w, h), ow, oh, 60, 10_000_000) {
                    Ok(e) => e,
                    Err(e) => return println!("skipping: {e:#}"),
                };
                let mut dec = VideoDecoder::new().unwrap();
                let mut f = None;
                for i in 0..20 {
                    let (data, _) = enc.encode_texture(&tex, i == 0).unwrap();
                    f = dec.decode(&data).unwrap().or(f);
                }
                let f = f.expect("a picture");
                assert_eq!((f.w, f.h), (ow, oh));
                for (i, c) in colors.iter().enumerate() {
                    let mut want = [0u8; 6];
                    bgra_to_nv12(&c.repeat(4), 2, 2, &mut want);
                    let (x, y) = (ow / 4 + (i % 2) * ow / 2, oh / 4 + (i / 2) * oh / 2);
                    let got = [f.y[y * ow + x], f.u[y / 2 * (ow / 2) + x / 2], f.v[y / 2 * (ow / 2) + x / 2]];
                    println!("{ow}x{oh} block {i}: got {got:?}, want {:?}", [want[0], want[4], want[5]]);
                    assert!(got.iter().zip([want[0], want[4], want[5]]).all(|(a, b)| a.abs_diff(b) <= 3));
                }
                // Changing pictures: each must come out itself, not the one before.
                let ctx = device.GetImmediateContext().unwrap();
                for i in 0..40usize {
                    let shade = (40 + (i * 67) % 180) as u8;
                    ctx.UpdateSubresource(&tex, 0, None, vec![shade; w * h * 4].as_ptr() as _, w as u32 * 4, 0);
                    let (data, _) = enc.encode_texture(&tex, false).unwrap();
                    let f = dec.decode(&data).unwrap().expect("a picture at once");
                    let want = ((shade as u32 * 220 + 128) / 256 + 16) as u8;
                    for at in [0, ow * oh / 2, ow * oh - 1] {
                        assert!(f.y[at].abs_diff(want) <= 6, "frame {i}: {} instead of {want}", f.y[at]);
                    }
                }
                ctx.UpdateSubresource(&tex, 0, None, bgra.as_ptr() as _, w as u32 * 4, 0);
            }
        }
    }

    /// Runs only where a hardware encoder exists; decodes its output with openh264.
    #[test]
    fn hw_roundtrip() {
        let _turn = crate::mf::TEST_TURN.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = (1280, 720);
        let mut enc = match HwEncoder::new(w, h, 60, 8_000_000) {
            Ok(e) => e,
            Err(e) => return crate::plog!("skipping: {e:#}"),
        };
        crate::plog!("using {}", enc.name());
        let mut dec = VideoDecoder::new().unwrap();
        let mut decoded = 0;
        let mut worst = 0f64;
        let mut t_enc = std::time::Duration::ZERO;
        for i in 0..30u8 {
            // Detailed content (gradients + fine pattern), like text/UI on a desktop.
            let bgra: Vec<u8> = (0..w * h).flat_map(|p| {
                let (x, y) = (p % w, p / w);
                [(x * 255 / w) as u8, ((x ^ y) & 0xFF) as u8 / 2 + i, (y * 255 / h) as u8, 255]
            }).collect();
            let t0 = std::time::Instant::now();
            let (data, _key) = enc.encode(&bgra, i == 0).unwrap();
            t_enc += t0.elapsed();
            if data.is_empty() {
                continue;
            }
            if let Some(f) = dec.decode(&data).unwrap() {
                decoded += 1;
                // Compare the decoded luma with what the encoder was given.
                let mut nv = vec![0u8; w * h * 3 / 2];
                bgra_to_nv12(&bgra, w, h, &mut nv);
                let mad = f.y.iter().zip(&nv[..w * h]).map(|(a, b)| (*a as i32 - *b as i32).abs() as f64).sum::<f64>() / (w * h) as f64;
                worst = worst.max(mad);
            }
        }
        crate::plog!("decoded {decoded}/30, worst mean luma error {worst:.2}, encode {:.2} ms/frame", t_enc.as_secs_f64() * 1000.0 / 30.0);
        assert!(decoded >= 25, "decoded only {decoded}/30 frames");
        assert!(worst < 6.0, "decoded picture doesn't match (mean error {worst:.2}): decoder can't read this profile");
    }
}
