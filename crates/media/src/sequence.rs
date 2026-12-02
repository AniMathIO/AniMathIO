//! Content-addressed PNG image sequence container (`AMSEQ001`) and decoder.
//!
//! Packing a numbered PNG sequence into one deterministic asset blob keeps the project
//! schema resource-free and self-contained (`.amio` archives, undo/redo, preview, export
//! and retiming all work through [`crate::MediaBackend`] without filesystem coupling).

use std::io::Cursor;
use std::sync::Arc;

use animathio_core::{FrameRate, Rounding, Time};
use image::{ImageFormat, ImageReader, Limits};

use crate::backend::VideoDecoder;
use crate::color::{ColorInfo, ColorRange, Matrix, Primaries, Transfer};
use crate::frame::Frame;
use crate::info::{MediaInfo, MediaKind, VideoStreamInfo};
use crate::{MediaError, Result, limits};

/// Binary container magic bytes (`AMSEQ001`).
pub(crate) const SEQUENCE_MAGIC: &[u8; 8] = b"AMSEQ001";
const HEADER_LEN: usize = 32;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const FLAG_HAS_ALPHA: u8 = 0x01;

fn srgb_color_info() -> ColorInfo {
    ColorInfo {
        matrix: Matrix::Bt709,
        transfer: Transfer::Srgb,
        primaries: Primaries::Bt709,
        range: ColorRange::Full,
        matrix_specified: true,
    }
}

fn png_limits() -> Limits {
    let mut img_limits = Limits::default();
    img_limits.max_image_width = Some(limits::MAX_DIMENSION);
    img_limits.max_image_height = Some(limits::MAX_DIMENSION);
    img_limits.max_alloc = Some(128 * 1024 * 1024);
    img_limits
}

fn decode_png(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>, bool)> {
    if !bytes.starts_with(PNG_SIGNATURE) || bytes.len() > limits::MAX_SEQUENCE_FRAME_BYTES {
        return Err(MediaError::Format(
            "sequence frame is not a bounded PNG".into(),
        ));
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    reader.limits(png_limits());
    let image = reader
        .decode()
        .map_err(|e| MediaError::Decode(format!("PNG sequence frame decode failed: {e}")))?;
    let has_alpha = image.color().has_alpha();
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    limits::frame_bytes(width, height)?;
    Ok((width, height, rgba.into_raw(), has_alpha))
}

/// Whether `bytes` carries the `AMSEQ001` PNG sequence header.
#[must_use]
pub(crate) fn is_sequence(bytes: &[u8]) -> bool {
    bytes.starts_with(SEQUENCE_MAGIC)
}

/// Pack validated PNG frame blobs into a deterministic `AMSEQ001` sequence asset.
///
/// Enforces frame-count, byte-size, dimension and PNG decoding bounds before allocating the
/// combined container buffer.
pub fn encode_png_sequence(frames: &[&[u8]], frame_rate: FrameRate) -> Result<Vec<u8>> {
    if frames.is_empty() || frames.len() > limits::MAX_SEQUENCE_FRAMES {
        return Err(MediaError::Invalid(format!(
            "sequence frame count must be 1..={}",
            limits::MAX_SEQUENCE_FRAMES
        )));
    }
    if frame_rate.numerator() == 0 || frame_rate.denominator() == 0 {
        return Err(MediaError::Invalid("frame rate must be positive".into()));
    }
    let table_len = frames
        .len()
        .checked_mul(4)
        .and_then(|n| n.checked_add(HEADER_LEN))
        .ok_or_else(limits::invalid)?;
    let mut total_len = table_len;
    for frame in frames {
        if frame.len() > limits::MAX_SEQUENCE_FRAME_BYTES {
            return Err(MediaError::Invalid(
                "sequence frame exceeds byte limit".into(),
            ));
        }
        total_len = total_len
            .checked_add(frame.len())
            .filter(|&n| n <= limits::MAX_SEQUENCE_BYTES)
            .ok_or_else(|| MediaError::Invalid("PNG sequence exceeds maximum size".into()))?;
    }

    let mut expected_dims: Option<(u32, u32)> = None;
    let mut has_alpha = false;
    for (index, frame) in frames.iter().enumerate() {
        let (width, height, _, frame_alpha) = decode_png(frame)?;
        match expected_dims {
            None => expected_dims = Some((width, height)),
            Some(dims) if dims != (width, height) => {
                return Err(MediaError::Format(format!(
                    "sequence frame {index} has dimensions {width}x{height}, expected {}x{}",
                    dims.0, dims.1
                )));
            }
            Some(_) => {}
        }
        has_alpha |= frame_alpha;
    }
    let (width, height) = expected_dims.ok_or_else(limits::invalid)?;

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(SEQUENCE_MAGIC);
    out.extend_from_slice(&frame_rate.numerator().to_le_bytes());
    out.extend_from_slice(&frame_rate.denominator().to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.push(u8::from(has_alpha));
    out.extend_from_slice(&[0_u8; 3]);
    out.extend_from_slice(&(frames.len() as u32).to_le_bytes());
    for frame in frames {
        let len = u32::try_from(frame.len()).map_err(|_| limits::invalid())?;
        out.extend_from_slice(&len.to_le_bytes());
    }
    for frame in frames {
        out.extend_from_slice(frame);
    }
    Ok(out)
}

struct SequenceIndex {
    width: u32,
    height: u32,
    frame_rate: FrameRate,
    has_alpha: bool,
    ranges: Vec<(usize, usize)>,
}

fn u32_le(bytes: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        bytes
            .get(offset..offset + 4)
            .ok_or_else(limits::invalid)?
            .try_into()
            .map_err(|_| limits::invalid())?,
    ))
}

fn parse_sequence(bytes: &[u8]) -> Result<SequenceIndex> {
    limits::input(bytes)?;
    if bytes.len() < HEADER_LEN || !is_sequence(bytes) {
        return Err(MediaError::Format("invalid PNG sequence header".into()));
    }
    let fps_num = u32_le(bytes, 8)?;
    let fps_den = u32_le(bytes, 12)?;
    let frame_rate =
        FrameRate::new(fps_num, fps_den).map_err(|e| MediaError::Format(e.to_string()))?;
    let width = u32_le(bytes, 16)?;
    let height = u32_le(bytes, 20)?;
    limits::frame_bytes(width, height)?;
    let flags = bytes[24];
    if flags > FLAG_HAS_ALPHA || bytes[25..28] != [0, 0, 0] {
        return Err(MediaError::Format("invalid PNG sequence flags".into()));
    }
    let has_alpha = (flags & FLAG_HAS_ALPHA) != 0;
    let frame_count = u32_le(bytes, 28)? as usize;
    if frame_count == 0 || frame_count > limits::MAX_SEQUENCE_FRAMES {
        return Err(limits::invalid());
    }
    let mut cursor = frame_count
        .checked_mul(4)
        .and_then(|n| n.checked_add(HEADER_LEN))
        .filter(|&n| n <= bytes.len())
        .ok_or_else(limits::invalid)?;
    let mut ranges = Vec::with_capacity(frame_count);
    for i in 0..frame_count {
        let len = u32_le(bytes, HEADER_LEN + i * 4)? as usize;
        if len < PNG_SIGNATURE.len() || len > limits::MAX_SEQUENCE_FRAME_BYTES {
            return Err(limits::invalid());
        }
        let end = cursor
            .checked_add(len)
            .filter(|&e| e <= bytes.len())
            .ok_or_else(limits::invalid)?;
        if !bytes[cursor..end].starts_with(PNG_SIGNATURE) {
            return Err(MediaError::Format(format!(
                "sequence frame {i} is not a PNG"
            )));
        }
        ranges.push((cursor, end));
        cursor = end;
    }
    if cursor != bytes.len() {
        return Err(MediaError::Format("trailing PNG sequence bytes".into()));
    }
    // Verify frame 0 decodes cleanly and matches the declared dimensions.
    let (first, last) = ranges[0];
    let (w0, h0, _, _) = decode_png(&bytes[first..last])?;
    if (w0, h0) != (width, height) {
        return Err(MediaError::Format(
            "PNG sequence dimensions do not match frame 0".into(),
        ));
    }
    Ok(SequenceIndex {
        width,
        height,
        frame_rate,
        has_alpha,
        ranges,
    })
}

fn stream_info(index: &SequenceIndex) -> VideoStreamInfo {
    VideoStreamInfo {
        width: index.width,
        height: index.height,
        frame_rate: index.frame_rate,
        vfr: false,
        color: srgb_color_info(),
        codec: "PNG Sequence".into(),
        pixel_format: if index.has_alpha {
            "RGBA8".into()
        } else {
            "RGB8".into()
        },
        has_alpha: index.has_alpha,
    }
}

/// Probe an `AMSEQ001` PNG sequence blob and return [`MediaInfo`] with [`MediaKind::Sequence`].
pub(crate) fn probe_sequence(bytes: &[u8]) -> Result<MediaInfo> {
    let index = parse_sequence(bytes)?;
    let frame_count = i64::try_from(index.ranges.len()).map_err(|_| limits::invalid())?;
    let duration = index
        .frame_rate
        .frame_to_time(frame_count, Rounding::Ceil)
        .map_err(|_| limits::invalid())?;
    Ok(MediaInfo {
        kind: MediaKind::Sequence,
        duration,
        video: Some(stream_info(&index)),
        audio: Vec::new(),
        container: "PNG Sequence".into(),
    })
}

/// Open a [`VideoDecoder`] over an `AMSEQ001` PNG sequence blob.
pub(crate) fn open_sequence(bytes: Arc<[u8]>) -> Result<Box<dyn VideoDecoder>> {
    let index = parse_sequence(&bytes)?;
    let info = stream_info(&index);
    Ok(Box::new(PngSequenceDecoder {
        bytes,
        ranges: index.ranges,
        info,
    }))
}

/// Frame-exact decoder over a validated `AMSEQ001` PNG sequence blob.
pub struct PngSequenceDecoder {
    bytes: Arc<[u8]>,
    ranges: Vec<(usize, usize)>,
    info: VideoStreamInfo,
}

impl VideoDecoder for PngSequenceDecoder {
    fn info(&self) -> &VideoStreamInfo {
        &self.info
    }

    fn frame_at(&self, media_time: Time) -> Result<Arc<Frame>> {
        if media_time.0 < 0 {
            return Err(limits::invalid());
        }
        let max_index = i64::try_from(self.ranges.len() - 1).map_err(|_| limits::invalid())?;
        let idx = self
            .info
            .frame_rate
            .time_to_frame(media_time, Rounding::Floor)
            .map_err(|_| limits::invalid())?
            .clamp(0, max_index) as usize;
        let (start, end) = self.ranges[idx];
        let (width, height, pixels, _) = decode_png(&self.bytes[start..end])?;
        if (width, height) != (self.info.width, self.info.height) {
            return Err(MediaError::Format(format!(
                "sequence frame {idx} has mismatched dimensions {width}x{height}"
            )));
        }
        Ok(Arc::new(Frame {
            width,
            height,
            pixels: Arc::from(pixels.into_boxed_slice()),
            pts: media_time,
            color: self.info.color,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FilmCraftBackend, MediaBackend};

    fn png_bytes(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::new();
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn sequence_encode_probe_and_seek_round_trip() {
        let f0 = png_bytes(8, 4, [255, 0, 0, 255]);
        let f1 = png_bytes(8, 4, [0, 255, 0, 128]);
        let f2 = png_bytes(8, 4, [0, 0, 255, 0]);
        let fps = FrameRate::new(24, 1).unwrap();
        let seq = encode_png_sequence(&[&f0, &f1, &f2], fps).unwrap();

        let backend = FilmCraftBackend::new();
        let shared: Arc<[u8]> = Arc::from(seq);
        let info = backend.probe_bytes("seq", shared.clone()).unwrap();
        assert_eq!(info.kind, MediaKind::Sequence);
        assert_eq!(info.duration, fps.frame_to_time(3, Rounding::Ceil).unwrap());
        let video = info.video.unwrap();
        assert_eq!((video.width, video.height), (8, 4));
        assert_eq!(video.frame_rate, fps);
        assert!(video.has_alpha);

        let dec = backend.open_video_bytes("seq", shared).unwrap();
        let t2 = fps.frame_to_time(2, Rounding::Floor).unwrap();
        let t1 = fps.frame_to_time(1, Rounding::Floor).unwrap();
        let t0 = fps.frame_to_time(0, Rounding::Floor).unwrap();
        assert_eq!(&dec.frame_at(t2).unwrap().pixels[..4], &[0, 0, 255, 0]);
        assert_eq!(&dec.frame_at(t0).unwrap().pixels[..4], &[255, 0, 0, 255]);
        assert_eq!(&dec.frame_at(t1).unwrap().pixels[..4], &[0, 255, 0, 128]);
    }

    #[test]
    fn sequence_rejects_mismatched_dimensions_and_corrupt_headers() {
        let f0 = png_bytes(8, 4, [255, 0, 0, 255]);
        let f1 = png_bytes(4, 4, [0, 255, 0, 255]);
        let fps = FrameRate::new(30, 1).unwrap();
        assert!(encode_png_sequence(&[&f0, &f1], fps).is_err());
        assert!(encode_png_sequence(&[], fps).is_err());

        let mut seq = encode_png_sequence(&[&f0], fps).unwrap();
        seq[24] = 99; // invalid flag
        assert!(probe_sequence(&seq).is_err());
        assert!(probe_sequence(b"AMSEQ001short").is_err());
    }
}
