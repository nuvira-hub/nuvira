//! H.264 bitstream parsing for decoders that are given the decoded syntax
//! (VA-API on Linux): NAL units of Annex B data, sequence and picture parameter
//! sets, slice headers, picture order counts, the decoded picture buffer with
//! its reference marking, and the reference picture lists of a slice.
//!
//! Only what the agents' encoders send is accepted: progressive frames
//! (`frame_mbs_only_flag`), 4:2:0 with 8 bits, one slice group, I and P slices.
//! Anything else is an error, which the decoder's caller answers by going over
//! to OpenH264 (`VideoDecoder` callers do so on every error of a hardware
//! decoder). B slices are refused too: every encoder of the agent sends
//! pictures in output order (no reordering), so each picture is shown as soon
//! as it is decoded.
//!
//! Spec references are to ITU-T H.264 (08/2021).

use anyhow::{Result, bail, ensure};

/// The NAL units of Annex B data (start codes `00 00 01` or `00 00 00 01`),
/// without the start codes and the zero bytes after a unit.
pub(crate) fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units = Vec::with_capacity(starts.len());
    for (n, &start) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(data.len(), |&next| next - 3);
        // Zero bytes before the next start code (also its fourth byte).
        while end > start && data[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            units.push(&data[start..end]);
        }
    }
    units
}

/// The RBSP of a NAL unit: the unit without its emulation prevention bytes
/// (`00 00 03` → `00 00`). The header byte is kept, so bit positions count it.
pub(crate) fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &byte in nal {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

/// Reads bits of an RBSP, most significant first.
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Bits read so far.
    pub(crate) fn position(&self) -> usize {
        self.pos
    }

    fn bit(&mut self) -> Result<u32> {
        let byte = *self.data.get(self.pos / 8).ok_or_else(|| anyhow::anyhow!("H.264 header cut short"))?;
        let bit = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Ok(u32::from(bit))
    }

    pub(crate) fn u(&mut self, bits: u32) -> Result<u32> {
        let mut value = 0u32;
        for _ in 0..bits {
            value = (value << 1) | self.bit()?;
        }
        Ok(value)
    }

    pub(crate) fn flag(&mut self) -> Result<bool> {
        Ok(self.bit()? == 1)
    }

    /// Unsigned Exp-Golomb.
    pub(crate) fn ue(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            ensure!(zeros < 32, "Exp-Golomb code too long");
        }
        let rest = self.u(zeros)?;
        Ok(((1u64 << zeros) - 1 + u64::from(rest)) as u32)
    }

    /// Signed Exp-Golomb.
    pub(crate) fn se(&mut self) -> Result<i32> {
        let k = self.ue()?;
        let magnitude = k.div_ceil(2) as i32;
        Ok(if k % 2 == 1 { magnitude } else { -magnitude })
    }

    /// `more_rbsp_data()`: is there anything before the stop bit?
    fn more_rbsp_data(&self) -> bool {
        let Some(last) = self.data.iter().rposition(|&b| b != 0) else { return false };
        let stop = last * 8 + 7 - self.data[last].trailing_zeros() as usize;
        self.pos < stop
    }
}

/// `ue(v)` bounded by `max`.
fn ue_max(r: &mut BitReader, max: u32, what: &str) -> Result<u32> {
    let v = r.ue()?;
    ensure!(v <= max, "{what} {v} out of range");
    Ok(v)
}

pub(crate) const NAL_SLICE: u8 = 1;
pub(crate) const NAL_IDR: u8 = 5;
pub(crate) const NAL_SPS: u8 = 7;
pub(crate) const NAL_PPS: u8 = 8;

/// Scaling lists in the order VA-API takes them (raster order within a list):
/// six 4x4 (Y, Cb, Cr intra, then inter) and the 8x8 Y intra and inter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScalingLists {
    pub(crate) list4x4: [[u8; 16]; 6],
    pub(crate) list8x8: [[u8; 64]; 2],
}

impl ScalingLists {
    pub(crate) const FLAT: Self = Self { list4x4: [[16; 16]; 6], list8x8: [[16; 64]; 2] };
}

/// Zig-zag index → raster position (frame macroblocks, Table 8-13 and 8-14).
const ZIGZAG_4X4: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];
const ZIGZAG_8X8: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7,
    14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39,
    46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Default scaling lists (Table 7-3, 7-4), in zig-zag order.
const DEFAULT_4X4_INTRA: [u8; 16] = [6, 13, 13, 20, 20, 20, 28, 28, 28, 28, 32, 32, 32, 37, 37, 42];
const DEFAULT_4X4_INTER: [u8; 16] = [10, 14, 14, 20, 20, 20, 24, 24, 24, 24, 27, 27, 27, 30, 30, 34];
const DEFAULT_8X8_INTRA: [u8; 64] = [
    6, 10, 10, 13, 11, 13, 16, 16, 16, 16, 18, 18, 18, 18, 18, 23, 23, 23, 23, 23, 23, 25, 25, 25, 25, 25,
    25, 25, 27, 27, 27, 27, 27, 27, 27, 27, 29, 29, 29, 29, 29, 29, 29, 31, 31, 31, 31, 31, 31, 33, 33, 33,
    33, 33, 36, 36, 36, 36, 38, 38, 38, 40, 40, 42,
];
const DEFAULT_8X8_INTER: [u8; 64] = [
    9, 13, 13, 15, 13, 15, 17, 17, 17, 17, 19, 19, 19, 19, 19, 21, 21, 21, 21, 21, 21, 22, 22, 22, 22, 22,
    22, 22, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 27, 27, 27, 27, 27, 27, 28, 28, 28,
    28, 28, 30, 30, 30, 30, 32, 32, 32, 33, 33, 35,
];

fn raster<const N: usize>(zigzag: &[u8; N], scan: &[usize; N]) -> [u8; N] {
    let mut out = [0; N];
    for (i, &v) in zigzag.iter().enumerate() {
        out[scan[i]] = v;
    }
    out
}

/// One `scaling_list()` (7.3.2.1.1.1), in zig-zag order; `None` when it says to
/// use the default list.
fn scaling_list<const N: usize>(r: &mut BitReader) -> Result<Option<[u8; N]>> {
    let mut list = [0u8; N];
    let (mut last, mut next) = (8i32, 8i32);
    for (j, entry) in list.iter_mut().enumerate() {
        if next != 0 {
            let delta = r.se()?;
            ensure!((-128..=127).contains(&delta), "delta_scale out of range");
            next = (last + delta + 256) % 256;
            if j == 0 && next == 0 {
                return Ok(None);
            }
        }
        *entry = if next == 0 { last as u8 } else { next as u8 };
        last = i32::from(*entry);
    }
    Ok(Some(list))
}

/// The scaling lists of an SPS or PPS: `count` lists (6 4x4, then 2 or 6 8x8),
/// those not present taken by fall-back rule A (`fallback` None) or B (the
/// SPS's lists). Returned in VA-API's order and raster scan; only the 4:2:0
/// lists (6 4x4, 2 8x8) are kept.
fn scaling_matrix(r: &mut BitReader, count: usize, fallback: Option<&ScalingLists>) -> Result<ScalingLists> {
    let mut l4 = [[0u8; 16]; 6];
    let mut l8 = [[0u8; 64]; 6];
    for i in 0..count {
        let present = r.flag()?;
        if i < 6 {
            let parsed = if present { Some(scaling_list::<16>(r)?) } else { None };
            l4[i] = match parsed {
                Some(Some(list)) => raster(&list, &ZIGZAG_4X4),
                Some(None) => {
                    raster(if i < 3 { &DEFAULT_4X4_INTRA } else { &DEFAULT_4X4_INTER }, &ZIGZAG_4X4)
                }
                None => match (i, fallback) {
                    (0, None) => raster(&DEFAULT_4X4_INTRA, &ZIGZAG_4X4),
                    (3, None) => raster(&DEFAULT_4X4_INTER, &ZIGZAG_4X4),
                    (0 | 3, Some(sps)) => sps.list4x4[i],
                    _ => l4[i - 1],
                },
            };
        } else {
            let k = i - 6;
            let parsed = if present { Some(scaling_list::<64>(r)?) } else { None };
            l8[k] = match parsed {
                Some(Some(list)) => raster(&list, &ZIGZAG_8X8),
                Some(None) => {
                    raster(if k % 2 == 0 { &DEFAULT_8X8_INTRA } else { &DEFAULT_8X8_INTER }, &ZIGZAG_8X8)
                }
                None => match (k, fallback) {
                    (0, None) => raster(&DEFAULT_8X8_INTRA, &ZIGZAG_8X8),
                    (1, None) => raster(&DEFAULT_8X8_INTER, &ZIGZAG_8X8),
                    (0 | 1, Some(sps)) => sps.list8x8[k],
                    _ => l8[k - 2],
                },
            };
        }
    }
    // 8x8 lists not sent (transform_8x8_mode_flag 0 in a PPS): flat, unused.
    if count < 8 {
        l8[0] = fallback.map_or([16; 64], |s| s.list8x8[0]);
        l8[1] = fallback.map_or([16; 64], |s| s.list8x8[1]);
    }
    Ok(ScalingLists { list4x4: l4, list8x8: [l8[0], l8[1]] })
}

/// The largest picture of any level, in macroblocks (MaxFS of level 6.2, table A-1).
const MAX_FRAME_MBS: u32 = 139_264;

/// Sequence parameter set (7.3.2.1.1), the fields a VA-API decoder needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sps {
    pub(crate) profile_idc: u8,
    pub(crate) level_idc: u8,
    pub(crate) id: u32,
    pub(crate) chroma_format_idc: u32,
    pub(crate) scaling: Option<ScalingLists>,
    pub(crate) log2_max_frame_num: u32,
    pub(crate) poc_type: u32,
    pub(crate) log2_max_poc_lsb: u32,
    pub(crate) delta_pic_order_always_zero: bool,
    pub(crate) offset_for_non_ref_pic: i32,
    pub(crate) offset_for_top_to_bottom_field: i32,
    pub(crate) offset_for_ref_frame: Vec<i32>,
    pub(crate) max_num_ref_frames: u32,
    pub(crate) gaps_allowed: bool,
    pub(crate) width_mbs: u32,
    pub(crate) height_mbs: u32,
    pub(crate) direct_8x8_inference: bool,
    /// Visible part: left, right, top, bottom in pixels.
    pub(crate) crop: [u32; 4],
}

impl Sps {
    pub(crate) fn parse(nal: &[u8]) -> Result<Self> {
        let rbsp = unescape(nal);
        let mut r = BitReader::new(&rbsp);
        r.u(8)?; // NAL header
        let profile_idc = r.u(8)? as u8;
        r.u(8)?; // constraint flags
        let level_idc = r.u(8)? as u8;
        let id = ue_max(&mut r, 31, "seq_parameter_set_id")?;
        let mut chroma_format_idc = 1;
        let mut scaling = None;
        if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
            chroma_format_idc = ue_max(&mut r, 3, "chroma_format_idc")?;
            if chroma_format_idc == 3 {
                r.flag()?; // separate_colour_plane_flag
            }
            let luma_depth = r.ue()?;
            let chroma_depth = r.ue()?;
            ensure!(luma_depth == 0 && chroma_depth == 0, "only 8-bit pictures are decoded");
            r.flag()?; // qpprime_y_zero_transform_bypass_flag
            if r.flag()? {
                let count = if chroma_format_idc == 3 { 12 } else { 8 };
                scaling = Some(scaling_matrix(&mut r, count, None)?);
            }
        }
        ensure!(
            chroma_format_idc == 1,
            "only 4:2:0 pictures are decoded (chroma_format_idc {chroma_format_idc})"
        );
        let log2_max_frame_num = ue_max(&mut r, 12, "log2_max_frame_num_minus4")? + 4;
        let poc_type = ue_max(&mut r, 2, "pic_order_cnt_type")?;
        let mut sps = Sps {
            profile_idc,
            level_idc,
            id,
            chroma_format_idc,
            scaling,
            log2_max_frame_num,
            poc_type,
            log2_max_poc_lsb: 0,
            delta_pic_order_always_zero: false,
            offset_for_non_ref_pic: 0,
            offset_for_top_to_bottom_field: 0,
            offset_for_ref_frame: Vec::new(),
            max_num_ref_frames: 0,
            gaps_allowed: false,
            width_mbs: 0,
            height_mbs: 0,
            direct_8x8_inference: false,
            crop: [0; 4],
        };
        if poc_type == 0 {
            sps.log2_max_poc_lsb = ue_max(&mut r, 12, "log2_max_pic_order_cnt_lsb_minus4")? + 4;
        } else if poc_type == 1 {
            sps.delta_pic_order_always_zero = r.flag()?;
            sps.offset_for_non_ref_pic = r.se()?;
            sps.offset_for_top_to_bottom_field = r.se()?;
            let n = ue_max(&mut r, 255, "num_ref_frames_in_pic_order_cnt_cycle")?;
            for _ in 0..n {
                sps.offset_for_ref_frame.push(r.se()?);
            }
        }
        sps.max_num_ref_frames = ue_max(&mut r, 16, "max_num_ref_frames")?;
        sps.gaps_allowed = r.flag()?;
        sps.width_mbs = ue_max(&mut r, 1023, "pic_width_in_mbs_minus1")? + 1;
        sps.height_mbs = ue_max(&mut r, 1023, "pic_height_in_map_units_minus1")? + 1;
        ensure!(
            sps.width_mbs * sps.height_mbs <= MAX_FRAME_MBS,
            "picture too large ({}x{} macroblocks)",
            sps.width_mbs,
            sps.height_mbs
        );
        ensure!(r.flag()?, "interlaced pictures are not decoded (frame_mbs_only_flag 0)");
        sps.direct_8x8_inference = r.flag()?;
        if r.flag()? {
            // 4:2:0: crop units of two pixels. Each within the largest picture (1024
            // macroblocks), so that the sums below cannot wrap around.
            for side in &mut sps.crop {
                *side = ue_max(&mut r, 1024 * 8 - 1, "frame_crop_offset")? * 2;
            }
            let [left, right, top, bottom] = sps.crop;
            ensure!(
                left + right < sps.width_mbs * 16 && top + bottom < sps.height_mbs * 16,
                "cropping larger than the picture"
            );
        }
        Ok(sps)
    }

    pub(crate) fn max_frame_num(&self) -> u32 {
        1 << self.log2_max_frame_num
    }

    /// Visible size.
    pub(crate) fn visible(&self) -> (u32, u32) {
        let [left, right, top, bottom] = self.crop;
        (self.width_mbs * 16 - left - right, self.height_mbs * 16 - top - bottom)
    }
}

/// Picture parameter set (7.3.2.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pps {
    pub(crate) id: u32,
    pub(crate) sps_id: u32,
    pub(crate) cabac: bool,
    pub(crate) bottom_field_pic_order_in_frame_present: bool,
    pub(crate) num_ref_idx_l0_default: u32,
    pub(crate) num_ref_idx_l1_default: u32,
    pub(crate) weighted_pred: bool,
    pub(crate) weighted_bipred_idc: u32,
    pub(crate) pic_init_qp_minus26: i32,
    pub(crate) pic_init_qs_minus26: i32,
    pub(crate) chroma_qp_index_offset: i32,
    pub(crate) deblocking_filter_control_present: bool,
    pub(crate) constrained_intra_pred: bool,
    pub(crate) redundant_pic_cnt_present: bool,
    pub(crate) transform_8x8_mode: bool,
    pub(crate) scaling: Option<ScalingLists>,
    pub(crate) second_chroma_qp_index_offset: i32,
}

impl Pps {
    /// `sps_of`: the SPS with this id, if received (its chroma format and scaling
    /// lists matter here).
    pub(crate) fn parse(nal: &[u8], sps_of: impl Fn(u32) -> Option<Sps>) -> Result<Self> {
        let rbsp = unescape(nal);
        let mut r = BitReader::new(&rbsp);
        r.u(8)?; // NAL header
        let id = ue_max(&mut r, 255, "pic_parameter_set_id")?;
        let sps_id = ue_max(&mut r, 31, "seq_parameter_set_id")?;
        let Some(sps) = sps_of(sps_id) else { bail!("PPS {id} refers to SPS {sps_id}, not received") };
        let cabac = r.flag()?;
        let bottom_field_pic_order_in_frame_present = r.flag()?;
        ensure!(r.ue()? == 0, "slice groups (FMO) are not decoded");
        let num_ref_idx_l0_default = ue_max(&mut r, 31, "num_ref_idx_l0_default_active_minus1")? + 1;
        let num_ref_idx_l1_default = ue_max(&mut r, 31, "num_ref_idx_l1_default_active_minus1")? + 1;
        let weighted_pred = r.flag()?;
        let weighted_bipred_idc = r.u(2)?;
        let pic_init_qp_minus26 = r.se()?;
        let pic_init_qs_minus26 = r.se()?;
        let chroma_qp_index_offset = r.se()?;
        let deblocking_filter_control_present = r.flag()?;
        let constrained_intra_pred = r.flag()?;
        let redundant_pic_cnt_present = r.flag()?;
        let mut pps = Pps {
            id,
            sps_id,
            cabac,
            bottom_field_pic_order_in_frame_present,
            num_ref_idx_l0_default,
            num_ref_idx_l1_default,
            weighted_pred,
            weighted_bipred_idc,
            pic_init_qp_minus26,
            pic_init_qs_minus26,
            chroma_qp_index_offset,
            deblocking_filter_control_present,
            constrained_intra_pred,
            redundant_pic_cnt_present,
            transform_8x8_mode: false,
            scaling: None,
            second_chroma_qp_index_offset: chroma_qp_index_offset,
        };
        if r.more_rbsp_data() {
            pps.transform_8x8_mode = r.flag()?;
            if r.flag()? {
                let count = 6 + if pps.transform_8x8_mode { 2 } else { 0 };
                // Fall-back rule A without an SPS matrix, else rule B.
                pps.scaling = Some(scaling_matrix(&mut r, count, sps.scaling.as_ref())?);
            }
            pps.second_chroma_qp_index_offset = r.se()?;
        }
        Ok(pps)
    }

    /// The scaling lists in effect for pictures using this PPS and `sps`.
    pub(crate) fn scaling_lists(&self, sps: &Sps) -> ScalingLists {
        self.scaling.clone().or_else(|| sps.scaling.clone()).unwrap_or(ScalingLists::FLAT)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SliceType {
    P,
    I,
}

/// A reference list modification (7.3.3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Modification {
    /// `modification_of_pic_nums_idc` 0 (`false`) or 1 (`true`), with
    /// `abs_diff_pic_num_minus1`.
    ShortTerm {
        add: bool,
        abs_diff_minus1: u32,
    },
    LongTerm(u32),
}

/// A memory management control operation (7.3.3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mmco {
    /// 1: short-term picture unused (`difference_of_pic_nums_minus1`).
    ForgetShort(u32),
    /// 2: long-term picture unused (`long_term_pic_num`).
    ForgetLong(u32),
    /// 3: short-term picture made long-term (difference, `long_term_frame_idx`).
    ShortToLong(u32, u32),
    /// 4: `max_long_term_frame_idx_plus1`.
    MaxLongTerm(u32),
    /// 5: every reference picture unused.
    ForgetAll,
    /// 6: the current picture made long-term (`long_term_frame_idx`).
    CurrentToLong(u32),
}

/// Reference marking of a reference picture (7.3.3.3).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct Marking {
    /// IDR: `long_term_reference_flag`.
    pub(crate) long_term_reference: bool,
    /// Non-IDR: `adaptive_ref_pic_marking_mode_flag` with its operations.
    pub(crate) adaptive: Option<Vec<Mmco>>,
}

/// `pred_weight_table()` for list 0 (7.3.3.2), every entry filled (defaults
/// where not sent).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct Weights {
    pub(crate) luma_log2_denom: u32,
    pub(crate) chroma_log2_denom: u32,
    pub(crate) luma_present: bool,
    pub(crate) chroma_present: bool,
    pub(crate) luma: Vec<(i32, i32)>,
    pub(crate) chroma: Vec<[(i32, i32); 2]>,
}

/// Slice header (7.3.3), frames only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SliceHeader {
    pub(crate) nal_type: u8,
    pub(crate) nal_ref_idc: u8,
    pub(crate) first_mb: u32,
    pub(crate) slice_type: SliceType,
    /// `slice_type` as sent (0-9), for drivers.
    pub(crate) slice_type_raw: u32,
    pub(crate) pps_id: u32,
    pub(crate) frame_num: u32,
    pub(crate) idr_pic_id: u32,
    pub(crate) poc_lsb: u32,
    pub(crate) delta_poc_bottom: i32,
    pub(crate) delta_poc: [i32; 2],
    pub(crate) redundant_pic_cnt: u32,
    pub(crate) num_ref_idx_l0_active: u32,
    pub(crate) modifications_l0: Vec<Modification>,
    pub(crate) weights: Option<Weights>,
    pub(crate) marking: Option<Marking>,
    pub(crate) cabac_init_idc: u32,
    pub(crate) slice_qp_delta: i32,
    pub(crate) disable_deblocking_filter_idc: u32,
    pub(crate) slice_alpha_c0_offset_div2: i32,
    pub(crate) slice_beta_offset_div2: i32,
    /// Bits of the RBSP before `slice_data()`, the NAL header byte included
    /// (VA-API's `slice_data_bit_offset`: the drivers skip the emulation
    /// prevention bytes themselves).
    pub(crate) header_bits: usize,
}

impl SliceHeader {
    pub(crate) fn idr(&self) -> bool {
        self.nal_type == NAL_IDR
    }

    pub(crate) fn has_mmco5(&self) -> bool {
        self.marking
            .as_ref()
            .and_then(|m| m.adaptive.as_ref())
            .is_some_and(|ops| ops.contains(&Mmco::ForgetAll))
    }

    /// `pps_of` and `sps_of`: the parameter sets received, by id.
    pub(crate) fn parse(
        nal: &[u8],
        pps_of: impl Fn(u32) -> Option<Pps>,
        sps_of: impl Fn(u32) -> Option<Sps>,
    ) -> Result<(Self, Pps, Sps)> {
        let rbsp = unescape(nal);
        let mut r = BitReader::new(&rbsp);
        let header = r.u(8)?;
        let nal_ref_idc = ((header >> 5) & 3) as u8;
        let nal_type = (header & 0x1f) as u8;
        let first_mb = r.ue()?;
        let slice_type_raw = ue_max(&mut r, 9, "slice_type")?;
        let slice_type = match slice_type_raw % 5 {
            0 => SliceType::P,
            2 => SliceType::I,
            1 => bail!("B slices are not decoded"),
            _ => bail!("SP and SI slices are not decoded"),
        };
        let pps_id = ue_max(&mut r, 255, "pic_parameter_set_id")?;
        let Some(pps) = pps_of(pps_id) else { bail!("slice refers to PPS {pps_id}, not received") };
        let Some(sps) = sps_of(pps.sps_id) else { bail!("PPS {pps_id} refers to a missing SPS") };
        let frame_num = r.u(sps.log2_max_frame_num)?;
        let mut h = SliceHeader {
            nal_type,
            nal_ref_idc,
            first_mb,
            slice_type,
            slice_type_raw,
            pps_id,
            frame_num,
            idr_pic_id: 0,
            poc_lsb: 0,
            delta_poc_bottom: 0,
            delta_poc: [0; 2],
            redundant_pic_cnt: 0,
            num_ref_idx_l0_active: pps.num_ref_idx_l0_default,
            modifications_l0: Vec::new(),
            weights: None,
            marking: None,
            cabac_init_idc: 0,
            slice_qp_delta: 0,
            disable_deblocking_filter_idc: 0,
            slice_alpha_c0_offset_div2: 0,
            slice_beta_offset_div2: 0,
            header_bits: 0,
        };
        if nal_type == NAL_IDR {
            ensure!(slice_type == SliceType::I, "IDR picture with a P slice");
            h.idr_pic_id = ue_max(&mut r, 65535, "idr_pic_id")?;
        }
        if sps.poc_type == 0 {
            h.poc_lsb = r.u(sps.log2_max_poc_lsb)?;
            if pps.bottom_field_pic_order_in_frame_present {
                h.delta_poc_bottom = r.se()?;
            }
        } else if sps.poc_type == 1 && !sps.delta_pic_order_always_zero {
            h.delta_poc[0] = r.se()?;
            if pps.bottom_field_pic_order_in_frame_present {
                h.delta_poc[1] = r.se()?;
            }
        }
        if pps.redundant_pic_cnt_present {
            h.redundant_pic_cnt = ue_max(&mut r, 127, "redundant_pic_cnt")?;
        }
        if slice_type == SliceType::P {
            if r.flag()? {
                h.num_ref_idx_l0_active = ue_max(&mut r, 31, "num_ref_idx_l0_active_minus1")? + 1;
            }
            // ref_pic_list_modification()
            if r.flag()? {
                loop {
                    match r.ue()? {
                        0 => h
                            .modifications_l0
                            .push(Modification::ShortTerm { add: false, abs_diff_minus1: r.ue()? }),
                        1 => h
                            .modifications_l0
                            .push(Modification::ShortTerm { add: true, abs_diff_minus1: r.ue()? }),
                        2 => h.modifications_l0.push(Modification::LongTerm(r.ue()?)),
                        3 => break,
                        idc => bail!("modification_of_pic_nums_idc {idc}"),
                    }
                    ensure!(h.modifications_l0.len() <= 32, "too many reference list modifications");
                }
            }
            if pps.weighted_pred {
                h.weights = Some(pred_weight_table(&mut r, h.num_ref_idx_l0_active)?);
            }
        }
        if nal_ref_idc != 0 {
            let mut marking = Marking::default();
            if nal_type == NAL_IDR {
                r.flag()?; // no_output_of_prior_pics_flag
                marking.long_term_reference = r.flag()?;
            } else if r.flag()? {
                let mut ops = Vec::new();
                loop {
                    let op = match r.ue()? {
                        0 => break,
                        1 => Mmco::ForgetShort(r.ue()?),
                        2 => Mmco::ForgetLong(r.ue()?),
                        3 => Mmco::ShortToLong(r.ue()?, r.ue()?),
                        4 => Mmco::MaxLongTerm(r.ue()?),
                        5 => Mmco::ForgetAll,
                        6 => Mmco::CurrentToLong(r.ue()?),
                        op => bail!("memory_management_control_operation {op}"),
                    };
                    ops.push(op);
                    ensure!(ops.len() <= 66, "too many memory management operations");
                }
                marking.adaptive = Some(ops);
            }
            h.marking = Some(marking);
        }
        if pps.cabac && slice_type != SliceType::I {
            h.cabac_init_idc = ue_max(&mut r, 2, "cabac_init_idc")?;
        }
        h.slice_qp_delta = r.se()?;
        if pps.deblocking_filter_control_present {
            h.disable_deblocking_filter_idc = ue_max(&mut r, 2, "disable_deblocking_filter_idc")?;
            if h.disable_deblocking_filter_idc != 1 {
                h.slice_alpha_c0_offset_div2 = r.se()?;
                h.slice_beta_offset_div2 = r.se()?;
            }
        }
        h.header_bits = r.position();
        Ok((h, pps, sps))
    }
}

fn pred_weight_table(r: &mut BitReader, count: u32) -> Result<Weights> {
    let luma_log2_denom = ue_max(r, 7, "luma_log2_weight_denom")?;
    let chroma_log2_denom = ue_max(r, 7, "chroma_log2_weight_denom")?;
    let mut w = Weights { luma_log2_denom, chroma_log2_denom, ..Default::default() };
    for _ in 0..count {
        if r.flag()? {
            w.luma_present = true;
            w.luma.push((r.se()?, r.se()?));
        } else {
            w.luma.push((1 << luma_log2_denom, 0));
        }
        if r.flag()? {
            w.chroma_present = true;
            w.chroma.push([(r.se()?, r.se()?), (r.se()?, r.se()?)]);
        } else {
            let default = (1 << chroma_log2_denom, 0);
            w.chroma.push([default, default]);
        }
    }
    Ok(w)
}

/// Picture order count state between pictures (8.2.1). The sums wrap: a stream
/// that goes beyond 32 bits is not valid, and comes from the other computer.
#[derive(Default, Debug)]
pub(crate) struct PocState {
    prev_poc_msb: i32,
    prev_poc_lsb: i32,
    prev_frame_num: u32,
    prev_frame_num_offset: i32,
}

impl PocState {
    /// Top and bottom field order counts of the picture of `h`. To be followed
    /// by [`PocState::after`] once the picture is decoded.
    pub(crate) fn compute(&self, sps: &Sps, h: &SliceHeader) -> (i32, i32, i32) {
        let max_frame_num = sps.max_frame_num() as i32;
        let frame_num = h.frame_num as i32;
        let frame_num_offset = if h.idr() {
            0
        } else if self.prev_frame_num as i32 > frame_num {
            self.prev_frame_num_offset.wrapping_add(max_frame_num)
        } else {
            self.prev_frame_num_offset
        };
        match sps.poc_type {
            0 => {
                let (prev_msb, prev_lsb) =
                    if h.idr() { (0, 0) } else { (self.prev_poc_msb, self.prev_poc_lsb) };
                let max_lsb = 1i32 << sps.log2_max_poc_lsb;
                let lsb = h.poc_lsb as i32;
                let msb = if lsb < prev_lsb && prev_lsb - lsb >= max_lsb / 2 {
                    prev_msb.wrapping_add(max_lsb)
                } else if lsb > prev_lsb && lsb - prev_lsb > max_lsb / 2 {
                    prev_msb.wrapping_sub(max_lsb)
                } else {
                    prev_msb
                };
                let top = msb.wrapping_add(lsb);
                (top, top.wrapping_add(h.delta_poc_bottom), msb)
            }
            1 => {
                let cycle = sps.offset_for_ref_frame.len() as i32;
                let mut abs_frame_num = if cycle != 0 { frame_num_offset.wrapping_add(frame_num) } else { 0 };
                if h.nal_ref_idc == 0 && abs_frame_num > 0 {
                    abs_frame_num -= 1;
                }
                let mut expected = 0i32;
                if abs_frame_num > 0 {
                    let delta_cycle = sps.offset_for_ref_frame.iter().fold(0i32, |a, b| a.wrapping_add(*b));
                    let cycle_cnt = (abs_frame_num - 1) / cycle;
                    let in_cycle = (abs_frame_num - 1) % cycle;
                    expected = cycle_cnt.wrapping_mul(delta_cycle);
                    for offset in &sps.offset_for_ref_frame[..=in_cycle as usize] {
                        expected = expected.wrapping_add(*offset);
                    }
                }
                if h.nal_ref_idc == 0 {
                    expected = expected.wrapping_add(sps.offset_for_non_ref_pic);
                }
                let top = expected.wrapping_add(h.delta_poc[0]);
                let bottom =
                    top.wrapping_add(sps.offset_for_top_to_bottom_field).wrapping_add(h.delta_poc[1]);
                (top, bottom, frame_num_offset)
            }
            _ => {
                let twice = frame_num_offset.wrapping_add(frame_num).wrapping_mul(2);
                let temp = if h.idr() {
                    0
                } else if h.nal_ref_idc == 0 {
                    twice.wrapping_sub(1)
                } else {
                    twice
                };
                (temp, temp, frame_num_offset)
            }
        }
    }

    /// After decoding the picture of `h` with `compute`'s result `(top, bottom,
    /// extra)` (the POC MSB for type 0, FrameNumOffset otherwise).
    pub(crate) fn after(&mut self, sps: &Sps, h: &SliceHeader, (top, bottom, extra): (i32, i32, i32)) {
        let mmco5 = h.has_mmco5();
        if sps.poc_type == 0 {
            if h.nal_ref_idc != 0 {
                if mmco5 {
                    // 8.2.1: the picture's POC becomes relative to itself.
                    self.prev_poc_msb = 0;
                    self.prev_poc_lsb = top.wrapping_sub(top.min(bottom));
                } else {
                    self.prev_poc_msb = extra;
                    self.prev_poc_lsb = h.poc_lsb as i32;
                }
            }
        } else {
            self.prev_frame_num_offset = if mmco5 { 0 } else { extra };
        }
        self.prev_frame_num = if mmco5 { 0 } else { h.frame_num };
    }

    /// A frame missing from the stream (gap in frame_num, 8.2.5.2): FrameNumOffset
    /// moves on as for a reference picture.
    pub(crate) fn skipped(&mut self, sps: &Sps, frame_num: u32) {
        if sps.poc_type != 0 && self.prev_frame_num > frame_num {
            self.prev_frame_num_offset = self.prev_frame_num_offset.wrapping_add(sps.max_frame_num() as i32);
        }
        self.prev_frame_num = frame_num;
    }
}

/// A picture of the decoded picture buffer used for reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RefPic<S> {
    pub(crate) surface: S,
    pub(crate) frame_num: u32,
    pub(crate) long_term: Option<u32>,
    pub(crate) top_poc: i32,
    pub(crate) bottom_poc: i32,
    /// Made up for a gap in frame_num (8.2.5.2), with another picture's surface.
    pub(crate) non_existing: bool,
}

/// The reference pictures (frames only), with their marking (8.2.4, 8.2.5).
#[derive(Debug)]
pub(crate) struct Dpb<S> {
    pub(crate) refs: Vec<RefPic<S>>,
    /// MaxLongTermFrameIdx; `None`: "no long-term frame indices".
    max_long_term_idx: Option<u32>,
    /// frame_num of the last reference picture (PrevRefFrameNum).
    prev_ref_frame_num: u32,
}

impl<S: Copy + PartialEq + std::fmt::Debug> Default for Dpb<S> {
    fn default() -> Self {
        Self { refs: Vec::new(), max_long_term_idx: None, prev_ref_frame_num: 0 }
    }
}

impl<S: Copy + PartialEq + std::fmt::Debug> Dpb<S> {
    pub(crate) fn clear(&mut self) {
        self.refs.clear();
        self.max_long_term_idx = None;
        self.prev_ref_frame_num = 0;
    }

    /// PicNum of a short-term frame for the current `frame_num` (8.2.4.1).
    fn pic_num(r: &RefPic<S>, frame_num: u32, max_frame_num: u32) -> i32 {
        if r.frame_num > frame_num { r.frame_num as i32 - max_frame_num as i32 } else { r.frame_num as i32 }
    }

    /// The frame_num values missing before the picture of `h` (8.2.5.2), in order:
    /// the last 16, all that the buffer can hold (a header may skip 65,535).
    pub(crate) fn gap(&self, sps: &Sps, h: &SliceHeader) -> Vec<u32> {
        if h.idr() || self.refs.is_empty() {
            return Vec::new();
        }
        let max = sps.max_frame_num();
        let previous = self.prev_ref_frame_num % max;
        if h.frame_num == previous {
            return Vec::new();
        }
        let missing = (h.frame_num + max - previous - 1) % max;
        (1..=missing.min(16)).rev().map(|back| (h.frame_num + max - back) % max).collect()
    }

    /// Adds a frame for a missing frame_num with `surface` (the latest
    /// reference's picture): sliding window, then short-term (8.2.5.2).
    pub(crate) fn add_non_existing(&mut self, sps: &Sps, frame_num: u32, surface: S) -> Result<()> {
        self.sliding_window(sps, frame_num)?;
        self.refs.push(RefPic {
            surface,
            frame_num,
            long_term: None,
            top_poc: 0,
            bottom_poc: 0,
            non_existing: true,
        });
        self.prev_ref_frame_num = frame_num;
        Ok(())
    }

    fn sliding_window(&mut self, sps: &Sps, frame_num: u32) -> Result<()> {
        let max = sps.max_num_ref_frames.max(1) as usize;
        while self.refs.len() >= max {
            let max_frame_num = sps.max_frame_num();
            let oldest = self
                .refs
                .iter()
                .enumerate()
                .filter(|(_, r)| r.long_term.is_none())
                .min_by_key(|(_, r)| Self::pic_num(r, frame_num, max_frame_num))
                .map(|(i, _)| i);
            let Some(i) = oldest else { bail!("reference buffer full of long-term pictures") };
            self.refs.remove(i);
        }
        Ok(())
    }

    /// The initial reference list 0 of a P slice (8.2.4.2.1): short-term frames by
    /// descending PicNum, then long-term by ascending LongTermPicNum.
    fn initial_list(&self, frame_num: u32, max_frame_num: u32) -> Vec<RefPic<S>> {
        let mut short: Vec<RefPic<S>> = self.refs.iter().filter(|r| r.long_term.is_none()).copied().collect();
        short.sort_by_key(|r| std::cmp::Reverse(Self::pic_num(r, frame_num, max_frame_num)));
        let mut long: Vec<RefPic<S>> = self.refs.iter().filter(|r| r.long_term.is_some()).copied().collect();
        long.sort_by_key(|r| r.long_term);
        short.extend(long);
        short
    }

    /// Reference list 0 of a P slice, initialised and modified (8.2.4.2, 8.2.4.3):
    /// `num_ref_idx_l0_active` entries, `None` where no picture is.
    pub(crate) fn list0(&self, sps: &Sps, h: &SliceHeader) -> Result<Vec<Option<RefPic<S>>>> {
        let max_frame_num = sps.max_frame_num();
        let n = h.num_ref_idx_l0_active as usize;
        let mut list: Vec<Option<RefPic<S>>> =
            self.initial_list(h.frame_num, max_frame_num).into_iter().map(Some).collect();
        list.resize(n.max(list.len()), None);
        list.truncate(n);
        let curr = h.frame_num as i32;
        let max = max_frame_num as i32;
        let mut pred = curr;
        for (idx, m) in h.modifications_l0.iter().enumerate() {
            ensure!(idx < n, "more reference list modifications than references");
            let pick = match *m {
                Modification::ShortTerm { add, abs_diff_minus1 } => {
                    ensure!(abs_diff_minus1 < max_frame_num, "abs_diff_pic_num_minus1 out of range");
                    let diff = abs_diff_minus1 as i32 + 1;
                    let mut no_wrap = if add { pred + diff } else { pred - diff };
                    if no_wrap < 0 {
                        no_wrap += max;
                    } else if no_wrap >= max {
                        no_wrap -= max;
                    }
                    pred = no_wrap;
                    let pic_num = if no_wrap > curr { no_wrap - max } else { no_wrap };
                    self.refs
                        .iter()
                        .find(|r| {
                            r.long_term.is_none() && Self::pic_num(r, h.frame_num, max_frame_num) == pic_num
                        })
                        .copied()
                        .ok_or_else(|| anyhow::anyhow!("reference picture {pic_num} not in the buffer"))?
                }
                Modification::LongTerm(num) => {
                    self.refs
                        .iter()
                        .find(|r| r.long_term == Some(num))
                        .copied()
                        .ok_or_else(|| anyhow::anyhow!("long-term reference {num} not in the buffer"))?
                }
            };
            // 8-37/8-38: insert at idx, then remove the later copy of it.
            list.insert(idx, Some(pick));
            let mut kept = idx + 1;
            for i in idx + 1..list.len() {
                if list[i] != Some(pick) {
                    list[kept] = list[i];
                    kept += 1;
                }
            }
            list.truncate(kept);
            list.resize(n, None);
        }
        Ok(list)
    }

    /// Marks the picture just decoded (8.2.5): `current` with its POCs.
    pub(crate) fn mark(&mut self, sps: &Sps, h: &SliceHeader, current: RefPic<S>) -> Result<()> {
        let Some(marking) = &h.marking else { return Ok(()) };
        let max_frame_num = sps.max_frame_num();
        let mut current = RefPic { long_term: None, non_existing: false, ..current };
        if h.idr() {
            self.refs.clear();
            if marking.long_term_reference {
                current.long_term = Some(0);
                self.max_long_term_idx = Some(0);
            } else {
                self.max_long_term_idx = None;
            }
        } else if let Some(ops) = &marking.adaptive {
            // As a PicNum: below any real one for a difference out of range.
            let pic_num_of =
                |diff: u32| (i64::from(h.frame_num) - i64::from(diff) - 1).max(i32::MIN.into()) as i32;
            for op in ops {
                match *op {
                    Mmco::ForgetShort(diff) => {
                        let pic_num = pic_num_of(diff);
                        self.refs.retain(|r| {
                            r.long_term.is_some() || Self::pic_num(r, h.frame_num, max_frame_num) != pic_num
                        });
                    }
                    Mmco::ForgetLong(num) => self.refs.retain(|r| r.long_term != Some(num)),
                    Mmco::ShortToLong(diff, idx) => {
                        let pic_num = pic_num_of(diff);
                        self.refs.retain(|r| r.long_term != Some(idx));
                        if let Some(r) = self.refs.iter_mut().find(|r| {
                            r.long_term.is_none() && Self::pic_num(r, h.frame_num, max_frame_num) == pic_num
                        }) {
                            r.long_term = Some(idx);
                        }
                    }
                    Mmco::MaxLongTerm(plus1) => {
                        self.max_long_term_idx = plus1.checked_sub(1);
                        let max = self.max_long_term_idx;
                        self.refs.retain(|r| match (r.long_term, max) {
                            (Some(i), Some(m)) => i <= m,
                            (Some(_), None) => false,
                            (None, _) => true,
                        });
                    }
                    Mmco::ForgetAll => {
                        self.refs.clear();
                        self.max_long_term_idx = None;
                    }
                    Mmco::CurrentToLong(idx) => {
                        self.refs.retain(|r| r.long_term != Some(idx));
                        current.long_term = Some(idx);
                    }
                }
            }
        } else {
            self.sliding_window(sps, h.frame_num)?;
        }
        if h.has_mmco5() {
            // 8.2.1: after operation 5 the picture counts as frame_num 0, POC
            // relative to itself.
            let temp = current.top_poc.min(current.bottom_poc);
            current.top_poc = current.top_poc.wrapping_sub(temp);
            current.bottom_poc = current.bottom_poc.wrapping_sub(temp);
            current.frame_num = 0;
        }
        if current.long_term.is_none() {
            // Adaptive marking may leave the buffer full (a broken stream).
            ensure!(self.refs.len() < sps.max_num_ref_frames.max(1) as usize, "reference buffer overflow");
        }
        self.prev_ref_frame_num = current.frame_num;
        self.refs.push(current);
        ensure!(self.refs.len() <= 16, "more than 16 reference pictures");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bits written for the tests.
    #[derive(Default)]
    struct Bits {
        bytes: Vec<u8>,
        acc: u8,
        n: u32,
    }

    impl Bits {
        fn u(&mut self, bits: u32, value: u32) -> &mut Self {
            for i in (0..bits).rev() {
                self.acc = (self.acc << 1) | ((value >> i) & 1) as u8;
                self.n += 1;
                if self.n == 8 {
                    self.bytes.push(self.acc);
                    self.acc = 0;
                    self.n = 0;
                }
            }
            self
        }
        fn ue(&mut self, value: u32) -> &mut Self {
            let v = u64::from(value) + 1;
            let len = 64 - v.leading_zeros();
            self.u(len - 1, 0);
            for i in (0..len).rev() {
                self.u(1, ((v >> i) & 1) as u32);
            }
            self
        }
        fn se(&mut self, value: i32) -> &mut Self {
            let mapped = if value > 0 { 2 * value.unsigned_abs() - 1 } else { 2 * value.unsigned_abs() };
            self.ue(mapped)
        }
        /// RBSP trailing bits, emulation prevention; no start code.
        fn nal(&mut self) -> Vec<u8> {
            self.u(1, 1);
            while self.n != 0 {
                self.u(1, 0);
            }
            let mut out = Vec::new();
            let mut zeros = 0;
            for &byte in &self.bytes {
                if zeros == 2 && byte <= 3 {
                    out.push(3);
                    zeros = 0;
                }
                zeros = if byte == 0 { zeros + 1 } else { 0 };
                out.push(byte);
            }
            out
        }
    }

    fn sps_baseline() -> Sps {
        let mut b = Bits::default();
        b.u(8, 0x67).u(8, 66).u(8, 0xc0).u(8, 30).ue(0);
        b.ue(0); // log2_max_frame_num_minus4: 16 frames
        b.ue(2); // poc type 2
        b.ue(4); // max_num_ref_frames
        b.u(1, 0); // gaps
        b.ue(19).ue(14); // 320x240
        b.u(1, 1).u(1, 1).u(1, 0).u(1, 0); // frame_mbs_only, direct8x8, crop, vui
        Sps::parse(&b.nal()).unwrap()
    }

    fn pps(sps: &Sps, weighted: bool) -> Pps {
        let mut b = Bits::default();
        b.u(8, 0x68).ue(0).ue(0).u(1, 0).u(1, 0).ue(0).ue(3).ue(0).u(1, u32::from(weighted)).u(2, 0);
        b.se(0).se(0).se(0).u(1, 1).u(1, 0).u(1, 0);
        let sps = sps.clone();
        Pps::parse(&b.nal(), move |id| (id == 0).then(|| sps.clone())).unwrap()
    }

    #[test]
    fn nal_units_and_emulation() {
        let data = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 0, 0, 3, 1, 0, 0, 0, 0, 1, 0x65, 9];
        let units = nal_units(&data);
        assert_eq!(units, [&[0x67, 1, 2][..], &[0x68, 0, 0, 3, 1], &[0x65, 9]]);
        assert_eq!(unescape(units[1]), [0x68, 0, 0, 1]);
        assert_eq!(unescape(&[0, 0, 3, 0, 0, 3]), [0, 0, 0, 0]);
    }

    #[test]
    fn exp_golomb() {
        let mut b = Bits::default();
        b.ue(0).ue(1).ue(7).se(-3).se(2).ue(65535);
        let data = b.nal();
        let mut r = BitReader::new(&data);
        assert_eq!(r.ue().unwrap(), 0);
        assert_eq!(r.ue().unwrap(), 1);
        assert_eq!(r.ue().unwrap(), 7);
        assert_eq!(r.se().unwrap(), -3);
        assert_eq!(r.se().unwrap(), 2);
        assert_eq!(r.ue().unwrap(), 65535);
        assert!(!r.more_rbsp_data());
    }

    #[test]
    fn sps_fields_and_crop() {
        let sps = sps_baseline();
        assert_eq!((sps.width_mbs, sps.height_mbs, sps.max_num_ref_frames), (20, 15, 4));
        assert_eq!(sps.visible(), (320, 240));
        // High profile, 1080p cropped, scaling matrix with only list 0 sent.
        let mut b = Bits::default();
        b.u(8, 0x67).u(8, 100).u(8, 0).u(8, 41).ue(0);
        b.ue(1).ue(0).ue(0).u(1, 0);
        b.u(1, 1); // seq_scaling_matrix_present_flag
        b.u(1, 1); // list 0 present: useDefaultScalingMatrixFlag (delta -8)
        b.se(-8);
        for _ in 1..8 {
            b.u(1, 0);
        }
        b.ue(12).ue(0).ue(4).ue(1).u(1, 0).ue(119).ue(67).u(1, 1).u(1, 1);
        b.u(1, 1).ue(0).ue(0).ue(0).ue(4).u(1, 0);
        let sps = Sps::parse(&b.nal()).unwrap();
        assert_eq!(sps.visible(), (1920, 1080));
        assert_eq!(sps.log2_max_poc_lsb, 8);
        let lists = sps.scaling.clone().unwrap();
        let intra = raster(&DEFAULT_4X4_INTRA, &ZIGZAG_4X4);
        // Rule A: 1 and 2 copy 0; 3 is the default inter.
        assert_eq!(lists.list4x4[0], intra);
        assert_eq!(lists.list4x4[2], intra);
        assert_eq!(lists.list4x4[3], raster(&DEFAULT_4X4_INTER, &ZIGZAG_4X4));
        assert_eq!(lists.list8x8[1], raster(&DEFAULT_8X8_INTER, &ZIGZAG_8X8));
        assert_eq!(intra[1], 13); // zig-zag 1 = raster 1
        assert_eq!(intra[4], 13); // zig-zag 2 = raster 4
        assert_eq!(intra[2], 20); // zig-zag 5 = raster 2
    }

    #[test]
    fn hostile_crop_and_size_refused() {
        // `size` in macroblocks, `crop`: left, right, top, bottom in units of two pixels.
        let parse = |size: (u32, u32), crop: [u32; 4]| {
            let mut b = Bits::default();
            b.u(8, 0x67).u(8, 66).u(8, 0xc0).u(8, 30).ue(0).ue(0).ue(2).ue(4).u(1, 0);
            b.ue(size.0 - 1).ue(size.1 - 1).u(1, 1).u(1, 1).u(1, 1);
            for side in crop {
                b.ue(side);
            }
            Sps::parse(&b.u(1, 0).nal())
        };
        assert_eq!(parse((20, 15), [1, 2, 3, 4]).unwrap().visible(), (314, 226));
        // Twice this wraps to 0, or the sum of the two sides does.
        for big in [1 << 31, 1 << 30, u32::MAX / 2, 8192] {
            for crop in [[big, 0, 0, 0], [big, big, 0, 0], [0, 0, big, 0], [0, 0, big, big]] {
                assert!(parse((20, 15), crop).is_err(), "{crop:?}");
            }
        }
        // The whole picture cut away.
        assert!(parse((20, 15), [80, 80, 0, 0]).is_err());
        assert!(parse((20, 15), [0, 0, 60, 60]).is_err());
        // 8K is fine, the largest the fields can say is not.
        assert_eq!(parse((480, 270), [0; 4]).unwrap().visible(), (7680, 4320));
        assert!(parse((1024, 1024), [0; 4]).is_err());
    }

    #[test]
    fn interlaced_and_high_bit_depth_refused() {
        let mut b = Bits::default();
        b.u(8, 0x67).u(8, 77).u(8, 0).u(8, 30).ue(0).ue(0).ue(2).ue(1).u(1, 0).ue(19).ue(14).u(1, 0);
        let e = Sps::parse(&b.nal()).unwrap_err();
        assert!(format!("{e}").contains("interlaced"), "{e}");
        let mut b = Bits::default();
        b.u(8, 0x67).u(8, 110).u(8, 0).u(8, 30).ue(0).ue(1).ue(2).ue(2);
        assert!(format!("{}", Sps::parse(&b.nal()).unwrap_err()).contains("8-bit"));
    }

    /// A P slice header with modifications, weights and adaptive marking.
    fn p_slice(sps: &Sps, pps: &Pps, frame_num: u32, f: impl FnOnce(&mut Bits)) -> SliceHeader {
        let mut b = Bits::default();
        b.u(8, 0x41).ue(0).ue(5).ue(0).u(sps.log2_max_frame_num, frame_num);
        f(&mut b);
        let (sps, pps) = (sps.clone(), pps.clone());
        SliceHeader::parse(&b.nal(), |_| Some(pps.clone()), |_| Some(sps.clone())).unwrap().0
    }

    fn idr(sps: &Sps, pps: &Pps) -> SliceHeader {
        let mut b = Bits::default();
        b.u(8, 0x65).ue(0).ue(7).ue(0).u(sps.log2_max_frame_num, 0).ue(0);
        b.u(1, 0).u(1, 0); // marking
        b.se(0).ue(0).se(0).se(0);
        let (sps, pps) = (sps.clone(), pps.clone());
        SliceHeader::parse(&b.nal(), |_| Some(pps.clone()), |_| Some(sps.clone())).unwrap().0
    }

    fn pic(surface: u32, h: &SliceHeader) -> RefPic<u32> {
        RefPic {
            surface,
            frame_num: h.frame_num,
            long_term: None,
            top_poc: 0,
            bottom_poc: 0,
            non_existing: false,
        }
    }

    #[test]
    fn slice_header_fields() {
        let sps = sps_baseline();
        let pps = pps(&sps, true);
        let h = p_slice(&sps, &pps, 3, |b| {
            b.u(1, 1).ue(1); // two active references
            b.u(1, 1).ue(0).ue(1).ue(2).ue(5).ue(3); // modifications
            b.ue(6).ue(5); // weights: denominators
            b.u(1, 1).se(70).se(-2).u(1, 0); // ref 0 luma only
            b.u(1, 0).u(1, 1).se(30).se(1).se(31).se(-1); // ref 1 chroma only
            b.u(1, 1).ue(1).ue(0).ue(4).ue(1).ue(0); // marking: 1(0), 4(1)
            b.se(-3).ue(0).se(1).se(-1);
        });
        assert_eq!(h.slice_type, SliceType::P);
        assert_eq!(h.num_ref_idx_l0_active, 2);
        assert_eq!(
            h.modifications_l0,
            [Modification::ShortTerm { add: false, abs_diff_minus1: 1 }, Modification::LongTerm(5)]
        );
        let w = h.weights.as_ref().unwrap();
        assert_eq!(w.luma, [(70, -2), (64, 0)]);
        assert_eq!(w.chroma, [[(32, 0), (32, 0)], [(30, 1), (31, -1)]]);
        assert_eq!(
            h.marking.as_ref().unwrap().adaptive.as_deref(),
            Some(&[Mmco::ForgetShort(0), Mmco::MaxLongTerm(1)][..])
        );
        assert_eq!((h.slice_qp_delta, h.slice_alpha_c0_offset_div2, h.slice_beta_offset_div2), (-3, 1, -1));
    }

    #[test]
    fn sliding_window_and_lists() {
        let sps = sps_baseline(); // 4 references, 16 frame numbers
        let pps = pps(&sps, false);
        let mut dpb = Dpb::<u32>::default();
        let h = idr(&sps, &pps);
        dpb.mark(&sps, &h, pic(100, &h)).unwrap();
        // frame_num 1..=6 with plain P slices: the window keeps the last four.
        for n in 1..=6 {
            let h = p_slice(&sps, &pps, n, |b| {
                b.u(1, 0).u(1, 0).u(1, 0).se(0).ue(0).se(0).se(0);
            });
            let list = dpb.list0(&sps, &h).unwrap();
            assert_eq!(list[0].unwrap().frame_num, n - 1, "the previous frame first");
            dpb.mark(&sps, &h, pic(100 + n, &h)).unwrap();
        }
        let mut nums: Vec<u32> = dpb.refs.iter().map(|r| r.frame_num).collect();
        nums.sort();
        assert_eq!(nums, [3, 4, 5, 6]);
        // List 0 for frame 7: 6, 5, 4, 3 (4 active, PPS default); swap with a
        // modification: picNum 4 first (abs_diff 3 from 7), then the rest.
        let h = p_slice(&sps, &pps, 7, |b| {
            b.u(1, 0).u(1, 1).ue(0).ue(2).ue(3).u(1, 0).se(0).ue(0).se(0).se(0);
        });
        let list: Vec<u32> = dpb.list0(&sps, &h).unwrap().into_iter().map(|r| r.unwrap().frame_num).collect();
        assert_eq!(list, [4, 6, 5, 3]);
        // frame_num wraps at 16: after 15 comes 0, PicNum of 15 is -1.
        for n in 7..=17 {
            let h = p_slice(&sps, &pps, n % 16, |b| {
                b.u(1, 0).u(1, 0).u(1, 0).se(0).ue(0).se(0).se(0);
            });
            dpb.mark(&sps, &h, pic(200 + n, &h)).unwrap();
        }
        let h = p_slice(&sps, &pps, 2, |b| {
            b.u(1, 0).u(1, 0).u(1, 0).se(0).ue(0).se(0).se(0);
        });
        let list: Vec<u32> = dpb.list0(&sps, &h).unwrap().into_iter().map(|r| r.unwrap().frame_num).collect();
        assert_eq!(list, [1, 0, 15, 14]);
    }

    #[test]
    fn long_term_marking() {
        let sps = sps_baseline();
        let pps = pps(&sps, false);
        let mut dpb = Dpb::<u32>::default();
        let h = idr(&sps, &pps);
        dpb.mark(&sps, &h, pic(1, &h)).unwrap();
        // Frame 1 keeps itself as long-term 0 (operation 4 then 6).
        let h = p_slice(&sps, &pps, 1, |b| {
            b.u(1, 0).u(1, 0).u(1, 1).ue(4).ue(2).ue(6).ue(0).ue(0).se(0).ue(0).se(0).se(0);
        });
        dpb.mark(&sps, &h, pic(2, &h)).unwrap();
        // Frame 2: frame 0 (picNum 0 = 2 - (1 + 1)) to long-term 1.
        let h = p_slice(&sps, &pps, 2, |b| {
            b.u(1, 0).u(1, 0).u(1, 1).ue(3).ue(1).ue(1).ue(0).se(0).ue(0).se(0).se(0);
        });
        dpb.mark(&sps, &h, pic(3, &h)).unwrap();
        let h = p_slice(&sps, &pps, 3, |b| {
            b.u(1, 0).u(1, 0).u(1, 0).se(0).ue(0).se(0).se(0);
        });
        let list: Vec<(u32, Option<u32>)> =
            dpb.list0(&sps, &h).unwrap().into_iter().flatten().map(|r| (r.surface, r.long_term)).collect();
        // Short-term first (frame 2), then long-term by index.
        assert_eq!(list, [(3, None), (2, Some(0)), (1, Some(1))]);
        // A slice that asks for long-term 1 first.
        let h = p_slice(&sps, &pps, 3, |b| {
            b.u(1, 0).u(1, 1).ue(2).ue(1).ue(3).u(1, 0).se(0).ue(0).se(0).se(0);
        });
        let list: Vec<u32> = dpb.list0(&sps, &h).unwrap().into_iter().flatten().map(|r| r.surface).collect();
        assert_eq!(list, [1, 3, 2]);
        // A long-term picture asked for and missing: an error, not a guess.
        let h = p_slice(&sps, &pps, 3, |b| {
            b.u(1, 0).u(1, 1).ue(2).ue(7).ue(3).u(1, 0).se(0).ue(0).se(0).se(0);
        });
        assert!(dpb.list0(&sps, &h).is_err());
    }

    #[test]
    fn gaps_in_frame_num() {
        let sps = sps_baseline();
        let pps = pps(&sps, false);
        let mut dpb = Dpb::<u32>::default();
        let h = idr(&sps, &pps);
        dpb.mark(&sps, &h, pic(1, &h)).unwrap();
        let h = p_slice(&sps, &pps, 3, |b| {
            b.u(1, 0).u(1, 0).u(1, 0).se(0).ue(0).se(0).se(0);
        });
        assert_eq!(dpb.gap(&sps, &h), [1, 2]);
        for n in dpb.gap(&sps, &h) {
            dpb.add_non_existing(&sps, n, 1).unwrap();
        }
        assert!(dpb.gap(&sps, &h).is_empty());
        // Around the end of the numbers (16 here), and a long gap: the last 16.
        dpb.prev_ref_frame_num = 14;
        assert_eq!(dpb.gap(&sps, &h), [15, 0, 1, 2]);
        dpb.prev_ref_frame_num = 3;
        assert!(dpb.gap(&sps, &h).is_empty());
        let long = Sps { log2_max_frame_num: 16, ..sps.clone() };
        dpb.prev_ref_frame_num = 4;
        let missing = dpb.gap(&long, &h);
        assert_eq!((missing.len(), missing[0], missing[15]), (16, 65523, 2));
        dpb.prev_ref_frame_num = 2;
        let list = dpb.list0(&sps, &h).unwrap();
        assert_eq!(list[0].unwrap().frame_num, 2);
        assert!(list[0].unwrap().non_existing);
    }

    /// An OpenH264 stream (the software encoder of every agent) parsed and
    /// followed through the reference buffer: each P frame refers first to the
    /// frame before it.
    #[test]
    fn openh264_stream() {
        use crate::{BgraImage, EncoderSettings, OpenH264Encoder, VideoEncoder};
        let (w, h) = (200usize, 120usize);
        let mut enc = OpenH264Encoder::new(EncoderSettings::default()).unwrap();
        let (mut sps, mut pps): (Option<Sps>, Option<Pps>) = (None, None);
        let mut dpb = Dpb::<u32>::default();
        let mut poc = PocState::default();
        let mut previous: Option<u32> = None;
        for t in 0..30usize {
            let data: Vec<u8> = (0..w * h * 4)
                .map(|i| if (i / 4) % w > t * 4 && (i / 4) % w < t * 4 + 30 { 0 } else { 200 })
                .collect();
            let image = BgraImage { width: w as u32, height: h as u32, stride: w * 4, data: &data };
            let Some(frame) = enc.encode(&image, t == 0 || t == 20).unwrap() else { continue };
            for nal in nal_units(&frame.data) {
                match nal[0] & 0x1f {
                    NAL_SPS => sps = Some(Sps::parse(nal).unwrap()),
                    NAL_PPS => pps = Some(Pps::parse(nal, |_| sps.clone()).unwrap()),
                    NAL_SLICE | NAL_IDR => {
                        let (hd, _, s) = SliceHeader::parse(nal, |_| pps.clone(), |_| sps.clone()).unwrap();
                        if hd.first_mb != 0 {
                            continue;
                        }
                        assert_eq!(s.visible(), (200, 120));
                        assert_eq!(hd.idr(), t == 0 || t == 20, "frame {t}");
                        if hd.slice_type == SliceType::P {
                            let list = dpb.list0(&s, &hd).unwrap();
                            assert_eq!(list[0].unwrap().surface, previous.unwrap(), "frame {t}");
                        }
                        let p = poc.compute(&s, &hd);
                        dpb.mark(
                            &s,
                            &hd,
                            RefPic {
                                surface: t as u32,
                                frame_num: hd.frame_num,
                                long_term: None,
                                top_poc: p.0,
                                bottom_poc: p.1,
                                non_existing: false,
                            },
                        )
                        .unwrap();
                        poc.after(&s, &hd, p);
                        previous = Some(t as u32);
                    }
                    _ => {}
                }
            }
        }
        assert!(previous.is_some());
    }

    /// Numbers no encoder sends, at the ends of what the syntax can say: errors or
    /// wrong pictures, never a panic (fuzzing, 2026-12).
    #[test]
    fn hostile_numbers() {
        let mut sps1 = sps_baseline();
        let pps = pps(&sps1, false);
        for big in [i32::MAX, -i32::MAX] {
            sps1.poc_type = 1;
            sps1.offset_for_ref_frame = vec![big; 3];
            sps1.offset_for_non_ref_pic = big;
            sps1.offset_for_top_to_bottom_field = big;
            let h = |b: &mut Bits| {
                b.se(big).u(1, 0).u(1, 0).u(1, 0).se(0).ue(0).se(0).se(0);
            };
            let mut state = PocState::default();
            for n in [9, 3, 1] {
                let h = p_slice(&sps1, &pps, n, h);
                let poc = state.compute(&sps1, &h);
                state.after(&sps1, &h, poc);
            }
        }
        let sps = sps_baseline();
        for big in [1u32 << 31, u32::MAX - 1, 16] {
            let mut dpb = Dpb::<u32>::default();
            let first = idr(&sps, &pps);
            dpb.mark(&sps, &first, pic(1, &first)).unwrap();
            for op in [0, 1] {
                let h = p_slice(&sps, &pps, 1, |b| {
                    b.u(1, 0).u(1, 1).ue(op).ue(big).ue(3).u(1, 0).se(0).ue(0).se(0).se(0);
                });
                assert!(dpb.list0(&sps, &h).is_err(), "{big}");
            }
            // Forgets a picture that is not there: the others stay.
            let h = p_slice(&sps, &pps, 1, |b| {
                b.u(1, 0).u(1, 0).u(1, 1).ue(1).ue(big).ue(3).ue(big).ue(0).ue(0).se(0).ue(0).se(0).se(0);
            });
            dpb.mark(&sps, &h, pic(2, &h)).unwrap();
            assert_eq!(dpb.refs.len(), 2);
        }
    }

    #[test]
    fn poc_types() {
        let sps2 = sps_baseline();
        let pps = pps(&sps2, false);
        let mut state = PocState::default();
        let h = idr(&sps2, &pps);
        let poc = state.compute(&sps2, &h);
        assert_eq!((poc.0, poc.1), (0, 0));
        state.after(&sps2, &h, poc);
        let h = p_slice(&sps2, &pps, 1, |b| {
            b.u(1, 0).u(1, 0).u(1, 0).se(0).ue(0).se(0).se(0);
        });
        assert_eq!(state.compute(&sps2, &h).0, 2);
        // Type 0: the MSB follows the LSB wrapping (4 bits of LSB here).
        let mut sps0 = sps2.clone();
        sps0.poc_type = 0;
        sps0.log2_max_poc_lsb = 4;
        let mut state = PocState::default();
        let mut h = h.clone();
        for (lsb, expected) in [(0, 0), (6, 6), (12, 12), (2, 18), (8, 24)] {
            h.poc_lsb = lsb;
            let poc = state.compute(&sps0, &h);
            assert_eq!(poc.0, expected);
            state.after(&sps0, &h, poc);
        }
    }
}
