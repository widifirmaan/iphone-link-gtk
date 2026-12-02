//! Thread-safe AAC-ELD decoder using zlaac-compatible native FFI or the built-in Linux decoder.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use crate::{patch_aac_eld_cookie, ZlAacLib, DEFAULT_AAC_ELD_COOKIE, MAX_FRAMES_PER_AU};

enum DecoderBackend {
    ZlAac {
        lib: ZlAacLib,
        context: *mut std::ffi::c_void,
    },
    #[cfg(target_os = "linux")]
    Rusty(BuiltinAacDecoder),
}

#[cfg(target_os = "linux")]
pub struct BuiltinAacDecoder {
    decoder: rusty_aac::AacDecoder,
    config: Vec<u8>,
    sample_rate: u32,
    channels: u16,
}

#[cfg(target_os = "linux")]
impl BuiltinAacDecoder {
    pub fn with_config_bytes(
        config: &[u8],
        sample_rate: u32,
        channels: u16,
    ) -> Result<Self, String> {
        let decoder = rusty_aac::AacDecoder::with_config_bytes(config)
            .map_err(|error| format!("Failed to configure built-in AAC decoder: {error}"))?;
        let output_rate = decoder
            .output_sample_rate()
            .ok_or_else(|| "AAC configuration has no output sample rate".to_string())?;
        let stream = rusty_aac::config::parse(config)
            .map_err(|error| format!("Invalid AAC AudioSpecificConfig: {error}"))?;
        let output_channels = stream.channels() as u16;
        if output_rate != sample_rate || output_channels != channels {
            return Err(format!(
                "AAC configuration produces {output_rate} Hz, {output_channels} channels; expected {sample_rate} Hz, {channels} channels"
            ));
        }
        Ok(Self {
            decoder,
            config: config.to_vec(),
            sample_rate,
            channels,
        })
    }

    pub fn decode_access_unit(&mut self, payload: &[u8]) -> Result<Vec<i16>, String> {
        if payload.is_empty() {
            return Ok(Vec::new());
        }
        let decoded = self
            .decoder
            .decode(payload, None)
            .map_err(|error| format!("AAC access-unit decode failed: {error}"))?;
        if decoded.sample_rate != self.sample_rate || decoded.channels != self.channels {
            return Err(format!(
                "AAC decoder returned {} Hz, {} channels; expected {} Hz, {} channels",
                decoded.sample_rate, decoded.channels, self.sample_rate, self.channels
            ));
        }
        Ok(decoded.samples.into_iter().map(float_to_i16).collect())
    }

    pub fn reset(&mut self) -> Result<(), String> {
        self.decoder = rusty_aac::AacDecoder::with_config_bytes(&self.config)
            .map_err(|error| format!("Failed to reset built-in AAC decoder: {error}"))?;
        Ok(())
    }
}

/// AAC-ELD audio decoder instance.
pub struct AacEldDecoder {
    backend: DecoderBackend,
    sample_rate: u32,
    channels: u16,
    library_path: Option<PathBuf>,
}

unsafe impl Send for AacEldDecoder {}
unsafe impl Sync for AacEldDecoder {}

impl AacEldDecoder {
    /// Load a native zlaac-compatible library and initialize its AAC-ELD context.
    pub fn new(dll_path: &Path, sample_rate: u32, channels: u16) -> Result<Self, String> {
        let lib = ZlAacLib::load(dll_path)?;
        let cookie = patch_aac_eld_cookie(&DEFAULT_AAC_ELD_COOKIE);
        let context = unsafe {
            (lib.open)(
                cookie.as_ptr(),
                cookie.len() as i32,
                sample_rate as i32,
                channels as i32,
                sample_rate as i32,
            )
        };

        if context.is_null() {
            return Err("zl_aac_open returned null context handle".to_string());
        }

        Ok(Self {
            backend: DecoderBackend::ZlAac { lib, context },
            sample_rate,
            channels,
            library_path: Some(dll_path.to_path_buf()),
        })
    }

    #[cfg(target_os = "linux")]
    /// Initialize the built-in AAC-ELD decoder for profiles without low-delay SBR.
    /// The project's AirPlay AudioSpecificConfig uses this profile.
    pub fn new_builtin(sample_rate: u32, channels: u16) -> Result<Self, String> {
        let sample_rate = if sample_rate == 0 { 48_000 } else { sample_rate };
        let channels = if channels == 0 { 2 } else { channels };
        let decoder = new_rusty_eld_decoder(sample_rate, channels)?;
        Ok(Self {
            backend: DecoderBackend::Rusty(decoder),
            sample_rate,
            channels,
            library_path: None,
        })
    }

    /// Decode an AAC-ELD Access Unit payload into interleaved 16-bit PCM stereo samples.
    pub fn decode_access_unit(&mut self, payload: &[u8]) -> Result<Vec<i16>, String> {
        if payload.is_empty() {
            return Ok(Vec::new());
        }

        match &mut self.backend {
            DecoderBackend::ZlAac { lib, context } => {
                let mut out_samples = vec![0i16; MAX_FRAMES_PER_AU * self.channels as usize];
                let samples_decoded = unsafe {
                    (lib.decode)(
                        *context,
                        payload.as_ptr(),
                        payload.len() as i32,
                        out_samples.as_mut_ptr(),
                        out_samples.len() as i32,
                    )
                };
                if samples_decoded < 0 {
                    return Err(format!("AAC decode error code: {samples_decoded}"));
                }
                out_samples.truncate(samples_decoded as usize);
                Ok(out_samples)
            }
            #[cfg(target_os = "linux")]
            DecoderBackend::Rusty(decoder) => {
                decoder.decode_access_unit(payload)
            }
        }
    }

    /// Reset internal decoder state by reopening decoder context.
    pub fn reset(&mut self) -> Result<(), String> {
        match &mut self.backend {
            DecoderBackend::ZlAac { lib, context } => {
                if !context.is_null() {
                    unsafe {
                        (lib.close)(*context);
                    }
                    *context = std::ptr::null_mut();
                }

                let cookie = patch_aac_eld_cookie(&DEFAULT_AAC_ELD_COOKIE);
                let ctx = unsafe {
                    (lib.open)(
                        cookie.as_ptr(),
                        cookie.len() as i32,
                        self.sample_rate as i32,
                        self.channels as i32,
                        self.sample_rate as i32,
                    )
                };
                if ctx.is_null() {
                    return Err(
                        "Failed to re-initialize AAC-ELD decoder context on reset".to_string(),
                    );
                }
                *context = ctx;
            }
            #[cfg(target_os = "linux")]
            DecoderBackend::Rusty(decoder) => {
                decoder.reset()?;
            }
        }
        Ok(())
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn dll_path(&self) -> Option<&Path> {
        self.library_path.as_deref()
    }
}

impl Drop for AacEldDecoder {
    fn drop(&mut self) {
        if let DecoderBackend::ZlAac { lib, context } = &mut self.backend {
            if !context.is_null() {
                unsafe {
                    (lib.close)(*context);
                }
                *context = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn new_rusty_eld_decoder(
    sample_rate: u32,
    channels: u16,
) -> Result<BuiltinAacDecoder, String> {
    let config = build_rusty_eld_asc(sample_rate, channels)?;
    BuiltinAacDecoder::with_config_bytes(&config, sample_rate, channels)
}

#[cfg(target_os = "linux")]
fn build_rusty_eld_asc(sample_rate: u32, channels: u16) -> Result<Vec<u8>, String> {
    let sampling_frequency_index = rusty_aac::sf_index_for_rate(sample_rate)
        .ok_or_else(|| format!("AAC-ELD does not support sample rate {sample_rate} Hz"))?;
    if !(1..=7).contains(&channels) {
        return Err(format!(
            "AAC-ELD channel configuration {channels} is unsupported"
        ));
    }

    let fields = [
        (31u32, 5u8),
        (7, 6),
        (sampling_frequency_index as u32, 4),
        (channels as u32, 4),
        (1, 1),
        // The AirPlay ELD profile uses 480-sample frames without LD-SBR.
        (0, 1),
        (0, 1),
        (0, 1),
        (0, 1),
        (0, 2),
    ];
    let bit_count: usize = fields.iter().map(|(_, width)| *width as usize).sum();
    let mut config = vec![0u8; bit_count.div_ceil(8)];
    let mut bit_index = 0;
    for (value, width) in fields {
        for shift in (0..width).rev() {
            if value & (1 << shift) != 0 {
                config[bit_index / 8] |= 1 << (7 - bit_index % 8);
            }
            bit_index += 1;
        }
    }
    Ok(config)
}

#[cfg(target_os = "linux")]
fn float_to_i16(sample: f32) -> i16 {
    let sample = if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    (sample * 32_768.0)
        .round()
        .clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

/// Thread-safe shared wrapper for AAC-ELD decoder.
pub struct SharedAacDecoder {
    inner: Mutex<Option<AacEldDecoder>>,
}

impl Default for SharedAacDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedAacDecoder {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    pub fn initialize(&self, dll_path: &Path, sample_rate: u32, channels: u16) -> Result<(), String> {
        let decoder = AacEldDecoder::new(dll_path, sample_rate, channels)?;
        let mut guard = self.inner.lock().map_err(|e| e.to_string())?;
        *guard = Some(decoder);
        Ok(())
    }

    pub fn is_ready(&self) -> bool {
        self.inner.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    pub fn decode(&self, payload: &[u8]) -> Result<Vec<i16>, String> {
        let mut guard = self.inner.lock().map_err(|e| e.to_string())?;
        match guard.as_mut() {
            Some(decoder) => decoder.decode_access_unit(payload),
            None => Err("AAC decoder not initialized".to_string()),
        }
    }

    pub fn reset(&self) -> Result<(), String> {
        let mut guard = self.inner.lock().map_err(|e| e.to_string())?;
        if let Some(decoder) = guard.as_mut() {
            decoder.reset()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shared_decoder_initial_state() {
        let shared = SharedAacDecoder::new();
        assert!(!shared.is_ready());
        let res = shared.decode(&[0x00, 0x01]);
        assert!(res.is_err());
    }

    #[test]
    fn test_patch_cookie_logic() {
        let patched = patch_aac_eld_cookie(&DEFAULT_AAC_ELD_COOKIE);
        assert_eq!(patched[2] & 0x10, 0x10);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn builtin_aac_eld_decoder_accepts_airplay_asc() {
        assert_eq!(
            build_rusty_eld_asc(44_100, 2).unwrap(),
            DEFAULT_AAC_ELD_COOKIE
        );

        let stream = rusty_aac::config::parse(&DEFAULT_AAC_ELD_COOKIE).unwrap();
        assert_eq!(stream.object_type, 39);
        assert_eq!(stream.sample_rate, 44_100);
        assert_eq!(stream.channels(), 2);
        assert!(!stream.eld.unwrap().ld_sbr);

        let _decoder = new_rusty_eld_decoder(44_100, 2).unwrap();
        let _decoder =
            BuiltinAacDecoder::with_config_bytes(&DEFAULT_AAC_ELD_COOKIE, 44_100, 2).unwrap();

        let defaults = AacEldDecoder::new_builtin(0, 0).unwrap();
        assert_eq!(defaults.sample_rate(), 48_000);
        assert_eq!(defaults.channels(), 2);
        assert!(new_rusty_eld_decoder(44_100, 8).is_err());
        assert!(new_rusty_eld_decoder(12_345, 2).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn builtin_aac_lc_decoder_accepts_airplay_asc_and_checks_output_format() {
        let decoder = BuiltinAacDecoder::with_config_bytes(&[0x12, 0x10], 44_100, 2);
        assert!(decoder.is_ok());

        let error = match BuiltinAacDecoder::with_config_bytes(&[0x12, 0x10], 48_000, 2) {
            Ok(_) => panic!("AAC-LC decoder accepted an unexpected sample rate"),
            Err(error) => error,
        };
        assert!(error.contains("expected 48000 Hz, 2 channels"));
    }
}
