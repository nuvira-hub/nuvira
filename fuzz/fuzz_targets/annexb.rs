//! The mobile apps' conversions between Annex B and length-prefixed NAL units.
//! Input: length size (one byte), then the data.
#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../../client/mobile/src/annexb.rs"]
#[allow(dead_code)]
mod annexb;

fuzz_target!(|data: &[u8]| {
    let Some((&header, data)) = data.split_first() else { return };
    let sets: [&[u8]; 2] = [&[0x67, 1], &[0x68, 2]];
    let _ = annexb::from_avcc(data, usize::from(header), &sets);
    if let Some(b) = annexb::from_avcc(data, usize::from(header % 5), &[]) {
        let _ = annexb::units(&b);
    }
    for unit in annexb::units(data) {
        assert!(!unit.is_empty());
    }
    let _ = annexb::to_avcc(data);
});
