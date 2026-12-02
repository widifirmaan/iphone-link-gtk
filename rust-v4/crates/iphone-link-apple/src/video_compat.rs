use idevice::core_device::{
    ReportBlock, SenderReport, build_receiver_report, build_sdes,
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameTrim {
    pub top: u32,
    pub left: u32,
    pub bottom: u32,
    pub right: u32,
}

impl FrameTrim {
    pub const fn zero() -> Self {
        Self {
            top: 0,
            left: 0,
            bottom: 0,
            right: 0,
        }
    }
}

pub fn split_annexb_nalus(data: &[u8]) -> Vec<&[u8]> {
    fn start_code_len(data: &[u8], index: usize) -> Option<usize> {
        if data.get(index..index + 4) == Some(&[0, 0, 0, 1]) {
            Some(4)
        } else if data.get(index..index + 3) == Some(&[0, 0, 1]) {
            Some(3)
        } else {
            None
        }
    }

    let mut result = Vec::new();
    let mut cursor = 0;
    while cursor < data.len() {
        let Some((start, code_len)) =
            (cursor..data.len()).find_map(|i| start_code_len(data, i).map(|len| (i, len)))
        else {
            break;
        };
        let nal_start = start + code_len;
        let next = (nal_start..data.len())
            .find_map(|i| start_code_len(data, i).map(|len| (i, len)));
        let mut nal_end = next.map_or(data.len(), |(i, _)| i);
        while nal_end > nal_start && data[nal_end - 1] == 0 {
            nal_end -= 1;
        }
        if nal_start < nal_end {
            result.push(&data[nal_start..nal_end]);
        }
        cursor = next.map_or(data.len(), |(i, _)| i);
    }
    result
}

pub fn build_rtcp_receiver_report_sdes(
    our_ssrc: u32,
    their_ssrc: u32,
    highest_seq: u32,
    cname: &str,
) -> Vec<u8> {
    build_rtcp_rr_sdes_remb(
        our_ssrc,
        ReportBlock {
            source_ssrc: their_ssrc,
            highest_seq,
            ..ReportBlock::default()
        },
        cname,
        0,
    )
}

pub fn build_rtcp_rr_sdes_remb(
    our_ssrc: u32,
    report: ReportBlock,
    cname: &str,
    bitrate: u64,
) -> Vec<u8> {
    let mut packet = build_receiver_report(our_ssrc, &[report]);
    packet.extend_from_slice(&build_sdes(our_ssrc, cname));
    if bitrate == 0 {
        return packet;
    }

    let mut exponent = 0u8;
    let mut mantissa = bitrate;
    while mantissa > 0x3_FFFF {
        mantissa >>= 1;
        exponent = exponent.saturating_add(1);
    }
    let encoded_rate = (u32::from(exponent) << 18) | mantissa as u32;
    let start = packet.len();
    packet.extend_from_slice(&[0x8F, 206, 0, 4]);
    packet.extend_from_slice(&our_ssrc.to_be_bytes());
    packet.extend_from_slice(b"REMB");
    packet.push(1);
    packet.push((encoded_rate >> 16) as u8);
    packet.push((encoded_rate >> 8) as u8);
    packet.push(encoded_rate as u8);
    packet.extend_from_slice(&report.source_ssrc.to_be_bytes());
    let length = ((packet.len() - start) / 4 - 1) as u16;
    packet[start + 2..start + 4].copy_from_slice(&length.to_be_bytes());
    packet
}

pub fn parse_rtcp_sender_report(data: &[u8]) -> Option<(u32, u32)> {
    SenderReport::parse_first(data).map(|report| (report.ssrc, report.ntp_middle))
}

#[derive(Debug, Clone, Copy)]
struct HevcSpsInfo {
    width: u32,
    height: u32,
    trim: FrameTrim,
    chroma_format: u8,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    max_sub_layers: u8,
    temporal_id_nested: bool,
    profile_space: u8,
    tier_flag: bool,
    profile_idc: u8,
    compatibility_flags: u32,
    constraint_flags: u64,
    level_idc: u8,
}

struct BitReader {
    data: Vec<u8>,
    position: usize,
}

impl BitReader {
    fn new(data: Vec<u8>) -> Self {
        Self { data, position: 0 }
    }

    fn read_bits(&mut self, count: usize) -> Option<u64> {
        if count > 64 || self.position.checked_add(count)? > self.data.len() * 8 {
            return None;
        }
        let mut value = 0u64;
        for _ in 0..count {
            let byte = self.data[self.position / 8];
            let bit = (byte >> (7 - self.position % 8)) & 1;
            value = (value << 1) | u64::from(bit);
            self.position += 1;
        }
        Some(value)
    }

    fn skip_bits(&mut self, count: usize) -> Option<()> {
        self.position = self.position.checked_add(count)?;
        (self.position <= self.data.len() * 8).then_some(())
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeroes = 0usize;
        while self.read_bits(1)? == 0 {
            leading_zeroes += 1;
            if leading_zeroes > 31 {
                return None;
            }
        }
        let suffix = self.read_bits(leading_zeroes)? as u32;
        Some(((1u32 << leading_zeroes) - 1).checked_add(suffix)?)
    }
}

fn parse_hevc_sps(sps: &[u8]) -> Option<HevcSpsInfo> {
    if sps.len() < 3 || ((sps[0] >> 1) & 0x3f) != 33 {
        return None;
    }

    let mut rbsp = Vec::with_capacity(sps.len() - 2);
    let mut zeroes = 0;
    for &byte in &sps[2..] {
        if zeroes >= 2 && byte == 3 {
            zeroes = 0;
            continue;
        }
        rbsp.push(byte);
        zeroes = if byte == 0 { zeroes + 1 } else { 0 };
    }

    let mut bits = BitReader::new(rbsp);
    bits.skip_bits(4)?;
    let max_sub_layers = bits.read_bits(3)? as u8;
    if max_sub_layers > 6 {
        return None;
    }
    let temporal_id_nested = bits.read_bits(1)? != 0;
    let profile_space = bits.read_bits(2)? as u8;
    let tier_flag = bits.read_bits(1)? != 0;
    let profile_idc = bits.read_bits(5)? as u8;
    let compatibility_flags = bits.read_bits(32)? as u32;
    let constraint_flags = bits.read_bits(48)?;
    let level_idc = bits.read_bits(8)? as u8;

    let mut sub_layer_profile_present = [false; 7];
    let mut sub_layer_level_present = [false; 7];
    for index in 0..max_sub_layers as usize {
        sub_layer_profile_present[index] = bits.read_bits(1)? != 0;
        sub_layer_level_present[index] = bits.read_bits(1)? != 0;
    }
    if max_sub_layers > 0 {
        for _ in max_sub_layers..8 {
            bits.skip_bits(2)?;
        }
    }
    for index in 0..max_sub_layers as usize {
        if sub_layer_profile_present[index] {
            bits.skip_bits(88)?;
        }
        if sub_layer_level_present[index] {
            bits.skip_bits(8)?;
        }
    }

    bits.read_ue()?;
    let chroma_format = bits.read_ue()?;
    if chroma_format > 3 {
        return None;
    }
    let separate_colour_plane = chroma_format == 3 && bits.read_bits(1)? != 0;
    let width = bits.read_ue()?;
    let height = bits.read_ue()?;
    if width == 0 || height == 0 {
        return None;
    }
    let has_conformance_window = bits.read_bits(1)? != 0;
    let (left, right, top, bottom) = if has_conformance_window {
        (
            bits.read_ue()?,
            bits.read_ue()?,
            bits.read_ue()?,
            bits.read_ue()?,
        )
    } else {
        (0, 0, 0, 0)
    };
    let (sub_width, sub_height) = if separate_colour_plane {
        (1, 1)
    } else {
        match chroma_format {
            0 | 3 => (1, 1),
            1 => (2, 2),
            2 => (2, 1),
            _ => return None,
        }
    };
    let bit_depth_luma_minus8 = bits.read_ue()?;
    let bit_depth_chroma_minus8 = bits.read_ue()?;
    let horizontal_crop = left.checked_add(right)?.checked_mul(sub_width)?;
    let vertical_crop = top.checked_add(bottom)?.checked_mul(sub_height)?;
    if bit_depth_luma_minus8 > 7
        || bit_depth_chroma_minus8 > 7
        || horizontal_crop > width
        || vertical_crop > height
    {
        return None;
    }

    Some(HevcSpsInfo {
        width,
        height,
        trim: FrameTrim {
            top: top.checked_mul(sub_height)?,
            left: left.checked_mul(sub_width)?,
            bottom: bottom.checked_mul(sub_height)?,
            right: right.checked_mul(sub_width)?,
        },
        chroma_format: chroma_format as u8,
        bit_depth_luma_minus8: bit_depth_luma_minus8 as u8,
        bit_depth_chroma_minus8: bit_depth_chroma_minus8 as u8,
        max_sub_layers,
        temporal_id_nested,
        profile_space,
        tier_flag,
        profile_idc,
        compatibility_flags,
        constraint_flags,
        level_idc,
    })
}

pub fn parse_hevc_sps_dimensions_and_trim(sps: &[u8]) -> Option<(u32, u32, FrameTrim)> {
    let info = parse_hevc_sps(sps)?;
    Some((info.width, info.height, info.trim))
}

pub fn hevc_codec_string_from_sps(sps: &[u8]) -> Option<String> {
    let info = parse_hevc_sps(sps)?;
    if info.profile_idc == 0 || info.level_idc == 0 {
        return None;
    }
    let profile_space = match info.profile_space {
        1 => "A",
        2 => "B",
        3 => "C",
        _ => "",
    };
    let compatibility = info.compatibility_flags.reverse_bits();
    let tier = if info.tier_flag { 'H' } else { 'L' };
    let mut codec = format!(
        "hev1.{profile_space}{}.{compatibility}.{tier}{}",
        info.profile_idc, info.level_idc
    );
    if info.constraint_flags != 0 {
        let constraint = format!("{:012X}", info.constraint_flags);
        codec.push('.');
        codec.push_str(constraint.trim_end_matches('0'));
    }
    Some(codec)
}

pub fn build_hvcc_record(vps: &[u8], sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    let info = parse_hevc_sps(sps)?;
    if vps.len() > u16::MAX as usize || sps.len() > u16::MAX as usize || pps.len() > u16::MAX as usize {
        return None;
    }
    let profile_tier_level =
        ((info.profile_space as u8) << 6) | ((info.tier_flag as u8) << 5) | info.profile_idc;
    let mut record = Vec::with_capacity(64 + vps.len() + sps.len() + pps.len());
    record.push(1);
    record.push(profile_tier_level);
    record.extend_from_slice(&info.compatibility_flags.to_be_bytes());
    record.extend_from_slice(&info.constraint_flags.to_be_bytes()[2..]);
    record.push(info.level_idc);
    record.extend_from_slice(&[0xF0, 0x00, 0xFC]);
    record.push(0xFC | info.chroma_format);
    record.push(0xF8 | info.bit_depth_luma_minus8);
    record.push(0xF8 | info.bit_depth_chroma_minus8);
    record.extend_from_slice(&[0, 0]);
    record.push(((info.max_sub_layers + 1) << 3) | ((info.temporal_id_nested as u8) << 2) | 3);
    record.push(3);

    for (nal_type, nal) in [(32u8, vps), (33, sps), (34, pps)] {
        record.push(0x80 | nal_type);
        record.extend_from_slice(&1u16.to_be_bytes());
        record.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        record.extend_from_slice(nal);
    }
    Some(record)
}

