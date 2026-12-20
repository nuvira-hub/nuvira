//! H.264 between VideoToolbox's AVCC (every NAL unit after its length) and the
//! Annex B stream of the sessions (every NAL unit after a start code), with the
//! parameter sets (SPS, PPS) in front of every keyframe, as the desktop agent's
//! VideoToolbox encoder sends it (`nuvira-codec`, `vt.rs`). Both ways: the share
//! sends what VideoToolbox encodes, the viewer hands VideoToolbox what it receives.

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// `avcc` (NAL units each after a big-endian length of `header_len` bytes, 1 to 4)
/// as Annex B, after `parameter_sets` (SPS and PPS, without start codes) when
/// there are any. `None` when the lengths do not fit the data.
pub fn from_avcc(avcc: &[u8], header_len: usize, parameter_sets: &[&[u8]]) -> Option<Vec<u8>> {
    if !(1..=4).contains(&header_len) {
        return None;
    }
    let extra: usize = parameter_sets.iter().map(|p| p.len() + START_CODE.len()).sum();
    let mut out = Vec::with_capacity(avcc.len() + extra + 16);
    for set in parameter_sets {
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(set);
    }
    let mut rest = avcc;
    while !rest.is_empty() {
        if rest.len() < header_len {
            return None;
        }
        let (head, tail) = rest.split_at(header_len);
        let len = head.iter().fold(0usize, |n, b| (n << 8) | *b as usize);
        if len == 0 || len > tail.len() {
            return None;
        }
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(&tail[..len]);
        rest = &tail[len..];
    }
    Some(out)
}

/// A frame of the session for VideoToolbox: its NAL units in AVCC with 4-byte
/// lengths, and the parameter sets apart (VideoToolbox takes them in the format
/// description, not in the samples).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Avcc {
    pub data: Vec<u8>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

/// NAL unit types (H.264 table 7-1) kept apart or left out.
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;

/// The NAL units of an Annex B stream (after 3- or 4-byte start codes), without
/// their start codes. Bytes before the first start code are skipped.
pub fn units(annexb: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= annexb.len() {
        if annexb[i] == 0 && annexb[i + 1] == 0 && annexb[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (n, &start) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(annexb.len(), |next| next - 3);
        // A 4-byte start code (or trailing zero bytes) before the next unit.
        while end > start && annexb[end - 1] == 0 && n + 1 < starts.len() {
            end -= 1;
        }
        if end > start {
            out.push(&annexb[start..end]);
        }
    }
    out
}

/// `annexb` for VideoToolbox: SPS and PPS apart, access unit delimiters left out,
/// the rest after 4-byte lengths.
pub fn to_avcc(annexb: &[u8]) -> Avcc {
    let mut out = Avcc { data: Vec::with_capacity(annexb.len() + 16), ..Default::default() };
    for unit in units(annexb) {
        match unit[0] & 0x1F {
            NAL_SPS => out.sps = Some(unit.to_vec()),
            NAL_PPS => out.pps = Some(unit.to_vec()),
            NAL_AUD => {}
            _ => {
                out.data.extend_from_slice(&(unit.len() as u32).to_be_bytes());
                out.data.extend_from_slice(unit);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_get_start_codes() {
        let avcc = [0, 0, 0, 2, 0x65, 0xAA, 0, 0, 0, 1, 0x41];
        let out = from_avcc(&avcc, 4, &[]).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x65, 0xAA, 0, 0, 0, 1, 0x41]);
    }

    #[test]
    fn keyframes_carry_the_parameter_sets_first() {
        let sps: &[u8] = &[0x67, 1, 2];
        let pps: &[u8] = &[0x68, 3];
        let out = from_avcc(&[0, 1, 0x65], 2, &[sps, pps]).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65]);
    }

    #[test]
    fn broken_lengths_are_refused() {
        assert_eq!(from_avcc(&[0, 0, 0, 9, 0x65], 4, &[]), None);
        assert_eq!(from_avcc(&[0, 0], 4, &[]), None);
        assert_eq!(from_avcc(&[0, 0, 0, 0], 4, &[]), None);
        assert_eq!(from_avcc(&[1, 0x65], 5, &[]), None);
        assert_eq!(from_avcc(&[], 4, &[]), Some(vec![]));
    }

    #[test]
    fn annexb_goes_back_to_avcc() {
        let sps: &[u8] = &[0x67, 1, 2];
        let pps: &[u8] = &[0x68, 3];
        let slice = [0x65, 0xAA, 0, 0, 3, 0xBB];
        let annexb = from_avcc(&[0, 0, 0, 6, 0x65, 0xAA, 0, 0, 3, 0xBB], 4, &[sps, pps]).unwrap();
        let back = to_avcc(&annexb);
        assert_eq!(back.sps.as_deref(), Some(sps));
        assert_eq!(back.pps.as_deref(), Some(pps));
        let mut want = vec![0, 0, 0, 6];
        want.extend_from_slice(&slice);
        assert_eq!(back.data, want);
    }

    #[test]
    fn short_start_codes_and_delimiters() {
        // 3-byte start codes, an access unit delimiter, two slices.
        let annexb = [0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x41, 7, 0, 0, 0, 1, 0x41, 8];
        let out = to_avcc(&annexb);
        assert_eq!(out.data, [0, 0, 0, 2, 0x41, 7, 0, 0, 0, 2, 0x41, 8]);
        assert_eq!((out.sps, out.pps), (None, None));
        assert!(to_avcc(&[]).data.is_empty());
        assert!(to_avcc(&[1, 2, 3]).data.is_empty());
    }
}
