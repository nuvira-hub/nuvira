//! Pixel conversions to BGRA (CPU), BT.601 limited range: what UVC cameras
//! send for YUYV and what Media Foundation's video processor gives as NV12.

/// One pixel from Y, U, V (BT.601, limited range) to B, G, R, A.
#[inline(always)]
fn yuv_to_bgra(y: u8, u: u8, v: u8, out: &mut [u8]) {
    let c = 298 * (i32::from(y) - 16);
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    let r = (c + 409 * e + 128) >> 8;
    let g = (c - 100 * d - 208 * e + 128) >> 8;
    let b = (c + 516 * d + 128) >> 8;
    out[0] = b.clamp(0, 255) as u8;
    out[1] = g.clamp(0, 255) as u8;
    out[2] = r.clamp(0, 255) as u8;
    out[3] = 255;
}

/// The largest even value not above `v` (frames have even sizes).
pub(crate) fn even(v: u32) -> u32 {
    v & !1
}

/// NV12 (a Y plane, then a plane of interleaved U and V at half the size) to
/// BGRA. `width` and `height` must be even and not above the source's.
#[allow(clippy::too_many_arguments)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn nv12_to_bgra(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    width: u32,
    height: u32,
    out: &mut [u8],
    out_stride: usize,
) {
    let (w, h) = (width as usize, height as usize);
    for row in 0..h {
        let y_row = &y_plane[row * y_stride..row * y_stride + w];
        let uv_row = &uv_plane[(row / 2) * uv_stride..(row / 2) * uv_stride + w];
        let out_row = &mut out[row * out_stride..row * out_stride + w * 4];
        for x in (0..w).step_by(2) {
            let (u, v) = (uv_row[x], uv_row[x + 1]);
            yuv_to_bgra(y_row[x], u, v, &mut out_row[x * 4..x * 4 + 4]);
            yuv_to_bgra(y_row[x + 1], u, v, &mut out_row[x * 4 + 4..x * 4 + 8]);
        }
    }
}

/// YUYV 4:2:2 (Y0 U Y1 V for each pair of pixels) to BGRA. `width` and
/// `height` must be even and not above the source's.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn yuyv_to_bgra(
    src: &[u8],
    stride: usize,
    width: u32,
    height: u32,
    out: &mut [u8],
    out_stride: usize,
) {
    let (w, h) = (width as usize, height as usize);
    for row in 0..h {
        let src_row = &src[row * stride..row * stride + w * 2];
        let out_row = &mut out[row * out_stride..row * out_stride + w * 4];
        for (pair, px) in src_row.as_chunks::<4>().0.iter().zip(out_row.as_chunks_mut::<8>().0.iter_mut()) {
            let [y0, u, y1, v] = *pair;
            yuv_to_bgra(y0, u, v, &mut px[..4]);
            yuv_to_bgra(y1, u, v, &mut px[4..]);
        }
    }
}

/// Copies BGRA rows (another stride, maybe a larger picture) into a tight
/// `width * 4` buffer.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn copy_bgra(src: &[u8], src_stride: usize, width: u32, height: u32) -> Vec<u8> {
    let row = width as usize * 4;
    let mut out = Vec::with_capacity(row * height as usize);
    for y in 0..height as usize {
        out.extend_from_slice(&src[y * src_stride..y * src_stride + row]);
    }
    out
}

/// A JPEG picture (an MJPEG camera's frame) decoded to BGRA, cropped to even
/// sizes: (pixels, width, height), rows of `width * 4` bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn jpeg_to_bgra(data: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    use zune_jpeg::JpegDecoder;
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(data), options);
    let pixels = decoder.decode().map_err(|e| format!("JPEG: {e:?}"))?;
    let info = decoder.info().ok_or("JPEG: no header")?;
    let (w, h) = (u32::from(info.width), u32::from(info.height));
    if pixels.len() < w as usize * h as usize * 4 {
        return Err(format!("JPEG: {} bytes for {w}x{h}", pixels.len()));
    }
    let (ew, eh) = (even(w), even(h));
    if (ew, eh) == (w, h) {
        return Ok((pixels, w, h));
    }
    Ok((copy_bgra(&pixels, w as usize * 4, ew, eh), ew, eh))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BT.601 limited-range values of a few colours (Y, U, V) and their BGRA.
    const SAMPLES: [((u8, u8, u8), [u8; 4]); 6] = [
        ((16, 128, 128), [0, 0, 0, 255]),        // black
        ((235, 128, 128), [255, 255, 255, 255]), // white
        ((126, 128, 128), [128, 128, 128, 255]), // mid grey
        ((81, 90, 240), [0, 0, 255, 255]),       // red
        ((145, 54, 34), [0, 255, 0, 255]),       // green
        ((41, 240, 110), [255, 0, 0, 255]),      // blue
    ];

    fn close(a: &[u8], b: &[u8]) -> bool {
        a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) <= 2)
    }

    #[test]
    fn single_pixels() {
        for ((y, u, v), want) in SAMPLES {
            let mut px = [0u8; 4];
            yuv_to_bgra(y, u, v, &mut px);
            assert!(close(&px, &want), "Y{y} U{u} V{v}: got {px:?}, want {want:?}");
        }
    }

    #[test]
    fn nv12_planes_and_strides() {
        // 4x2 picture: left half red, right half blue; strides with padding.
        let (w, h, y_stride, uv_stride) = (4usize, 2usize, 8usize, 6usize);
        let mut y_plane = vec![0xEEu8; y_stride * h];
        let mut uv_plane = vec![0xEEu8; uv_stride * h / 2];
        for row in 0..h {
            y_plane[row * y_stride..row * y_stride + w].copy_from_slice(&[81, 81, 41, 41]);
        }
        uv_plane[..4].copy_from_slice(&[90, 240, 240, 110]);
        let out_stride = w * 4 + 4;
        let mut out = vec![0u8; out_stride * h];
        nv12_to_bgra(&y_plane, y_stride, &uv_plane, uv_stride, w as u32, h as u32, &mut out, out_stride);
        for row in 0..h {
            let r = &out[row * out_stride..];
            assert!(close(&r[0..8], &[0, 0, 255, 255, 0, 0, 255, 255]), "row {row}: {:?}", &r[..16]);
            assert!(close(&r[8..16], &[255, 0, 0, 255, 255, 0, 0, 255]), "row {row}: {:?}", &r[..16]);
            // The padding after the row is left alone.
            assert_eq!(&r[16..20], &[0, 0, 0, 0]);
        }
    }

    #[test]
    fn nv12_crop_of_an_odd_source() {
        // 3x3 source cropped to 2x2: the extra column and row are ignored.
        let y_plane = [235, 235, 16, 235, 235, 16, 16, 16, 16];
        let uv_plane = [128, 128, 0, 0, 0, 0];
        let mut out = vec![0u8; 2 * 2 * 4];
        nv12_to_bgra(&y_plane, 3, &uv_plane, 4, even(3), even(3), &mut out, 8);
        assert!(out.iter().all(|&b| b == 255), "{out:?}");
    }

    #[test]
    fn yuyv_pairs() {
        // 4x2: a white pair, a green pair; second row black, then red.
        let stride = 10;
        let mut src = vec![0u8; stride * 2];
        src[..8].copy_from_slice(&[235, 128, 235, 128, 145, 54, 145, 34]);
        src[stride..stride + 8].copy_from_slice(&[16, 128, 16, 128, 81, 90, 81, 240]);
        let mut out = vec![0u8; 4 * 4 * 2];
        yuyv_to_bgra(&src, stride, 4, 2, &mut out, 16);
        assert!(close(&out[..8], &[255; 8]));
        assert!(close(&out[8..16], &[0, 255, 0, 255, 0, 255, 0, 255]));
        assert!(close(&out[16..24], &[0, 0, 0, 255, 0, 0, 0, 255]));
        assert!(close(&out[24..32], &[0, 0, 255, 255, 0, 0, 255, 255]));
    }

    #[test]
    fn even_sizes() {
        assert_eq!(even(641), 640);
        assert_eq!(even(640), 640);
        assert_eq!(even(1), 0);
    }

    #[test]
    fn jpeg_decoded_and_cropped() {
        // 17x9: columns 0-7 red, the rest blue (made with Pillow, quality 95,
        // no chroma subsampling).
        let (px, w, h) = jpeg_to_bgra(include_bytes!("testdata/red-blue-17x9.jpg")).unwrap();
        assert_eq!((w, h, px.len()), (16, 8, 16 * 8 * 4));
        let at = |x: usize, y: usize| &px[(y * 16 + x) * 4..(y * 16 + x) * 4 + 4];
        for y in 0..8 {
            let red = at(2, y);
            assert!(red[2] > 220 && red[0] < 40 && red[1] < 40 && red[3] == 255, "{red:?}");
            let blue = at(13, y);
            assert!(blue[0] > 220 && blue[1] < 40 && blue[2] < 40 && blue[3] == 255, "{blue:?}");
        }
        assert!(jpeg_to_bgra(b"not a jpeg").is_err());
    }

    #[test]
    fn bgra_copy_drops_padding() {
        let src = [1, 2, 3, 4, 9, 9, 5, 6, 7, 8, 9, 9];
        assert_eq!(copy_bgra(&src, 6, 1, 2), vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }
}
