//! H.264 from VideoToolbox (AVCC: every NAL unit after its length) to the Annex B
//! stream the viewers decode (every NAL unit after a start code), with the
//! parameter sets (SPS, PPS) in front of every keyframe, as the desktop agent's
//! VideoToolbox encoder sends it (`nuvira-codec`, `vt.rs`).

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
}
