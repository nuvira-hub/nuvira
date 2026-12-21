//! H.264 decoding with VA-API (Linux, `NUVIRA_DECODER=hardware`): the video
//! engine of Intel and AMD graphics cards decodes, the picture is read back into
//! the I420 [`YuvFrame`] that both renderers draw (wgpu and the CPU one).
//!
//! VA-API decodes from the syntax, not from the stream: the SPS, PPS and slice
//! headers are parsed here ([`crate::h264`]), and so are the picture order
//! counts, the reference marking and each slice's reference list. Accepted:
//! what the agents' encoders send (progressive frames, 4:2:0, 8 bits, I and P
//! slices, one slice group; CAVLC or CABAC, any number of slices, long-term
//! references); anything else is an error, and the viewer goes over to
//! OpenH264 at the next keyframe, as with Media Foundation and VideoToolbox.
//! Pictures come out in decoding order, one for each frame given (no B frames).
//!
//! Before the first decoder of a process, a short OpenH264 stream (I and P
//! frames, cropped size) is decoded in a child process ([`decoder_survives`],
//! a driver that aborts ends only the child) and again here, and the pictures
//! must equal OpenH264's: a driver that crashes, fails or decodes otherwise is
//! not used.
//!
//! The decoded surface is read with `vaDeriveImage` (mapped in place), or
//! copied first with `vaGetImage` where the driver cannot map its surfaces
//! (`NUVIRA_VAAPI_READBACK=get` forces it).

use std::ffi::{c_int, c_uint, c_void};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail, ensure};
use tracing::{debug, info, warn};

use super::display::{Display, decode_display};
use super::{
    ATTRIB_RT_FORMAT, ENTRY_VLD, FOURCC_NV12, Image, ImageFormat, PICTURE_INVALID,
    PICTURE_SHORT_TERM_REFERENCE, PROFILE_CONSTRAINED_BASELINE, PROFILE_HIGH, PROFILE_MAIN, RT_FORMAT_YUV420,
    VA_INVALID_ID, VA_STATUS_SUCCESS, VAConfigAttrib, VAId, VAPictureH264, decoder_survives,
};
use crate::h264::{
    Dpb, NAL_IDR, NAL_PPS, NAL_SLICE, NAL_SPS, PocState, Pps, RefPic, ScalingLists, SliceHeader, Sps,
    nal_units,
};
use crate::{VideoDecoder, YuvFrame};

const PICTURE_LONG_TERM_REFERENCE: u32 = 0x10;
const BUF_PICTURE_PARAMETER: c_int = 0;
const BUF_IQ_MATRIX: c_int = 1;
const BUF_SLICE_PARAMETER: c_int = 4;
const BUF_SLICE_DATA: c_int = 5;
const PROGRESSIVE: c_int = 1;

/// `VAPictureParameterBufferH264`.
#[repr(C)]
struct PictureParams {
    curr_pic: VAPictureH264,
    reference_frames: [VAPictureH264; 16],
    picture_width_in_mbs_minus1: u16,
    picture_height_in_mbs_minus1: u16,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    num_ref_frames: u8,
    seq_fields: u32,
    num_slice_groups_minus1: u8,
    slice_group_map_type: u8,
    slice_group_change_rate_minus1: u16,
    pic_init_qp_minus26: i8,
    pic_init_qs_minus26: i8,
    chroma_qp_index_offset: i8,
    second_chroma_qp_index_offset: i8,
    pic_fields: u32,
    frame_num: u16,
    va_reserved: [u32; 8],
}

/// `VASliceParameterBufferH264`.
#[repr(C)]
struct SliceParams {
    slice_data_size: u32,
    slice_data_offset: u32,
    slice_data_flag: u32,
    slice_data_bit_offset: u16,
    first_mb_in_slice: u16,
    slice_type: u8,
    direct_spatial_mv_pred_flag: u8,
    num_ref_idx_l0_active_minus1: u8,
    num_ref_idx_l1_active_minus1: u8,
    cabac_init_idc: u8,
    slice_qp_delta: i8,
    disable_deblocking_filter_idc: u8,
    slice_alpha_c0_offset_div2: i8,
    slice_beta_offset_div2: i8,
    ref_pic_list0: [VAPictureH264; 32],
    ref_pic_list1: [VAPictureH264; 32],
    luma_log2_weight_denom: u8,
    chroma_log2_weight_denom: u8,
    luma_weight_l0_flag: u8,
    luma_weight_l0: [i16; 32],
    luma_offset_l0: [i16; 32],
    chroma_weight_l0_flag: u8,
    chroma_weight_l0: [[i16; 2]; 32],
    chroma_offset_l0: [[i16; 2]; 32],
    luma_weight_l1_flag: u8,
    luma_weight_l1: [i16; 32],
    luma_offset_l1: [i16; 32],
    chroma_weight_l1_flag: u8,
    chroma_weight_l1: [[i16; 2]; 32],
    chroma_offset_l1: [[i16; 2]; 32],
    va_reserved: [u32; 4],
}

/// `VAIQMatrixBufferH264`.
#[repr(C)]
struct IqMatrix {
    scaling_list4x4: [[u8; 16]; 6],
    scaling_list8x8: [[u8; 64]; 2],
    va_reserved: [u32; 4],
}

// Sizes and offsets of libva 2.x, 64-bit (checked with libva 2.23's offsetof on
// MSI-UBUNTU, 2026-12-21).
const _: () = assert!(size_of::<PictureParams>() == 672);
const _: () = assert!(std::mem::offset_of!(PictureParams, seq_fields) == 620);
const _: () = assert!(std::mem::offset_of!(PictureParams, pic_init_qp_minus26) == 628);
const _: () = assert!(std::mem::offset_of!(PictureParams, pic_fields) == 632);
const _: () = assert!(std::mem::offset_of!(PictureParams, frame_num) == 636);
const _: () = assert!(size_of::<SliceParams>() == 3128);
const _: () = assert!(std::mem::offset_of!(SliceParams, slice_beta_offset_div2) == 24);
const _: () = assert!(std::mem::offset_of!(SliceParams, ref_pic_list0) == 28);
const _: () = assert!(std::mem::offset_of!(SliceParams, ref_pic_list1) == 1180);
const _: () = assert!(std::mem::offset_of!(SliceParams, luma_log2_weight_denom) == 2332);
const _: () = assert!(std::mem::offset_of!(SliceParams, luma_weight_l0) == 2336);
const _: () = assert!(std::mem::offset_of!(SliceParams, chroma_weight_l0_flag) == 2464);
const _: () = assert!(std::mem::offset_of!(SliceParams, chroma_weight_l0) == 2466);
const _: () = assert!(std::mem::offset_of!(SliceParams, chroma_offset_l0) == 2594);
const _: () = assert!(std::mem::offset_of!(SliceParams, luma_weight_l1_flag) == 2722);
const _: () = assert!(std::mem::offset_of!(SliceParams, chroma_weight_l1) == 2854);
const _: () = assert!(std::mem::offset_of!(SliceParams, chroma_offset_l1) == 2982);
const _: () = assert!(size_of::<IqMatrix>() == 240);

const NO_PICTURE: VAPictureH264 = VAPictureH264 {
    picture_id: VA_INVALID_ID,
    frame_idx: 0,
    flags: PICTURE_INVALID,
    top_field_order_cnt: 0,
    bottom_field_order_cnt: 0,
    reserved: [0; 4],
};

fn va_picture(r: &RefPic<VAId>) -> VAPictureH264 {
    VAPictureH264 {
        picture_id: r.surface,
        frame_idx: r.long_term.unwrap_or(r.frame_num),
        flags: if r.long_term.is_some() { PICTURE_LONG_TERM_REFERENCE } else { PICTURE_SHORT_TERM_REFERENCE },
        top_field_order_cnt: r.top_poc,
        bottom_field_order_cnt: r.bottom_poc,
        reserved: [0; 4],
    }
}

/// How the decoded surface is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Readback {
    /// `vaDeriveImage`: the surface mapped as it is.
    Derive,
    /// `vaGetImage` into an image of ours, then mapped.
    Get,
}

/// Configuration, context and surfaces of one stream format.
struct Session {
    profile: c_int,
    width_mbs: u32,
    height_mbs: u32,
    max_refs: u32,
    config: VAId,
    context: VAId,
    surfaces: Vec<VAId>,
    /// Image for `vaGetImage`, made at its first use.
    image: Option<Image>,
}

impl Session {
    fn new(d: &Display, profile: c_int, sps: &Sps) -> Result<Self> {
        let va = d.va;
        let (aw, ah) = (sps.width_mbs * 16, sps.height_mbs * 16);
        // The references, the picture being decoded and one more.
        let count = sps.max_num_ref_frames.max(1) as usize + 2;
        let mut s = Self {
            profile,
            width_mbs: sps.width_mbs,
            height_mbs: sps.height_mbs,
            max_refs: sps.max_num_ref_frames,
            config: VA_INVALID_ID,
            context: VA_INVALID_ID,
            surfaces: Vec::new(),
            image: None,
        };
        // SAFETY: libva calls with valid out-pointers; what is created is
        // released by `destroy`, also when a later step fails.
        let created = unsafe {
            (|| -> Result<()> {
                let mut attrib = VAConfigAttrib { type_: ATTRIB_RT_FORMAT, value: RT_FORMAT_YUV420 };
                va.check(
                    (va.create_config)(d.dpy, profile, ENTRY_VLD, &mut attrib, 1, &mut s.config),
                    "vaCreateConfig (decoding)",
                )?;
                let mut surfaces = vec![VA_INVALID_ID; count];
                va.check(
                    (va.create_surfaces)(
                        d.dpy,
                        RT_FORMAT_YUV420,
                        aw,
                        ah,
                        surfaces.as_mut_ptr(),
                        count as c_uint,
                        std::ptr::null_mut(),
                        0,
                    ),
                    "vaCreateSurfaces",
                )?;
                s.surfaces = surfaces;
                va.check(
                    (va.create_context)(
                        d.dpy,
                        s.config,
                        aw as c_int,
                        ah as c_int,
                        PROGRESSIVE,
                        s.surfaces.as_mut_ptr(),
                        count as c_int,
                        &mut s.context,
                    ),
                    "vaCreateContext (decoding)",
                )?;
                Ok(())
            })()
        };
        if let Err(e) = created {
            s.destroy(d);
            return Err(e);
        }
        Ok(s)
    }

    fn destroy(&mut self, d: &Display) {
        let va = d.va;
        // SAFETY: only what was created, once.
        unsafe {
            if let Some(image) = self.image.take() {
                (va.destroy_image)(d.dpy, image.image_id);
            }
            if self.context != VA_INVALID_ID {
                (va.destroy_context)(d.dpy, self.context);
            }
            if !self.surfaces.is_empty() {
                (va.destroy_surfaces)(d.dpy, self.surfaces.as_mut_ptr(), self.surfaces.len() as c_int);
            }
            if self.config != VA_INVALID_ID {
                (va.destroy_config)(d.dpy, self.config);
            }
        }
        self.context = VA_INVALID_ID;
        self.config = VA_INVALID_ID;
        self.surfaces.clear();
    }

    fn fits(&self, profile: c_int, sps: &Sps) -> bool {
        self.profile == profile
            && (self.width_mbs, self.height_mbs) == (sps.width_mbs, sps.height_mbs)
            && self.max_refs >= sps.max_num_ref_frames
    }
}

/// A picture being decoded: its slices' buffers, rendered when it is complete.
struct Picture {
    header: SliceHeader,
    sps: Sps,
    surface: VAId,
    poc: (i32, i32, i32),
    /// Picture parameters and IQ matrix, then each slice's parameters and data.
    buffers: Vec<VAId>,
}

impl Picture {
    fn release(&mut self, d: &Display) {
        for id in self.buffers.drain(..) {
            // SAFETY: buffers made by vaCreateBuffer, destroyed once.
            unsafe { (d.va.destroy_buffer)(d.dpy, id) };
        }
    }
}

pub struct VaapiDecoder {
    display: &'static Display,
    profiles: Vec<c_int>,
    sps: Vec<Option<Sps>>,
    pps: Vec<Option<Pps>>,
    session: Option<Session>,
    dpb: Dpb<VAId>,
    poc: PocState,
    readback: Readback,
    frame: YuvFrame,
    /// Time spent reading pictures back, for `decbench`.
    readback_us: u64,
}

// SAFETY: the display may be used from any thread (see `Display`); the decoder
// is used by one thread at a time.
unsafe impl Send for VaapiDecoder {}

impl VaapiDecoder {
    /// A decoder on the first render node that decodes H.264, once the driver
    /// passed the test of this process (see the module's text).
    pub fn new() -> Result<Self> {
        decoder_survives(|| self_test().is_ok())?;
        static VERDICT: OnceLock<std::result::Result<(), String>> = OnceLock::new();
        VERDICT
            .get_or_init(|| {
                let verdict = self_test().map_err(|e| format!("{e:#}"));
                if let Err(e) = &verdict {
                    warn!("VA-API decoder not used: {e}");
                }
                verdict
            })
            .clone()
            .map_err(|e| anyhow!(e))?;
        let decoder = Self::raw()?;
        let d = decoder.display;
        info!(device = %d.path, driver = %d.vendor, readback = ?decoder.readback, "VA-API decoder");
        Ok(decoder)
    }

    /// Without the test.
    fn raw() -> Result<Self> {
        let display = decode_display()?;
        let profiles = display.decode_profiles();
        ensure!(!profiles.is_empty(), "the driver does not decode H.264");
        let readback = if std::env::var("NUVIRA_VAAPI_READBACK").as_deref() == Ok("get") {
            Readback::Get
        } else {
            Readback::Derive
        };
        Ok(Self {
            display,
            profiles,
            sps: vec![None; 32],
            pps: vec![None; 256],
            session: None,
            dpb: Dpb::default(),
            poc: PocState::default(),
            readback,
            frame: YuvFrame::default(),
            readback_us: 0,
        })
    }

    pub fn device_name(&self) -> &str {
        &self.display.vendor
    }

    /// Microseconds spent reading pictures back so far.
    pub fn readback_us(&self) -> u64 {
        self.readback_us
    }

    /// The VA profile for a stream of `sps`: its own where the driver has it,
    /// else a larger one (High decodes Main and Constrained Baseline).
    fn profile_for(&self, sps: &Sps) -> Result<c_int> {
        let wanted: &[c_int] = match sps.profile_idc {
            // Baseline: its tools outside Constrained Baseline are slice groups
            // (refused by the parser), redundant pictures (skipped) and
            // arbitrary slice order (no agent encoder uses it).
            66 => &[PROFILE_CONSTRAINED_BASELINE, PROFILE_MAIN, PROFILE_HIGH],
            77 => &[PROFILE_MAIN, PROFILE_HIGH],
            100 => &[PROFILE_HIGH],
            p => bail!("H.264 profile {p} not decoded"),
        };
        wanted
            .iter()
            .copied()
            .find(|p| self.profiles.contains(p))
            .ok_or_else(|| anyhow!("the driver does not decode H.264 profile {}", sps.profile_idc))
    }

    fn drop_session(&mut self) {
        if let Some(mut s) = self.session.take() {
            s.destroy(self.display);
        }
        self.dpb.clear();
    }

    /// Starts the picture of its first slice `h`.
    fn start(&mut self, h: SliceHeader, pps: &Pps, sps: Sps) -> Result<Picture> {
        let profile = self.profile_for(&sps)?;
        if h.idr() {
            if !self.session.as_ref().is_some_and(|s| s.fits(profile, &sps)) {
                self.drop_session();
                self.session = Some(Session::new(self.display, profile, &sps)?);
                debug!(w = sps.width_mbs * 16, h = sps.height_mbs * 16, profile, "VA-API decoding session");
            }
        } else {
            ensure!(
                self.session.as_ref().is_some_and(|s| s.fits(profile, &sps)),
                "P frame before a keyframe of this size"
            );
        }
        for n in self.dpb.gap(&sps, &h) {
            debug!(frame_num = n, "VA-API: gap in frame_num");
            let latest = self.dpb.refs.last().map(|r| r.surface).context("gap without references")?;
            self.poc.skipped(&sps, n);
            self.dpb.add_non_existing(&sps, n, latest)?;
        }
        let poc = self.poc.compute(&sps, &h);
        let session = self.session.as_ref().context("VA-API decoding session")?;
        let surface = session
            .surfaces
            .iter()
            .copied()
            .find(|s| !self.dpb.refs.iter().any(|r| r.surface == *s))
            .context("no free surface")?;

        let mut pic: PictureParams = unsafe { std::mem::zeroed() };
        let long_term_current = h.marking.as_ref().is_some_and(|m| {
            m.long_term_reference
                || m.adaptive
                    .as_ref()
                    .is_some_and(|ops| ops.iter().any(|op| matches!(op, crate::h264::Mmco::CurrentToLong(_))))
        });
        pic.curr_pic = VAPictureH264 {
            picture_id: surface,
            frame_idx: h.frame_num,
            flags: match (h.nal_ref_idc, long_term_current) {
                (0, _) => 0,
                (_, true) => PICTURE_LONG_TERM_REFERENCE,
                _ => PICTURE_SHORT_TERM_REFERENCE,
            },
            top_field_order_cnt: poc.0,
            bottom_field_order_cnt: poc.1,
            reserved: [0; 4],
        };
        pic.reference_frames = [NO_PICTURE; 16];
        for (slot, r) in self.dpb.refs.iter().filter(|r| !r.non_existing).enumerate() {
            pic.reference_frames[slot] = va_picture(r);
        }
        pic.picture_width_in_mbs_minus1 = (sps.width_mbs - 1) as u16;
        pic.picture_height_in_mbs_minus1 = (sps.height_mbs - 1) as u16;
        pic.num_ref_frames = sps.max_num_ref_frames as u8;
        pic.seq_fields = sps.chroma_format_idc
            | u32::from(sps.gaps_allowed) << 3
            | 1 << 4 // frame_mbs_only_flag
            | u32::from(sps.direct_8x8_inference) << 6
            | u32::from(sps.level_idc >= 31) << 7 // MinLumaBiPredSize8x8 (A.3.3.2)
            | (sps.log2_max_frame_num - 4) << 8
            | sps.poc_type << 12
            | sps.log2_max_poc_lsb.saturating_sub(4) << 14
            | u32::from(sps.delta_pic_order_always_zero) << 18;
        pic.pic_init_qp_minus26 = pps.pic_init_qp_minus26 as i8;
        pic.pic_init_qs_minus26 = pps.pic_init_qs_minus26 as i8;
        pic.chroma_qp_index_offset = pps.chroma_qp_index_offset as i8;
        pic.second_chroma_qp_index_offset = pps.second_chroma_qp_index_offset as i8;
        pic.pic_fields = u32::from(pps.cabac)
            | u32::from(pps.weighted_pred) << 1
            | pps.weighted_bipred_idc << 2
            | u32::from(pps.transform_8x8_mode) << 4
            | u32::from(pps.constrained_intra_pred) << 6
            | u32::from(pps.bottom_field_pic_order_in_frame_present) << 7
            | u32::from(pps.deblocking_filter_control_present) << 8
            | u32::from(pps.redundant_pic_cnt_present) << 9
            | u32::from(h.nal_ref_idc != 0) << 10;
        pic.frame_num = h.frame_num as u16;

        let lists: ScalingLists = pps.scaling_lists(&sps);
        let iq =
            IqMatrix { scaling_list4x4: lists.list4x4, scaling_list8x8: lists.list8x8, va_reserved: [0; 4] };

        let mut picture = Picture { header: h, sps, surface, poc, buffers: Vec::new() };
        let made = (|| -> Result<()> {
            picture.buffers.push(self.buffer(BUF_PICTURE_PARAMETER, &pic)?);
            picture.buffers.push(self.buffer(BUF_IQ_MATRIX, &iq)?);
            Ok(())
        })();
        if let Err(e) = made {
            picture.release(self.display);
            return Err(e);
        }
        Ok(picture)
    }

    /// A parameter buffer holding `value`.
    fn buffer<T>(&self, kind: c_int, value: &T) -> Result<VAId> {
        self.data_buffer(kind, size_of::<T>(), std::ptr::from_ref(value).cast())
    }

    fn data_buffer(&self, kind: c_int, size: usize, data: *const c_void) -> Result<VAId> {
        let d = self.display;
        let context = self.session.as_ref().context("VA-API decoding session")?.context;
        let mut id = VA_INVALID_ID;
        // SAFETY: libva copies `size` bytes from `data`.
        unsafe {
            d.va.check(
                (d.va.create_buffer)(d.dpy, context, kind, size as c_uint, 1, data.cast_mut(), &mut id),
                "vaCreateBuffer",
            )?;
        }
        Ok(id)
    }

    /// Adds a slice (`nal`, its header `h`) to `picture`.
    fn slice(&mut self, picture: &mut Picture, nal: &[u8], h: &SliceHeader) -> Result<()> {
        let sps = &picture.sps;
        let mut p: SliceParams = unsafe { std::mem::zeroed() };
        p.slice_data_size = nal.len() as u32;
        p.slice_data_offset = 0;
        p.slice_data_flag = 0; // VA_SLICE_DATA_FLAG_ALL
        p.slice_data_bit_offset = u16::try_from(h.header_bits).context("slice header too long")?;
        p.first_mb_in_slice = u16::try_from(h.first_mb).context("first_mb_in_slice")?;
        p.slice_type = (h.slice_type_raw % 5) as u8;
        p.cabac_init_idc = h.cabac_init_idc as u8;
        p.slice_qp_delta = h.slice_qp_delta as i8;
        p.disable_deblocking_filter_idc = h.disable_deblocking_filter_idc as u8;
        p.slice_alpha_c0_offset_div2 = h.slice_alpha_c0_offset_div2 as i8;
        p.slice_beta_offset_div2 = h.slice_beta_offset_div2 as i8;
        p.ref_pic_list0 = [NO_PICTURE; 32];
        p.ref_pic_list1 = [NO_PICTURE; 32];
        if h.slice_type == crate::h264::SliceType::P {
            p.num_ref_idx_l0_active_minus1 = (h.num_ref_idx_l0_active - 1) as u8;
            let list = self.dpb.list0(sps, h)?;
            for (i, entry) in list.iter().enumerate() {
                match entry {
                    Some(r) if r.non_existing => bail!("the slice refers to a frame missing from the stream"),
                    Some(r) => p.ref_pic_list0[i] = va_picture(r),
                    None => {}
                }
            }
            if let Some(w) = &h.weights {
                p.luma_log2_weight_denom = w.luma_log2_denom as u8;
                p.chroma_log2_weight_denom = w.chroma_log2_denom as u8;
                p.luma_weight_l0_flag = u8::from(w.luma_present);
                p.chroma_weight_l0_flag = u8::from(w.chroma_present);
                for (i, &(weight, offset)) in w.luma.iter().enumerate().take(32) {
                    p.luma_weight_l0[i] = weight as i16;
                    p.luma_offset_l0[i] = offset as i16;
                }
                for (i, chroma) in w.chroma.iter().enumerate().take(32) {
                    for (c, &(weight, offset)) in chroma.iter().enumerate() {
                        p.chroma_weight_l0[i][c] = weight as i16;
                        p.chroma_offset_l0[i][c] = offset as i16;
                    }
                }
            }
        }
        picture.buffers.push(self.buffer(BUF_SLICE_PARAMETER, &p)?);
        picture.buffers.push(self.data_buffer(BUF_SLICE_DATA, nal.len(), nal.as_ptr().cast())?);
        Ok(())
    }

    /// Decodes `picture` (all its slices added), marks it and reads it back.
    fn finish(&mut self, mut picture: Picture) -> Result<()> {
        let d = self.display;
        let va = d.va;
        let context = self.session.as_ref().context("VA-API decoding session")?.context;
        // SAFETY: the buffers belong to this context; released below either way.
        let decoded = unsafe {
            (|| -> Result<()> {
                va.check((va.begin_picture)(d.dpy, context, picture.surface), "vaBeginPicture")?;
                let rendered = va.check(
                    (va.render_picture)(
                        d.dpy,
                        context,
                        picture.buffers.as_mut_ptr(),
                        picture.buffers.len() as c_int,
                    ),
                    "vaRenderPicture",
                );
                let ended = va.check((va.end_picture)(d.dpy, context), "vaEndPicture");
                rendered?;
                ended?;
                va.check((va.sync_surface)(d.dpy, picture.surface), "vaSyncSurface")
            })()
        };
        picture.release(d);
        decoded?;
        let h = &picture.header;
        self.dpb.mark(
            &picture.sps,
            h,
            RefPic {
                surface: picture.surface,
                frame_num: h.frame_num,
                long_term: None,
                top_poc: picture.poc.0,
                bottom_poc: picture.poc.1,
                non_existing: false,
            },
        )?;
        self.poc.after(&picture.sps, h, picture.poc);
        let t = std::time::Instant::now();
        let read = self.read(picture.surface, &picture.sps);
        self.readback_us += t.elapsed().as_micros() as u64;
        read
    }

    /// Reads the visible part of `surface` into `self.frame` (I420).
    fn read(&mut self, surface: VAId, sps: &Sps) -> Result<()> {
        let d = self.display;
        let va = d.va;
        let (w, h) = sps.visible();
        let [left, _, top, _] = sps.crop;
        let (aw, ah) = (sps.width_mbs * 16, sps.height_mbs * 16);
        // SAFETY: the image is read within its planes and pitches, unmapped and
        // (derived) destroyed before returning.
        unsafe {
            let mut img = Image::default();
            let mut derived = false;
            if self.readback == Readback::Derive {
                if (va.derive_image)(d.dpy, surface, &mut img) == VA_STATUS_SUCCESS {
                    if img.format.fourcc == FOURCC_NV12 {
                        derived = true;
                    } else {
                        (va.destroy_image)(d.dpy, img.image_id);
                    }
                }
                if !derived {
                    debug!("VA-API: decoded surfaces not mappable, vaGetImage");
                    self.readback = Readback::Get;
                }
            }
            if !derived {
                let session = self.session.as_mut().context("VA-API decoding session")?;
                if session.image.is_none() {
                    let mut format =
                        ImageFormat { fourcc: FOURCC_NV12, bits_per_pixel: 12, ..Default::default() };
                    let mut created = Image::default();
                    va.check(
                        (va.create_image)(d.dpy, &mut format, aw as c_int, ah as c_int, &mut created),
                        "vaCreateImage",
                    )?;
                    session.image = Some(created);
                }
                img = session.image.expect("image");
                va.check((va.get_image)(d.dpy, surface, 0, 0, aw, ah, img.image_id), "vaGetImage")?;
            }
            let mut ptr: *mut c_void = std::ptr::null_mut();
            let mapped = va.check((va.map_buffer)(d.dpy, img.buf, &mut ptr), "image map");
            if let Err(e) = mapped {
                if derived {
                    (va.destroy_image)(d.dpy, img.image_id);
                }
                return Err(e);
            }
            let base = ptr.cast::<u8>().cast_const();
            let (y_pitch, uv_pitch) = (img.pitches[0] as usize, img.pitches[1] as usize);
            let y_plane = base.add(img.offsets[0] as usize);
            let uv_plane = base.add(img.offsets[1] as usize);
            nv12_to_i420(
                &mut self.frame,
                (w, h),
                (left as usize, top as usize),
                |row| std::slice::from_raw_parts(y_plane.add(row * y_pitch), y_pitch.min(aw as usize)),
                |row| std::slice::from_raw_parts(uv_plane.add(row * uv_pitch), uv_pitch.min(aw as usize)),
            );
            (va.unmap_buffer)(d.dpy, img.buf);
            if derived {
                (va.destroy_image)(d.dpy, img.image_id);
            }
        }
        Ok(())
    }
}

/// NV12 rows (`y_row(n)`, `uv_row(n)`, each at least as wide as the coded
/// picture) into `frame`'s packed I420 planes: the `w` x `h` part from `(x, y)`
/// (even). Each source row is first copied whole into RAM with [`copy_mapped`]:
/// the mapped surface is uncached memory (i965 maps its tiled surfaces through
/// the GTT, write-combined), read fastest in one sequential pass.
fn nv12_to_i420<'a>(
    frame: &mut YuvFrame,
    (w, h): (u32, u32),
    (x, y): (usize, usize),
    y_row: impl Fn(usize) -> &'a [u8],
    uv_row: impl Fn(usize) -> &'a [u8],
) {
    let (w, h) = (w as usize, h as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    frame.width = w as u32;
    frame.height = h as u32;
    frame.y.resize(w * h, 0);
    frame.u.resize(cw * ch, 0);
    frame.v.resize(cw * ch, 0);
    let mut line = Vec::new();
    for row in 0..h {
        let src = y_row(y + row);
        line.resize(src.len(), 0);
        copy_mapped(&mut line, src);
        frame.y[row * w..][..w].copy_from_slice(&line[x..x + w]);
    }
    for row in 0..ch {
        let src = uv_row(y / 2 + row);
        line.resize(src.len(), 0);
        copy_mapped(&mut line, src);
        let (u, v) = (&mut frame.u[row * cw..][..cw], &mut frame.v[row * cw..][..cw]);
        for (i, pair) in line[x..x + cw * 2].as_chunks::<2>().0.iter().enumerate() {
            u[i] = pair[0];
            v[i] = pair[1];
        }
    }
}

/// `dst.copy_from_slice(src)` for a mapped GPU buffer: with SSE4.1 the 16-byte
/// aligned part is read with streaming loads (`movntdqa`), which read
/// write-combined memory a cache line at a time instead of a few bytes (i965 on
/// a Haswell: 1080p read back in 12.5 ms with a plain copy).
fn copy_mapped(dst: &mut [u8], src: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.1") {
        // SAFETY: SSE4.1 is there; reads stay within `src`, writes within `dst`.
        unsafe { copy_streaming(dst, src) };
        return;
    }
    dst.copy_from_slice(src);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn copy_streaming(dst: &mut [u8], src: &[u8]) {
    use std::arch::x86_64::{__m128i, _mm_storeu_si128, _mm_stream_load_si128};
    assert_eq!(dst.len(), src.len());
    // Up to the first 16-byte boundary, then 64 bytes at a time, then the rest.
    let head = src.as_ptr().align_offset(16).min(src.len());
    dst[..head].copy_from_slice(&src[..head]);
    let body = (src.len() - head) / 64 * 64;
    // SAFETY: `head..head + body` is within both slices, the loads aligned.
    unsafe {
        let mut s = src.as_ptr().add(head).cast::<__m128i>();
        let mut d = dst.as_mut_ptr().add(head).cast::<__m128i>();
        let end = src.as_ptr().add(head + body).cast::<__m128i>();
        while s < end {
            let a = _mm_stream_load_si128(s);
            let b = _mm_stream_load_si128(s.add(1));
            let c = _mm_stream_load_si128(s.add(2));
            let e = _mm_stream_load_si128(s.add(3));
            _mm_storeu_si128(d, a);
            _mm_storeu_si128(d.add(1), b);
            _mm_storeu_si128(d.add(2), c);
            _mm_storeu_si128(d.add(3), e);
            s = s.add(4);
            d = d.add(4);
        }
    }
    dst[head + body..].copy_from_slice(&src[head + body..]);
}

impl Drop for VaapiDecoder {
    fn drop(&mut self) {
        self.drop_session();
    }
}

impl VideoDecoder for VaapiDecoder {
    fn name(&self) -> &'static str {
        "vaapi"
    }

    fn decode(&mut self, data: &[u8]) -> Result<Option<&YuvFrame>> {
        let mut picture: Option<Picture> = None;
        let mut decoded = false;
        let result = (|| -> Result<()> {
            for nal in nal_units(data) {
                match nal[0] & 0x1f {
                    NAL_SPS => {
                        let sps = Sps::parse(nal).context("SPS")?;
                        let id = sps.id as usize;
                        self.sps[id] = Some(sps);
                    }
                    NAL_PPS => {
                        let pps = Pps::parse(nal, |id| self.sps[id as usize].clone()).context("PPS")?;
                        let id = pps.id as usize;
                        self.pps[id] = Some(pps);
                    }
                    NAL_SLICE | NAL_IDR => {
                        let (h, pps, sps) = SliceHeader::parse(
                            nal,
                            |id| self.pps[id as usize].clone(),
                            |id| self.sps[id as usize].clone(),
                        )
                        .context("slice header")?;
                        if h.redundant_pic_cnt > 0 {
                            continue;
                        }
                        // A slice starting at macroblock 0 starts a new picture.
                        if h.first_mb == 0
                            && let Some(previous) = picture.take()
                        {
                            self.finish(previous)?;
                            decoded = true;
                        }
                        let mut current = match picture.take() {
                            Some(p) => p,
                            None => self.start(h.clone(), &pps, sps)?,
                        };
                        let added = self.slice(&mut current, nal, &h);
                        if let Err(e) = added {
                            current.release(self.display);
                            return Err(e);
                        }
                        picture = Some(current);
                    }
                    _ => {} // SEI, access unit delimiters, filler…
                }
            }
            if let Some(p) = picture.take() {
                self.finish(p)?;
                decoded = true;
            }
            Ok(())
        })();
        if let Some(mut p) = picture.take() {
            p.release(self.display);
        }
        result?;
        Ok(decoded.then_some(&self.frame))
    }
}

/// Decodes an OpenH264 stream (an IDR and P frames, a size that is cropped)
/// with the driver and with OpenH264: the pictures must be the same.
fn self_test() -> Result<()> {
    use crate::{BgraImage, EncoderSettings, OpenH264Decoder, OpenH264Encoder, VideoEncoder};
    let (w, h) = (176usize, 100usize);
    let settings = EncoderSettings { bitrate_bps: 2_000_000, max_fps: 30, ltr: false };
    let mut enc = OpenH264Encoder::new(settings)?;
    let mut soft = OpenH264Decoder::new()?;
    let mut hard = VaapiDecoder::raw()?;
    for t in 0..4usize {
        let mut data = vec![0u8; w * h * 4];
        for (i, p) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (i % w, i / w);
            let inside = (t * 9 + 10..t * 9 + 60).contains(&x) && (20..70).contains(&y);
            p.copy_from_slice(&if inside {
                [30, 200, 240, 255]
            } else {
                [(x * 255 / w) as u8, (y * 255 / h) as u8, ((x + y) % 256) as u8, 255]
            });
        }
        let image = BgraImage { width: w as u32, height: h as u32, stride: w * 4, data: &data };
        let Some(frame) = enc.encode(&image, t == 0)? else { continue };
        let a = soft.decode(&frame.data)?.cloned();
        let b = hard.decode(&frame.data).with_context(|| format!("frame {t}"))?;
        let (Some(a), Some(b)) = (a, b) else { bail!("frame {t}: no picture") };
        ensure!((a.width, a.height) == (b.width, b.height), "frame {t}: size {}x{}", b.width, b.height);
        let max = [(&a.y, &b.y), (&a.u, &b.u), (&a.v, &b.v)]
            .iter()
            .flat_map(|(p, q)| p.iter().zip(q.iter()).map(|(x, y)| x.abs_diff(*y)))
            .max()
            .unwrap_or(0);
        ensure!(max <= 2, "frame {t}: pictures differ from OpenH264's by up to {max}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BgraImage, EncoderSettings, OpenH264Decoder, OpenH264Encoder, VideoEncoder};

    /// Any alignment and length: the same bytes as a plain copy.
    #[test]
    fn mapped_copy() {
        let src: Vec<u8> = (0..300u32).map(|i| (i * 7 % 251) as u8).collect();
        for start in 0..20 {
            for len in [0, 1, 15, 16, 63, 64, 65, 129, 250] {
                let mut dst = vec![0u8; len];
                copy_mapped(&mut dst, &src[start..start + len]);
                assert_eq!(dst, src[start..start + len], "start {start} len {len}");
            }
        }
    }

    #[test]
    fn nv12_rows_to_i420() {
        // 6x4 coded, 4x2 visible from (2, 2).
        let y: Vec<Vec<u8>> = (0..4).map(|r| (0..6).map(|c| (r * 10 + c) as u8).collect()).collect();
        let uv: Vec<Vec<u8>> = (0..2).map(|r| (0..6).map(|c| (100 + r * 10 + c) as u8).collect()).collect();
        let mut frame = YuvFrame::default();
        nv12_to_i420(&mut frame, (4, 2), (2, 2), |r| &y[r], |r| &uv[r]);
        assert_eq!(frame.y, [22, 23, 24, 25, 32, 33, 34, 35]);
        assert_eq!(frame.u, [112, 114]);
        assert_eq!(frame.v, [113, 115]);
    }

    /// Needs a VA-API device that decodes H.264; skipped elsewhere, unless
    /// `NUVIRA_EXPECT_VAAPI_DECODER=1`.
    fn decoder() -> Option<VaapiDecoder> {
        match VaapiDecoder::new() {
            Ok(d) => Some(d),
            Err(e) => {
                let expected = std::env::var("NUVIRA_EXPECT_VAAPI_DECODER").is_ok_and(|v| v == "1");
                assert!(!expected, "NUVIRA_EXPECT_VAAPI_DECODER=1 but no VA-API decoder: {e:#}");
                eprintln!("no VA-API decoder here: {e:#}");
                None
            }
        }
    }

    /// A longer OpenH264 stream, keyframes in the middle and a change of size:
    /// every picture equal to OpenH264's.
    #[test]
    fn decodes_like_openh264() {
        let Some(mut hard) = decoder() else { return };
        assert_eq!(hard.name(), "vaapi");
        let mut soft = OpenH264Decoder::new().unwrap();
        for (w, h) in [(320usize, 180usize), (642, 362)] {
            let mut enc = OpenH264Encoder::new(EncoderSettings::default()).unwrap();
            for t in 0..40usize {
                let mut data = vec![0u8; w * h * 4];
                for (i, p) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let (x, y) = (i % w, i / w);
                    let wx = (t * 7) % (w / 2);
                    p.copy_from_slice(&if (wx..wx + 80).contains(&x) && (y / 6) % 2 == 0 {
                        [20, 20, 20, 255]
                    } else {
                        [(x % 256) as u8, (y % 256) as u8, 128, 255]
                    });
                }
                let image = BgraImage { width: w as u32, height: h as u32, stride: w * 4, data: &data };
                let Some(frame) = enc.encode(&image, t % 15 == 0).unwrap() else { continue };
                let a = soft.decode(&frame.data).unwrap().cloned().expect("OpenH264 picture");
                let b = hard.decode(&frame.data).unwrap().expect("VA-API picture");
                assert_eq!((a.width, a.height), (b.width, b.height));
                assert!(a.y == b.y && a.u == b.u && a.v == b.v, "{w}x{h} frame {t} differs");
            }
        }
    }

    /// Streams of other encoders, saved by `decbench` (`SAVE=`) on other
    /// machines, in the folder `NUVIRA_TEST_STREAMS` (`*.h264s`): every picture
    /// equal to OpenH264's. Skipped without the variable.
    #[test]
    fn decodes_saved_streams() {
        let Ok(dir) = std::env::var("NUVIRA_TEST_STREAMS") else { return };
        let Some(mut hard) = decoder() else { return };
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "h264s"))
            .collect();
        files.sort();
        assert!(!files.is_empty(), "no .h264s file in {dir}");
        for file in files {
            let data = std::fs::read(&file).unwrap();
            let mut soft = OpenH264Decoder::new().unwrap();
            let (mut rest, mut n) = (&data[..], 0);
            while rest.len() >= 4 {
                let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
                let frame = &rest[4..4 + len];
                rest = &rest[4 + len..];
                let a = soft.decode(frame).unwrap().cloned();
                let b = hard.decode(frame).unwrap();
                match (a, b) {
                    (Some(a), Some(b)) => assert!(
                        (a.width, a.height) == (b.width, b.height) && a.y == b.y && a.u == b.u && a.v == b.v,
                        "{}: frame {n} differs",
                        file.display()
                    ),
                    (None, None) => {}
                    (a, b) => panic!("{}: frame {n}: {:?} {:?}", file.display(), a.is_some(), b.is_some()),
                }
                n += 1;
            }
            eprintln!("{}: {n} frames identical", file.display());
        }
    }

    /// A P frame before any keyframe is an error (the viewer then waits for one
    /// with OpenH264), not a crash.
    #[test]
    fn p_frame_first_is_an_error() {
        let Some(mut hard) = decoder() else { return };
        let mut enc = OpenH264Encoder::new(EncoderSettings::default()).unwrap();
        let data = vec![90u8; 64 * 64 * 4];
        let image = BgraImage { width: 64, height: 64, stride: 256, data: &data };
        let key = enc.encode(&image, true).unwrap().unwrap();
        let p = enc.encode(&image, false).unwrap().unwrap();
        // Parameter sets only, then the P frame.
        let sets: Vec<u8> = key.data
            [..key.data.windows(5).position(|w| w[..4] == [0, 0, 0, 1] && w[4] & 0x1f == 5).unwrap()]
            .to_vec();
        assert!(hard.decode(&sets).unwrap().is_none());
        assert!(hard.decode(&p.data).is_err());
        assert!(hard.decode(&key.data).unwrap().is_some());
        assert!(hard.decode(&p.data).unwrap().is_some());
    }
}
