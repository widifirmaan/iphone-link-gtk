//! Linux PCM output backed by bundled GStreamer audio sinks (PipeWire/Pulse/ALSA) with CPAL/ALSA fallback.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, SampleRate, Stream, StreamConfig};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSrc;

use crate::ZeroDoubleAudioController;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MmcssProbeResult {
    pub mmcss_enabled: bool,
    pub task_name: String,
    pub bypass_ecoqos: bool,
    pub wasapi_format: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasapiStreamConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub period_frames: u32,
    pub auto_mute_speaker: bool,
    pub restore_speaker: bool,
}

impl Default for WasapiStreamConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            period_frames: 480,
            auto_mute_speaker: true,
            restore_speaker: true,
        }
    }
}

impl WasapiStreamConfig {
    pub fn start_mute_usages(&self) -> Vec<u16> {
        if self.auto_mute_speaker {
            ZeroDoubleAudioController::on_stream_start()
        } else {
            Vec::new()
        }
    }

    pub fn stop_restore_usages(&self) -> Vec<u16> {
        if self.restore_speaker {
            ZeroDoubleAudioController::on_stream_stop()
        } else {
            Vec::new()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasapiProbeReport {
    pub mmcss_enabled: bool,
    pub task_name: String,
    pub bypass_ecoqos: bool,
    pub mmdevice_enumerator_ok: bool,
    pub audio_client_ok: bool,
    pub audio_render_client_ok: bool,
    pub virtual_null_sink: bool,
    pub buffer_frames: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub backend: String,
    pub detail: String,
}

enum AudioBackendKind {
    GStreamer {
        pipeline: gst::Pipeline,
        source: AppSrc,
    },
    Cpal {
        stream: Stream,
        stream_error: Arc<Mutex<Option<String>>>,
        queue: Arc<Mutex<VecDeque<i16>>>,
    },
}

pub struct NativeWasapiRenderer {
    backend_impl: AudioBackendKind,
    sample_rate: u32,
    channels: u16,
    buffer_frames: u32,
    total_frames_written: u64,
    started: bool,
    backend: &'static str,
    detail: String,
}

impl NativeWasapiRenderer {
    fn open_gstreamer(sample_rate: u32, channels: u16) -> Result<Self, String> {
        gst::init().map_err(|e| format!("Could not initialize GStreamer audio: {e}"))?;
        let requested_rate = if sample_rate == 0 { 48_000 } else { sample_rate };
        let requested_channels = if channels == 0 { 2 } else { channels };
        let launch = concat!(
            "appsrc name=iphone_link_audio_src is-live=true format=time block=false ",
            "! audioconvert ! audioresample ! autoaudiosink sync=false"
        );
        let element = gst::parse::launch(launch)
            .map_err(|e| format!("Could not create GStreamer audio pipeline: {e}"))?;
        let pipeline = element
            .downcast::<gst::Pipeline>()
            .map_err(|_| "GStreamer audio element is not a pipeline".to_string())?;
        let source = pipeline
            .by_name("iphone_link_audio_src")
            .ok_or_else(|| "GStreamer audio pipeline has no appsrc".to_string())?
            .downcast::<AppSrc>()
            .map_err(|_| "GStreamer audio appsrc has unexpected type".to_string())?;
        let caps = gst::Caps::builder("audio/x-raw")
            .field("format", "S16LE")
            .field("layout", "interleaved")
            .field("rate", requested_rate as i32)
            .field("channels", requested_channels as i32)
            .build();
        source.set_caps(Some(&caps));
        source.set_is_live(true);
        source.set_format(gst::Format::Time);
        source.set_max_bytes((requested_rate as u64) * (requested_channels as u64) * 2 * 2);

        pipeline
            .set_state(gst::State::Ready)
            .map_err(|e| format!("GStreamer audio sink unavailable: {e:?}"))?;
        let buffer_frames = (requested_rate / 25).max(1);
        Ok(Self {
            backend_impl: AudioBackendKind::GStreamer { pipeline, source },
            sample_rate: requested_rate,
            channels: requested_channels,
            buffer_frames,
            total_frames_written: 0,
            started: false,
            backend: "GStreamer (PipeWire/Pulse/ALSA)",
            detail: format!(
                "Linux GStreamer PCM output at {requested_rate} Hz, {requested_channels} channels"
            ),
        })
    }

    pub fn open_default_shared(sample_rate: u32, channels: u16) -> Result<Self, String> {
        if let Ok(gst_renderer) = Self::open_gstreamer(sample_rate, channels) {
            return Ok(gst_renderer);
        }
        Self::open_cpal_fallback(sample_rate, channels)
    }

    fn open_cpal_fallback(sample_rate: u32, channels: u16) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "No default Linux audio output device is available".to_string())?;
        let requested_rate = if sample_rate == 0 {
            48_000
        } else {
            sample_rate
        };
        let requested_channels = if channels == 0 { 2 } else { channels };
        let (supported, output_rate) = device
            .supported_output_configs()
            .map_err(|e| format!("Failed to query Linux audio output formats: {e}"))?
            .filter(|range| {
                range.channels() == requested_channels
                    && matches!(
                        range.sample_format(),
                        SampleFormat::F32 | SampleFormat::I16 | SampleFormat::U16
                    )
            })
            .map(|range| {
                let rate =
                    requested_rate.clamp(range.min_sample_rate().0, range.max_sample_rate().0);
                (range, rate, requested_rate.abs_diff(rate))
            })
            .min_by_key(|(_, _, distance)| *distance)
            .map(|(range, rate, _)| (range, rate))
            .ok_or_else(|| {
                format!("Linux audio output does not support {requested_channels}-channel PCM")
            })?;
        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.with_sample_rate(SampleRate(output_rate)).into();
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let stream_error = Arc::new(Mutex::new(None));
        let error_state = Arc::clone(&stream_error);
        let output_queue = Arc::clone(&queue);
        let error_callback = move |error| {
            let message = format!("Linux audio stream error: {error}");
            eprintln!("{message}");
            match error_state.lock() {
                Ok(mut state) => *state = Some(message),
                Err(_) => eprintln!("Linux audio stream error state is poisoned"),
            }
        };

        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                &config,
                move |output: &mut [f32], _| fill_f32(output, &output_queue),
                error_callback,
                None,
            ),
            SampleFormat::I16 => device.build_output_stream(
                &config,
                move |output: &mut [i16], _| fill_i16(output, &output_queue),
                error_callback,
                None,
            ),
            SampleFormat::U16 => device.build_output_stream(
                &config,
                move |output: &mut [u16], _| fill_u16(output, &output_queue),
                error_callback,
                None,
            ),
            format => {
                return Err(format!(
                    "Linux audio output format {format:?} is not supported by the PCM renderer"
                ))
            }
        }
        .map_err(|e| format!("Failed to open Linux audio output: {e}"))?;

        let buffer_frames = (output_rate / 25).max(1);
        Ok(Self {
            backend_impl: AudioBackendKind::Cpal {
                stream,
                stream_error,
                queue,
            },
            sample_rate: output_rate,
            channels: requested_channels,
            buffer_frames,
            total_frames_written: 0,
            started: false,
            backend: "CPAL/ALSA",
            detail: format!("Linux PCM output at {output_rate} Hz, {requested_channels} channels"),
        })
    }

    fn check_stream_error(&self) -> Result<(), String> {
        match &self.backend_impl {
            AudioBackendKind::GStreamer { pipeline, .. } => {
                if let Some(bus) = pipeline.bus() {
                    if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
                        if let gst::MessageView::Error(err) = msg.view() {
                            return Err(format!(
                                "GStreamer audio stream error: {} ({:?})",
                                err.error(),
                                err.debug()
                            ));
                        }
                    }
                }
                Ok(())
            }
            AudioBackendKind::Cpal { stream_error, .. } => take_stream_error(stream_error),
        }
    }

    pub fn start(&mut self) -> Result<(), String> {
        self.check_stream_error()?;
        if !self.started {
            match &self.backend_impl {
                AudioBackendKind::GStreamer { pipeline, .. } => {
                    pipeline
                        .set_state(gst::State::Playing)
                        .map_err(|e| format!("Failed to start GStreamer audio output: {e:?}"))?;
                }
                AudioBackendKind::Cpal { stream, .. } => {
                    stream
                        .play()
                        .map_err(|e| format!("Failed to start Linux audio output: {e}"))?;
                }
            }
            self.started = true;
        }
        Ok(())
    }

    pub fn stop(&mut self) -> Result<(), String> {
        if self.started {
            match &self.backend_impl {
                AudioBackendKind::GStreamer { pipeline, .. } => {
                    let _ = pipeline.set_state(gst::State::Paused);
                }
                AudioBackendKind::Cpal { stream, .. } => {
                    stream
                        .pause()
                        .map_err(|error| format!("Failed to pause Linux audio output: {error}"))?;
                }
            }
            self.started = false;
        }
        Ok(())
    }

    pub fn write_pcm_s16le(&mut self, samples: &[i16]) -> Result<usize, String> {
        let channels = self.channels as usize;
        if channels == 0 || samples.len() < channels {
            return Ok(0);
        }

        self.start()?;
        self.check_stream_error()?;
        let frames = samples.len() / channels;
        match &self.backend_impl {
            AudioBackendKind::GStreamer { source, .. } => {
                let slice = &samples[..frames * channels];
                let mut bytes = Vec::with_capacity(slice.len() * 2);
                for &s in slice {
                    bytes.extend_from_slice(&s.to_le_bytes());
                }
                let mut buf = gst::Buffer::from_mut_slice(bytes);
                if let Some(buf_ref) = buf.get_mut() {
                    let pts_ns = self
                        .total_frames_written
                        .saturating_mul(1_000_000_000)
                        / u64::from(self.sample_rate.max(1));
                    let dur_ns = (frames as u64)
                        .saturating_mul(1_000_000_000)
                        / u64::from(self.sample_rate.max(1));
                    buf_ref.set_pts(Some(gst::ClockTime::from_nseconds(pts_ns)));
                    buf_ref.set_duration(Some(gst::ClockTime::from_nseconds(dur_ns)));
                }
                source
                    .push_buffer(buf)
                    .map_err(|e| format!("GStreamer audio push error: {e:?}"))?;
            }
            AudioBackendKind::Cpal { queue, .. } => {
                let max_samples = self.sample_rate as usize * channels * 2;
                let mut queue = queue
                    .lock()
                    .map_err(|_| "Linux audio output queue is poisoned".to_string())?;
                queue.extend(samples[..frames * channels].iter().copied());
                if queue.len() > max_samples {
                    let overflow = queue.len() - max_samples;
                    queue.drain(..overflow);
                }
            }
        }
        self.total_frames_written = self.total_frames_written.saturating_add(frames as u64);
        Ok(frames)
    }

    pub fn queued_samples(&self) -> Result<usize, String> {
        self.check_stream_error()?;
        match &self.backend_impl {
            AudioBackendKind::GStreamer { source, .. } => {
                let bytes = source.current_level_bytes() as usize;
                Ok(bytes / 2)
            }
            AudioBackendKind::Cpal { queue, .. } => queue
                .lock()
                .map(|queue| queue.len())
                .map_err(|_| "Linux audio output queue is poisoned".to_string()),
        }
    }

    pub fn clear_pending(&mut self) -> Result<(), String> {
        self.stop()?;
        self.check_stream_error()?;
        match &self.backend_impl {
            AudioBackendKind::GStreamer { pipeline, .. } => {
                let _ = pipeline.set_state(gst::State::Ready);
            }
            AudioBackendKind::Cpal { queue, .. } => {
                queue
                    .lock()
                    .map_err(|_| "Linux audio output queue is poisoned".to_string())?
                    .clear();
            }
        }
        Ok(())
    }

    pub fn has_enumerator(&self) -> bool {
        true
    }

    pub fn has_audio_client(&self) -> bool {
        true
    }

    pub fn has_render_client(&self) -> bool {
        true
    }

    pub fn is_virtual_null_sink(&self) -> bool {
        false
    }

    pub fn buffer_size_frames(&self) -> u32 {
        self.buffer_frames
    }

    pub fn total_frames_written(&self) -> u64 {
        self.total_frames_written
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl Drop for NativeWasapiRenderer {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("{error}");
        }
        if let AudioBackendKind::GStreamer { pipeline, .. } = &self.backend_impl {
            let _ = pipeline.set_state(gst::State::Null);
        }
    }
}

pub fn probe_wasapi_and_mmcss() -> Result<MmcssProbeResult, String> {
    let renderer = NativeWasapiRenderer::open_default_shared(48_000, 2)?;
    Ok(MmcssProbeResult {
        mmcss_enabled: false,
        task_name: "Linux audio scheduling".to_string(),
        bypass_ecoqos: false,
        wasapi_format: format!(
            "{}Hz {}-channel S16LE",
            renderer.sample_rate(),
            renderer.channels()
        ),
    })
}

pub fn probe_wasapi_shared_engine() -> WasapiProbeReport {
    match NativeWasapiRenderer::open_default_shared(48_000, 2) {
        Ok(renderer) => WasapiProbeReport {
            mmcss_enabled: false,
            task_name: "Linux audio scheduling".to_string(),
            bypass_ecoqos: false,
            mmdevice_enumerator_ok: true,
            audio_client_ok: true,
            audio_render_client_ok: true,
            virtual_null_sink: false,
            buffer_frames: renderer.buffer_size_frames(),
            sample_rate: renderer.sample_rate(),
            channels: renderer.channels(),
            bits_per_sample: 16,
            backend: renderer.backend_name().to_string(),
            detail: renderer.detail().to_string(),
        },
        Err(error) => WasapiProbeReport {
            mmcss_enabled: false,
            task_name: "Unavailable".to_string(),
            bypass_ecoqos: false,
            mmdevice_enumerator_ok: false,
            audio_client_ok: false,
            audio_render_client_ok: false,
            virtual_null_sink: false,
            buffer_frames: 0,
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            backend: "Error".to_string(),
            detail: error,
        },
    }
}

#[derive(Debug)]
pub struct StereoPcmResampler {
    input_rate: u32,
    output_rate: u32,
    next_input_position: f64,
    previous_frame: Option<[i16; 2]>,
}

fn take_stream_error(state: &Mutex<Option<String>>) -> Result<(), String> {
    let mut state = state
        .lock()
        .map_err(|_| "Linux audio stream error state is poisoned".to_string())?;
    match state.take() {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

impl StereoPcmResampler {
    pub fn new(input_rate: u32, output_rate: u32) -> Result<Self, String> {
        if input_rate == 0 || output_rate == 0 {
            return Err("PCM resampler sample rates must be greater than zero".to_string());
        }
        Ok(Self {
            input_rate,
            output_rate,
            next_input_position: 0.0,
            previous_frame: None,
        })
    }

    pub fn process(&mut self, input: &[i16]) -> Result<Vec<i16>, String> {
        if input.len() % 2 != 0 {
            return Err("Stereo PCM input must contain complete frames".to_string());
        }
        if input.is_empty() {
            return Ok(Vec::new());
        }
        if self.input_rate == self.output_rate {
            self.previous_frame = Some([input[input.len() - 2], input[input.len() - 1]]);
            return Ok(input.to_vec());
        }

        let frames = input.len() / 2;
        let step = self.input_rate as f64 / self.output_rate as f64;
        let mut position = self.next_input_position;
        let mut output = Vec::with_capacity(
            ((frames as u64 * self.output_rate as u64 / self.input_rate as u64) as usize + 2) * 2,
        );

        while position < frames as f64 {
            let left_index = position.floor() as isize;
            let fraction = position - left_index as f64;
            let (left, right, interpolation) = if left_index < 0 {
                let Some(previous) = self.previous_frame else {
                    position += step;
                    continue;
                };
                let current = [input[0], input[1]];
                (previous, current, (position + 1.0).clamp(0.0, 1.0))
            } else {
                let left_index = left_index as usize;
                if left_index >= frames {
                    break;
                }
                let left = [input[left_index * 2], input[left_index * 2 + 1]];
                if left_index + 1 == frames && fraction > f64::EPSILON {
                    break;
                }
                let right_index = (left_index + 1).min(frames - 1);
                let right = [input[right_index * 2], input[right_index * 2 + 1]];
                (left, right, fraction)
            };

            for channel in 0..2 {
                let value = left[channel] as f64
                    + (right[channel] as f64 - left[channel] as f64) * interpolation;
                output.push(value.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16);
            }
            position += step;
        }

        self.next_input_position = position - frames as f64;
        self.previous_frame = Some([input[input.len() - 2], input[input.len() - 1]]);
        Ok(output)
    }
}

fn fill_i16(output: &mut [i16], queue: &Mutex<VecDeque<i16>>) {
    if let Ok(mut queued) = queue.lock() {
        for sample in output {
            *sample = queued.pop_front().unwrap_or_default();
        }
    } else {
        output.fill(0);
    }
}

fn fill_f32(output: &mut [f32], queue: &Mutex<VecDeque<i16>>) {
    if let Ok(mut queued) = queue.lock() {
        for sample in output {
            *sample = queued.pop_front().unwrap_or_default() as f32 / 32_768.0;
        }
    } else {
        output.fill(0.0);
    }
}

fn fill_u16(output: &mut [u16], queue: &Mutex<VecDeque<i16>>) {
    if let Ok(mut queued) = queue.lock() {
        for sample in output {
            *sample = (queued.pop_front().unwrap_or_default() as i32 + 32_768) as u16;
        }
    } else {
        output.fill(u16::MAX / 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_callbacks_drain_pcm_and_pad_with_silence() {
        let queue = Mutex::new(VecDeque::from([i16::MIN, 0, i16::MAX]));
        let mut output = [1i16; 4];

        fill_i16(&mut output, &queue);

        assert_eq!(output, [i16::MIN, 0, i16::MAX, 0]);
        assert!(queue.lock().unwrap().is_empty());
    }

    #[test]
    fn float_callback_converts_s16_to_normalized_audio() {
        let queue = Mutex::new(VecDeque::from([i16::MIN, 0, i16::MAX]));
        let mut output = [1.0f32; 4];

        fill_f32(&mut output, &queue);

        assert_eq!(output[0], -1.0);
        assert_eq!(output[1], 0.0);
        assert!(output[2] <= 1.0);
        assert_eq!(output[3], 0.0);
    }

    #[test]
    fn unsigned_callback_offsets_signed_pcm_to_unsigned_range() {
        let queue = Mutex::new(VecDeque::from([i16::MIN, 0, i16::MAX]));
        let mut output = [1u16; 4];

        fill_u16(&mut output, &queue);

        assert_eq!(output, [0, 32_768, 65_535, 32_768]);
    }

    #[test]
    fn stereo_resampler_preserves_total_duration_across_chunks() {
        for (input_rate, output_rate) in [(44_100, 48_000), (48_000, 44_100)] {
            let mut resampler = StereoPcmResampler::new(input_rate, output_rate).unwrap();
            let input_frames_per_chunk = input_rate as usize / 100;
            let chunk = vec![1_000i16; input_frames_per_chunk * 2];
            let output_frames = (0..100)
                .map(|_| resampler.process(&chunk).unwrap().len() / 2)
                .sum::<usize>();

            assert!(
                output_frames.abs_diff(output_rate as usize) <= 1,
                "{input_rate} Hz -> {output_rate} Hz yielded {output_frames} frames"
            );
        }
    }

    #[test]
    fn stereo_resampler_rejects_incomplete_frames() {
        let mut resampler = StereoPcmResampler::new(44_100, 48_000).unwrap();

        assert!(resampler.process(&[1, 2, 3]).is_err());
    }

    #[test]
    fn stream_errors_are_returned_once() {
        let state = Mutex::new(Some("output disconnected".to_string()));

        assert_eq!(
            take_stream_error(&state),
            Err("output disconnected".to_string())
        );
        assert_eq!(take_stream_error(&state), Ok(()));
    }
}
