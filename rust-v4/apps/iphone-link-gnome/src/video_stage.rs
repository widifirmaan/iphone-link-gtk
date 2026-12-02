use iphone_link_video::linux_decoder::{take_pooled_buffer, DecodedVideoFrame, FrameBufferPool};

/// Crops and rotates a decoded BGRA frame to match Windows `DCompPresenter` geometry.
/// Returns `None` if no crop or rotation is needed so callers can upload zero-copy.
#[cfg(test)]
pub fn transform_bgra_frame(
    frame: &DecodedVideoFrame,
    crop_top: u32,
    crop_bottom: u32,
    crop_left: u32,
    crop_right: u32,
    rotation_deg: u16,
) -> Option<DecodedVideoFrame> {
    transform_bgra_frame_with_pool(
        frame,
        crop_top,
        crop_bottom,
        crop_left,
        crop_right,
        rotation_deg,
        None,
    )
}

/// Pooled variant of [`transform_bgra_frame`] that reuses already-paged BGRA memory from
/// `FrameBufferPool` and rotates in 16x16 cache-friendly tiles to minimize CPU cache misses.
pub fn transform_bgra_frame_with_pool(
    frame: &DecodedVideoFrame,
    crop_top: u32,
    crop_bottom: u32,
    crop_left: u32,
    crop_right: u32,
    rotation_deg: u16,
    pool: Option<&FrameBufferPool>,
) -> Option<DecodedVideoFrame> {
    let rot = rotation_deg % 360;
    let has_crop = crop_top > 0 || crop_bottom > 0 || crop_left > 0 || crop_right > 0;
    let has_rot = matches!(rot, 90 | 180 | 270);
    if !has_crop && !has_rot {
        return None;
    }

    let src_w = frame.width as usize;
    let src_h = frame.height as usize;
    let min_row_bytes = src_w.checked_mul(4)?;
    if src_w == 0
        || src_h == 0
        || frame.stride < min_row_bytes
        || frame.bgra.len() < frame.stride.saturating_mul(src_h)
    {
        return None;
    }

    let (rot_w, rot_h) = match rot {
        90 | 270 => (src_h, src_w),
        _ => (src_w, src_h),
    };

    // Match input_bridge.rs crop math (0.5% per unit, max 24% per side).
    let left_frac = (f64::from(crop_left.min(24)) * 0.005).clamp(0.0, 0.24);
    let right_frac = (f64::from(crop_right.min(24)) * 0.005).clamp(0.0, 0.24);
    let top_frac = (f64::from(crop_top.min(24)) * 0.005).clamp(0.0, 0.24);
    let bottom_frac = (f64::from(crop_bottom.min(24)) * 0.005).clamp(0.0, 0.24);

    let x_start = ((rot_w as f64) * left_frac).round() as usize;
    let x_end = ((rot_w as f64) * (1.0 - right_frac)).round() as usize;
    let y_start = ((rot_h as f64) * top_frac).round() as usize;
    let y_end = ((rot_h as f64) * (1.0 - bottom_frac)).round() as usize;

    let x_start = x_start.min(rot_w.saturating_sub(1));
    let x_end = x_end.max(x_start + 1).min(rot_w);
    let y_start = y_start.min(rot_h.saturating_sub(1));
    let y_end = y_end.max(y_start + 1).min(rot_h);

    let out_w = x_end - x_start;
    let out_h = y_end - y_start;
    let out_stride = out_w * 4;
    let needed = out_stride * out_h;
    let mut out = take_pooled_buffer(pool, needed);
    out.resize(needed, 0);
    let src = &frame.bgra;
    let src_stride = frame.stride;

    if !has_rot {
        for dy in 0..out_h {
            let sy = y_start + dy;
            let src_off = sy * src_stride + x_start * 4;
            let dst_off = dy * out_stride;
            out[dst_off..dst_off + out_stride]
                .copy_from_slice(&src[src_off..src_off + out_stride]);
        }
    } else {
        const TILE: usize = 16;
        for by in (0..out_h).step_by(TILE) {
            let y_max = (by + TILE).min(out_h);
            for bx in (0..out_w).step_by(TILE) {
                let x_max = (bx + TILE).min(out_w);
                for dy in by..y_max {
                    let ry = y_start + dy;
                    let dst_row_off = dy * out_stride;
                    for dx in bx..x_max {
                        let rx = x_start + dx;
                        let (sx, sy) = match rot {
                            90 => (ry, src_h - 1 - rx),
                            180 => (src_w - 1 - rx, src_h - 1 - ry),
                            270 => (src_w - 1 - ry, rx),
                            _ => (rx, ry),
                        };
                        let src_off = sy * src_stride + sx * 4;
                        let dst_off = dst_row_off + dx * 4;
                        out[dst_off..dst_off + 4].copy_from_slice(&src[src_off..src_off + 4]);
                    }
                }
            }
        }
    }

    Some(DecodedVideoFrame {
        width: out_w as u32,
        height: out_h as u32,
        stride: out_stride,
        bgra: out,
    })
}

/// Resolves exact O(1) active crop `[top, left, bottom, right]` from HEVC SPS conformance window
/// or known iPhone native display dimensions with zero per-frame pixel scanning.
pub fn resolve_hevc_trim_from_metadata(
    frame_w: u32,
    frame_h: u32,
    sps_coded_dims: Option<(u32, u32)>,
    sps_trim: [u32; 4],
    model_native_dims: Option<(u32, u32)>,
) -> [u32; 4] {
    if sps_coded_dims.is_some_and(|(cw, ch)| cw == frame_w && ch == frame_h) && sps_trim != [0; 4]
    {
        return sps_trim;
    }
    if let Some((nw, nh)) = model_native_dims {
        if frame_w >= nw && frame_h >= nh {
            let pad_r = frame_w - nw;
            let pad_b = frame_h - nh;
            if (pad_r > 0 || pad_b > 0) && pad_r <= 32 && pad_b <= 64 {
                return [0, 0, pad_b, pad_r];
            }
        }
    }
    [0; 4]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_2x3_frame() -> DecodedVideoFrame {
        // 2x3 image (width=2, height=3), distinct RGB pixels in BGRA order.
        DecodedVideoFrame {
            width: 2,
            height: 3,
            stride: 8,
            bgra: vec![
                1, 0, 0, 255, 2, 0, 0, 255, // row 0: px(0,0)=1, px(1,0)=2
                3, 0, 0, 255, 4, 0, 0, 255, // row 1: px(0,1)=3, px(1,1)=4
                5, 0, 0, 255, 6, 0, 0, 255, // row 2: px(0,2)=5, px(1,2)=6
            ],
        }
    }

    #[test]
    fn no_crop_and_zero_rotation_returns_none() {
        let frame = sample_2x3_frame();
        assert!(transform_bgra_frame(&frame, 0, 0, 0, 0, 0).is_none());
    }

    #[test]
    fn rotates_270_matching_stage_norm_to_ios_hid() {
        let frame = sample_2x3_frame();
        let rotated = transform_bgra_frame(&frame, 0, 0, 0, 0, 270).expect("rotated");
        assert_eq!(rotated.width, 3);
        assert_eq!(rotated.height, 2);
        // Top-left pixel (0,0) in 270 deg comes from (sx=W-1=1, sy=0) => 2.
        assert_eq!(rotated.bgra[0], 2);
        // Bottom-left pixel (0,1) in 270 deg comes from (sx=0, sy=0) => 1.
        assert_eq!(rotated.bgra[rotated.stride], 1);
    }

    #[test]
    fn rotates_90_cw_correctly() {
        let frame = sample_2x3_frame();
        let rotated = transform_bgra_frame(&frame, 0, 0, 0, 0, 90).expect("rotated");
        assert_eq!(rotated.width, 3);
        assert_eq!(rotated.height, 2);
        // Top-left (0,0) comes from (sx=0, sy=H-1=2) => 5.
        assert_eq!(rotated.bgra[0], 5);
        // Top-right (2,0) comes from (sx=0, sy=0) => 1.
        assert_eq!(rotated.bgra[8], 1);
    }

    #[test]
    fn crops_edges_without_rotation() {
        let mut bgra = vec![0u8; 100 * 100 * 4];
        for y in 0..100 {
            for x in 0..100 {
                let idx = (y * 100 + x) * 4;
                bgra[idx] = x as u8;
                bgra[idx + 1] = y as u8;
                bgra[idx + 3] = 255;
            }
        }
        let frame = DecodedVideoFrame {
            width: 100,
            height: 100,
            stride: 400,
            bgra,
        };
        // 20 units * 0.005 = 10% left & top crop -> x starts at 10, y starts at 10.
        let cropped = transform_bgra_frame(&frame, 20, 0, 20, 0, 0).expect("cropped");
        assert_eq!(cropped.width, 90);
        assert_eq!(cropped.height, 90);
        assert_eq!(cropped.bgra[0], 10);
        assert_eq!(cropped.bgra[1], 10);
    }

    #[test]
    fn trims_by_sps_conformance_and_iphone_model_metadata_only() {
        // 1) SPS conformance window takes priority when frame matches coded dims.
        assert_eq!(
            resolve_hevc_trim_from_metadata(
                1216,
                2656,
                Some((1216, 2656)),
                [0, 0, 58, 14],
                Some((1290, 2796)),
            ),
            [0, 0, 58, 14]
        );

        // 2) Model native resolution fallback when SPS trim is 0 and frame has CTU alignment padding.
        assert_eq!(
            resolve_hevc_trim_from_metadata(
                1296,
                2816,
                Some((1296, 2816)),
                [0, 0, 0, 0],
                Some((1290, 2796)),
            ),
            [0, 0, 20, 6]
        );

        // 3) Already cropped frame passes through zero-copy.
        assert_eq!(
            resolve_hevc_trim_from_metadata(
                1290,
                2796,
                Some((1296, 2816)),
                [0, 0, 20, 6],
                Some((1290, 2796)),
            ),
            [0, 0, 0, 0]
        );
    }
}
