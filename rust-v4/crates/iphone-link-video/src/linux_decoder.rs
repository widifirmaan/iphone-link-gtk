use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSink;
use gstreamer_video::prelude::VideoFrameExt;
use gstreamer_video::{VideoCropMeta, VideoFrameRef, VideoInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
}

impl VideoCodec {
    fn parser_name(self) -> &'static str {
        match self {
            Self::H264 => "h264parse",
            Self::Hevc => "h265parse",
        }
    }

    fn caps_name(self) -> &'static str {
        match self {
            Self::H264 => "video/x-h264",
            Self::Hevc => "video/x-h265",
        }
    }

    fn stream_format(self) -> &'static str {
        match self {
            Self::H264 => "avc",
            Self::Hevc => "byte-stream",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedVideoFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub bgra: Vec<u8>,
}

/// Bounded BGRA buffer pool shared between the GStreamer decoder and GTK presenter so 60 FPS
/// frames reuse already-paged memory instead of triggering `mmap`/page-faults every frame.
pub type FrameBufferPool = Arc<Mutex<Vec<Vec<u8>>>>;

pub fn new_frame_buffer_pool() -> FrameBufferPool {
    Arc::new(Mutex::new(Vec::with_capacity(4)))
}

pub fn recycle_pooled_buffer(pool: &FrameBufferPool, mut buf: Vec<u8>) {
    if buf.capacity() == 0 {
        return;
    }
    buf.clear();
    if let Ok(mut guard) = pool.lock() {
        if guard.len() < 4 {
            guard.push(buf);
        }
    }
}

pub fn take_pooled_buffer(pool: Option<&FrameBufferPool>, needed: usize) -> Vec<u8> {
    if let Some(pool) = pool {
        if let Ok(mut guard) = pool.lock() {
            if let Some(idx) = guard.iter().position(|b| b.capacity() >= needed) {
                let mut reused = guard.swap_remove(idx);
                reused.clear();
                return reused;
            }
            if let Some(mut any) = guard.pop() {
                any.clear();
                any.reserve(needed);
                return any;
            }
        }
    }
    Vec::with_capacity(needed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxCodecSupport {
    pub gst_initialized: bool,
    pub h264_ready: bool,
    pub hevc_ready: bool,
    pub h264_decoder: Option<String>,
    pub hevc_decoder: Option<String>,
}

pub fn probe_codec_support_cached() -> &'static LinuxCodecSupport {
    static CACHED: OnceLock<LinuxCodecSupport> = OnceLock::new();
    CACHED.get_or_init(probe_codec_support)
}

pub fn probe_codec_support() -> LinuxCodecSupport {
    if gst::init().is_err() {
        return LinuxCodecSupport {
            gst_initialized: false,
            h264_ready: false,
            hevc_ready: false,
            h264_decoder: None,
            hevc_decoder: None,
        };
    }
    let has = |name: &str| gst::ElementFactory::find(name).is_some();
    let h264_decoder = ["vah264dec", "avdec_h264", "openh264dec"]
        .into_iter()
        .find(|name| has(name))
        .map(str::to_string);
    let hevc_decoder = ["vah265dec", "avdec_h265", "libde265dec"]
        .into_iter()
        .find(|name| has(name))
        .map(str::to_string);
    LinuxCodecSupport {
        gst_initialized: true,
        h264_ready: has("h264parse") && h264_decoder.is_some(),
        hevc_ready: has("h265parse") && hevc_decoder.is_some(),
        h264_decoder,
        hevc_decoder,
    }
}

pub struct GStreamerVideoDecoder {
    pipeline: gst::Pipeline,
    source: gstreamer_app::AppSrc,
    sink: AppSink,
    codec: VideoCodec,
    first_pts_us: Option<u64>,
}

impl GStreamerVideoDecoder {
    pub fn new(codec: VideoCodec) -> Result<Self, String> {
        gst::init().map_err(|error| format!("Could not initialize GStreamer: {error}"))?;

        let launch = format!(
            "appsrc name=iphone_link_source is-live=true format=time block=false \
             ! {} config-interval=-1 ! decodebin ! videoconvert n-threads=2 \
             ! video/x-raw,format=BGRA \
             ! appsink name=iphone_link_sink sync=false max-buffers=1 drop=true",
            codec.parser_name()
        );
        let element = gst::parse::launch(&launch)
            .map_err(|error| format!("Could not create GStreamer video pipeline: {error}"))?;
        let pipeline = element
            .downcast::<gst::Pipeline>()
            .map_err(|_| "GStreamer did not create a pipeline".to_string())?;
        let source = pipeline
            .by_name("iphone_link_source")
            .ok_or_else(|| "GStreamer pipeline has no appsrc".to_string())?
            .downcast::<gstreamer_app::AppSrc>()
            .map_err(|_| "GStreamer appsrc has an unexpected type".to_string())?;
        let sink = pipeline
            .by_name("iphone_link_sink")
            .ok_or_else(|| "GStreamer pipeline has no appsink".to_string())?
            .downcast::<AppSink>()
            .map_err(|_| "GStreamer appsink has an unexpected type".to_string())?;

        source.set_caps(Some(
            &gst::Caps::builder(codec.caps_name())
                .field("stream-format", codec.stream_format())
                .field("alignment", "au")
                .build(),
        ));
        source.set_is_live(true);
        source.set_format(gst::Format::Time);
        source.set_do_timestamp(false);
        source.set_max_bytes(16 * 1024 * 1024);
        sink.set_caps(Some(
            &gst::Caps::builder("video/x-raw")
                .field("format", "BGRA")
                .build(),
        ));

        pipeline
            .set_state(gst::State::Playing)
            .map_err(|error| format!("Could not start GStreamer video pipeline: {error:?}"))?;

        Ok(Self {
            pipeline,
            source,
            sink,
            codec,
            first_pts_us: None,
        })
    }

    pub fn set_h264_decoder_configuration(
        &self,
        avcc: &[u8],
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        if self.codec != VideoCodec::H264 {
            return Err("H.264 configuration supplied to a non-H.264 decoder".to_string());
        }
        if avcc.is_empty() || width == 0 || height == 0 {
            return Err("H.264 decoder configuration is empty or has invalid dimensions".to_string());
        }
        let codec_data = gst::Buffer::from_slice(avcc.to_vec());
        let caps = gst::Caps::builder(self.codec.caps_name())
            .field("stream-format", self.codec.stream_format())
            .field("alignment", "au")
            .field("width", width as i32)
            .field("height", height as i32)
            .field("codec_data", codec_data)
            .build();
        self.source.set_caps(Some(&caps));
        Ok(())
    }

    pub fn push_access_unit(
        &mut self,
        access_unit: &[u8],
        pts_us: u64,
        is_keyframe: bool,
    ) -> Result<(), String> {
        if access_unit.is_empty() {
            return Ok(());
        }
        let first_pts = *self.first_pts_us.get_or_insert(pts_us);
        let relative_pts = pts_us.saturating_sub(first_pts);
        let mut buffer = gst::Buffer::from_mut_slice(access_unit.to_vec());
        let buffer_ref = buffer
            .get_mut()
            .ok_or_else(|| "GStreamer input buffer is unexpectedly shared".to_string())?;
        buffer_ref.set_pts(Some(gst::ClockTime::from_useconds(relative_pts)));
        if !is_keyframe {
            buffer_ref.set_flags(gst::BufferFlags::DELTA_UNIT);
        }
        self.source
            .push_buffer(buffer)
            .map_err(|error| format!("GStreamer rejected a video access unit: {error:?}"))?;
        Ok(())
    }

    pub fn pull_frame(&self, timeout: Duration) -> Result<Option<DecodedVideoFrame>, String> {
        self.pull_frame_with_pool(timeout, None)
    }

    pub fn pull_frame_with_pool(
        &self,
        timeout: Duration,
        pool: Option<&FrameBufferPool>,
    ) -> Result<Option<DecodedVideoFrame>, String> {
        self.pull_frame_with_pool_resolved(timeout, pool, |_, _| [0; 4])
    }

    /// Pulls a decoded frame and applies a single-pass active trim `[top, left, bottom, right]`
    /// resolved from `(frame_w, frame_h)` directly during the sample buffer copy.
    pub fn pull_frame_with_pool_resolved<F>(
        &self,
        timeout: Duration,
        pool: Option<&FrameBufferPool>,
        mut resolve_trim: F,
    ) -> Result<Option<DecodedVideoFrame>, String>
    where
        F: FnMut(u32, u32) -> [u32; 4],
    {
        let timeout_ns = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
        let sample = self
            .sink
            .try_pull_sample(gst::ClockTime::from_nseconds(timeout_ns));
        if let Some(sample) = sample {
            return decode_sample(&sample, pool, &mut resolve_trim).map(Some);
        }
        if let Some(bus) = self.pipeline.bus() {
            if let Some(message) = bus.pop_filtered(&[gst::MessageType::Error]) {
                if let gst::MessageView::Error(error) = message.view() {
                    return Err(format!(
                        "GStreamer video decoder failed: {} ({:?})",
                        error.error(),
                        error.debug()
                    ));
                }
            }
        }
        Ok(None)
    }
}

impl Drop for GStreamerVideoDecoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn decode_sample<F>(
    sample: &gst::Sample,
    pool: Option<&FrameBufferPool>,
    resolve_trim: &mut F,
) -> Result<DecodedVideoFrame, String>
where
    F: FnMut(u32, u32) -> [u32; 4],
{
    let caps = sample
        .caps()
        .ok_or_else(|| "GStreamer returned a video sample without caps".to_string())?;
    let info = VideoInfo::from_caps(caps)
        .map_err(|error| format!("Invalid GStreamer video frame caps: {error}"))?;
    let buffer = sample
        .buffer()
        .ok_or_else(|| "GStreamer returned a video sample without a buffer".to_string())?;
    let frame = VideoFrameRef::from_buffer_ref_readable(buffer, &info)
        .map_err(|error| format!("Could not map GStreamer video frame: {error}"))?;
    let frame_w = frame.width();
    let frame_h = frame.height();
    let stride = frame
        .plane_stride()
        .first()
        .copied()
        .ok_or_else(|| "GStreamer BGRA frame has no plane stride".to_string())?;
    let stride = usize::try_from(stride)
        .map_err(|_| "GStreamer returned a negative BGRA stride".to_string())?;
    let frame_row_bytes = usize::try_from(frame_w)
        .ok()
        .and_then(|width| width.checked_mul(4))
        .ok_or_else(|| "GStreamer BGRA frame width overflow".to_string())?;
    if stride < frame_row_bytes {
        return Err("GStreamer BGRA stride is smaller than the visible row".to_string());
    }
    let plane = frame
        .plane_data(0)
        .map_err(|error| format!("Could not read GStreamer BGRA plane: {error}"))?;
    let required = stride
        .checked_mul(frame_h as usize)
        .ok_or_else(|| "GStreamer BGRA frame size overflow".to_string())?;
    if plane.len() < required {
        return Err("GStreamer returned a truncated BGRA frame".to_string());
    }

    let (crop_x, crop_y, base_w, base_h) = if let Some(crop) = buffer.meta::<VideoCropMeta>() {
        let (rx, ry, rw, rh) = crop.rect();
        let cx = rx.min(frame_w.saturating_sub(1));
        let cy = ry.min(frame_h.saturating_sub(1));
        let cw = rw.max(1).min(frame_w.saturating_sub(cx));
        let ch = rh.max(1).min(frame_h.saturating_sub(cy));
        (cx as usize, cy as usize, cw, ch)
    } else {
        (0usize, 0usize, frame_w, frame_h)
    };
    let [trim_t, trim_l, trim_b, trim_r] = resolve_trim(base_w, base_h);
    let (crop_x, crop_y, out_w, out_h) =
        if trim_t + trim_b < base_h && trim_l + trim_r < base_w && base_w - trim_l - trim_r >= 64
        {
            (
                crop_x + trim_l as usize,
                crop_y + trim_t as usize,
                base_w - trim_l - trim_r,
                base_h - trim_t - trim_b,
            )
        } else {
            (crop_x, crop_y, base_w, base_h)
        };

    let packed_stride = usize::try_from(out_w)
        .ok()
        .and_then(|w| w.checked_mul(4))
        .ok_or_else(|| "Packed BGRA frame width overflow".to_string())?;
    let packed_len = packed_stride
        .checked_mul(out_h as usize)
        .ok_or_else(|| "Packed BGRA frame size overflow".to_string())?;
    let x_byte_off = crop_x * 4;
    let mut bgra = take_pooled_buffer(pool, packed_len);
    if crop_x == 0 && crop_y == 0 && stride == packed_stride {
        bgra.extend_from_slice(&plane[..packed_len]);
    } else {
        for row in 0..out_h as usize {
            let start = (crop_y + row) * stride + x_byte_off;
            bgra.extend_from_slice(&plane[start..start + packed_stride]);
        }
    }

    Ok(DecodedVideoFrame {
        width: out_w,
        height: out_h,
        stride: packed_stride,
        bgra,
    })
}
