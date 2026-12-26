//! The H.264 syntax our VA-API decoder parses by itself (`codec/src/h264.rs`):
//! parameter sets, slice headers, picture order counts, reference buffer and lists,
//! followed as `vaapi::dec` does, without a driver. The stream comes from the other
//! computer. Input, by its first byte: Annex B data, where an access unit delimiter
//! (00 00 01 09) starts another frame, or the values of the fields of a well-formed
//! stream (random bits rarely get past the first few fields).
#![no_main]

use libfuzzer_sys::arbitrary::{self, Arbitrary, Unstructured};
use libfuzzer_sys::fuzz_target;

#[path = "../../client/codec/src/h264.rs"]
#[allow(dead_code)]
mod h264;

use h264::*;

/// `vaapi::dec` has 17 surfaces: 16 references and the current picture.
const SURFACES: u32 = 17;

#[derive(Default)]
struct Decoder {
    sps: [Option<Sps>; 32],
    pps: Vec<Option<Pps>>,
    dpb: Dpb<u32>,
    poc: PocState,
}

struct Picture {
    header: SliceHeader,
    sps: Sps,
    surface: u32,
    poc: (i32, i32, i32),
}

impl Decoder {
    fn start(&mut self, h: SliceHeader, pps: &Pps, sps: Sps) -> Option<Picture> {
        let (w, height) = sps.visible();
        assert!(w > 0 && height > 0 && w <= 16384 && height <= 16384);
        for n in self.dpb.gap(&sps, &h) {
            let latest = self.dpb.refs.last()?.surface;
            self.poc.skipped(&sps, n);
            self.dpb.add_non_existing(&sps, n, latest).ok()?;
        }
        let poc = self.poc.compute(&sps, &h);
        let surface = (0..SURFACES).find(|s| !self.dpb.refs.iter().any(|r| r.surface == *s));
        assert!(self.dpb.refs.len() <= 16);
        let _ = pps.scaling_lists(&sps);
        Some(Picture { header: h, sps, surface: surface?, poc })
    }

    fn slice(&mut self, p: &Picture, h: &SliceHeader) -> Option<()> {
        if h.slice_type == SliceType::P {
            let list = self.dpb.list0(&p.sps, h).ok()?;
            assert_eq!(list.len(), h.num_ref_idx_l0_active as usize);
            assert!(list.len() <= 32);
        }
        if let Some(w) = &h.weights {
            assert!(w.luma.len() <= 32 && w.chroma.len() <= 32);
        }
        Some(())
    }

    fn finish(&mut self, p: Picture) -> Option<()> {
        let current = RefPic {
            surface: p.surface,
            frame_num: p.header.frame_num,
            long_term: None,
            top_poc: p.poc.0,
            bottom_poc: p.poc.1,
            non_existing: false,
        };
        self.dpb.mark(&p.sps, &p.header, current).ok()?;
        self.poc.after(&p.sps, &p.header, p.poc);
        Some(())
    }

    fn decode(&mut self, data: &[u8]) -> Option<()> {
        let mut picture: Option<Picture> = None;
        for nal in nal_units(data) {
            match nal[0] & 0x1f {
                NAL_SPS => {
                    let sps = Sps::parse(nal).ok()?;
                    let id = sps.id as usize;
                    self.sps[id] = Some(sps);
                }
                NAL_PPS => {
                    let pps = Pps::parse(nal, |id| self.sps[id as usize].clone()).ok()?;
                    let id = pps.id as usize;
                    self.pps[id] = Some(pps);
                }
                NAL_SLICE | NAL_IDR => {
                    let (h, pps, sps) = SliceHeader::parse(
                        nal,
                        |id| self.pps[id as usize].clone(),
                        |id| self.sps[id as usize].clone(),
                    )
                    .ok()?;
                    if h.redundant_pic_cnt > 0 {
                        continue;
                    }
                    if h.first_mb == 0
                        && let Some(previous) = picture.take()
                    {
                        self.finish(previous)?;
                    }
                    let current = match picture.take() {
                        Some(p) => p,
                        None => self.start(h.clone(), &pps, sps)?,
                    };
                    self.slice(&current, &h)?;
                    picture = Some(current);
                }
                _ => {}
            }
        }
        if let Some(p) = picture.take() {
            self.finish(p)?;
        }
        Some(())
    }
}

/// A value of a field: mostly small, sometimes at the ends of what it can say.
#[derive(Arbitrary, Clone, Copy, Debug)]
enum Value {
    Small(u8),
    Any(u32),
    Max,
    Half(u8),
}

impl Value {
    /// As `ue(v)` can carry it (below 2^32 - 1).
    fn get(self) -> u32 {
        match self {
            Value::Small(v) => u32::from(v % 8),
            Value::Any(v) => v.min(u32::MAX - 1),
            Value::Max => u32::MAX - 1,
            Value::Half(v) => (1 << 31) - 4 + u32::from(v % 8),
        }
    }
}

#[derive(Arbitrary, Debug)]
struct SpsFields {
    log2_frame_num: u8,
    poc_type: u8,
    log2_lsb: u8,
    offsets: [Value; 2],
    cycle: Vec<Value>,
    references: u8,
    size: (u8, u8),
    crop: Option<[Value; 4]>,
}

#[derive(Arbitrary, Debug)]
struct SliceFields {
    idr: bool,
    reference: bool,
    first_mb: bool,
    p: bool,
    frame_num: u16,
    poc: (u16, Value, Value),
    modifications: Vec<(u8, Value)>,
    operations: Vec<(u8, Value, Value)>,
}

#[derive(Arbitrary, Debug)]
enum Unit {
    Sps(SpsFields),
    Pps { bottom_poc: bool, refs: u8, weighted: bool },
    Slice(SliceFields),
    EndOfFrame,
}

#[derive(Default)]
struct Bits(Vec<bool>);

impl Bits {
    fn u(&mut self, n: u32, v: u32) -> &mut Self {
        self.0.extend((0..n).rev().map(|i| v.checked_shr(i).unwrap_or(0) & 1 == 1));
        self
    }
    fn ue(&mut self, v: u32) -> &mut Self {
        let v = v + 1;
        let len = 32 - v.leading_zeros();
        self.u(len - 1, 0).u(len, v)
    }
    fn nal(&self) -> Vec<u8> {
        let mut bits = self.0.clone();
        bits.push(true);
        let mut out = vec![0, 0, 1];
        let mut zeros = 0;
        for c in bits.chunks(8) {
            let byte = c.iter().enumerate().fold(0u8, |b, (i, &v)| b | u8::from(v) << (7 - i));
            if zeros >= 2 && byte <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            out.push(byte);
        }
        out
    }
}

/// The parameter sets written last, which the slices follow.
#[derive(Default)]
struct Writer {
    frame_num_bits: u32,
    poc_type: u32,
    lsb_bits: u32,
    bottom_poc: bool,
    weighted: bool,
    refs: u32,
}

impl Writer {
    fn unit(&mut self, unit: &Unit) -> Vec<u8> {
        let mut b = Bits::default();
        match unit {
            Unit::Sps(s) => {
                self.frame_num_bits = u32::from(s.log2_frame_num % 13) + 4;
                self.poc_type = u32::from(s.poc_type % 3);
                self.lsb_bits = u32::from(s.log2_lsb % 13) + 4;
                b.u(8, 0x67).u(8, 66).u(8, 0).u(8, 30).ue(0).ue(self.frame_num_bits - 4).ue(self.poc_type);
                if self.poc_type == 0 {
                    b.ue(self.lsb_bits - 4);
                } else if self.poc_type == 1 {
                    b.u(1, 0).ue(s.offsets[0].get()).ue(s.offsets[1].get());
                    b.ue(s.cycle.len().min(255) as u32);
                    for v in s.cycle.iter().take(255) {
                        b.ue(v.get());
                    }
                }
                b.ue(u32::from(s.references % 17)).u(1, 1).ue(s.size.0.into()).ue(s.size.1.into());
                b.u(1, 1).u(1, 1).u(1, s.crop.is_some().into());
                for v in s.crop.iter().flatten() {
                    b.ue(v.get());
                }
                b.u(1, 0);
            }
            Unit::Pps { bottom_poc, refs, weighted } => {
                (self.bottom_poc, self.weighted, self.refs) = (*bottom_poc, *weighted, u32::from(refs % 32));
                b.u(8, 0x68).ue(0).ue(0).u(1, 0).u(1, self.bottom_poc.into()).ue(0).ue(self.refs).ue(0);
                b.u(1, self.weighted.into()).u(2, 0).ue(0).ue(0).ue(0).u(3, 0);
            }
            Unit::Slice(s) => {
                let p = s.p && !s.idr;
                let header = if s.idr { 5 } else { 1 } | if s.reference || s.idr { 0x60 } else { 0 };
                b.u(8, header).ue((!s.first_mb).into()).ue(if p { 0 } else { 2 }).ue(0);
                b.u(self.frame_num_bits, s.frame_num.into());
                if s.idr {
                    b.ue(0);
                }
                if self.poc_type == 0 {
                    b.u(self.lsb_bits, s.poc.0.into());
                }
                if self.poc_type == 1 {
                    b.ue(s.poc.1.get());
                }
                if self.poc_type != 2 && self.bottom_poc {
                    b.ue(s.poc.2.get());
                }
                if p {
                    b.u(1, 0).u(1, (!s.modifications.is_empty()).into());
                    for (kind, v) in s.modifications.iter().take(33) {
                        b.ue((kind % 3).into()).ue(v.get());
                    }
                    if !s.modifications.is_empty() {
                        b.ue(3);
                    }
                    if self.weighted {
                        b.ue(0).ue(0);
                        b.u(2 * (self.refs + 1), 0);
                    }
                }
                if s.idr {
                    b.u(2, (s.frame_num & 1).into());
                } else if s.reference {
                    b.u(1, (!s.operations.is_empty()).into());
                    for (kind, v, w) in s.operations.iter().take(67) {
                        let kind = u32::from(kind % 6) + 1;
                        b.ue(kind);
                        if kind != 5 {
                            b.ue(v.get());
                        }
                        if kind == 3 {
                            b.ue(w.get());
                        }
                    }
                    if !s.operations.is_empty() {
                        b.ue(0);
                    }
                }
                b.ue(0);
            }
            Unit::EndOfFrame => return vec![0, 0, 1, 9],
        }
        b.nal()
    }
}

fn from_fields(data: &[u8]) -> Vec<u8> {
    let mut w = Writer { frame_num_bits: 4, lsb_bits: 4, ..Default::default() };
    let units = Vec::<Unit>::arbitrary_take_rest(Unstructured::new(data)).unwrap_or_default();
    // Good parameter sets first: the input is about what follows them.
    let mut out = vec![0, 0, 1, 0x67, 66, 0xc0, 30, 0xda, 0x05, 0x07, 0xe4];
    out.extend(w.unit(&Unit::Pps { bottom_poc: false, refs: 0, weighted: false }));
    w.poc_type = 2;
    for unit in &units {
        out.extend(w.unit(unit));
    }
    out
}

fuzz_target!(|data: &[u8]| {
    let Some((&kind, data)) = data.split_first() else { return };
    let built;
    let data = if kind % 2 == 0 {
        data
    } else {
        built = from_fields(data);
        &built
    };
    let mut d = Decoder { pps: vec![None; 256], ..Default::default() };
    let mut rest = data;
    while let Some(at) = rest.windows(4).position(|w| w == [0, 0, 1, 9]) {
        let _ = d.decode(&rest[..at]);
        rest = &rest[at + 4..];
    }
    let _ = d.decode(rest);
});
