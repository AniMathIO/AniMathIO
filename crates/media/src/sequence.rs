//! Content-addressed PNG image sequence container (`AMSEQ001`) and decoder.
//!
//! Packing a numbered PNG sequence into one deterministic asset blob keeps the project
//! schema resource-free and self-contained (`.amio` archives, undo/redo, preview, export
//! and retiming all work through [`crate::MediaBackend`] without filesystem coupling).

use std::io::{BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use animathio_core::{FrameRate, Rounding, Time};
use image::codecs::png::PngDecoder;
use image::{ImageDecoder, Limits};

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

/// Validated metadata produced while packing a PNG image sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SequenceMetadata {
    /// Decoded video frame width in pixels.
    pub width: u32,
    /// Decoded video frame height in pixels.
    pub height: u32,
    /// Sequence playback frame rate.
    pub frame_rate: FrameRate,
    /// Number of packed PNG frames.
    pub frames: usize,
    /// Whether any packed frame has an alpha channel.
    pub has_alpha: bool,
    /// Total sequence duration derived from `frames` and `frame_rate`.
    pub duration: Time,
}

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

/// A PNG decoder positioned after a validated header, with its width, height and alpha flag.
type InspectedPng<'a> = (PngDecoder<Cursor<&'a [u8]>>, u32, u32, bool);

/// Inspect a PNG header and enforce dimension and pixel caps before decoding or RGBA conversion.
fn inspect_png_header(bytes: &[u8]) -> Result<InspectedPng<'_>> {
    if !bytes.starts_with(PNG_SIGNATURE) {
        return Err(MediaError::Format("sequence frame is not a PNG".into()));
    }
    if bytes.len() > limits::MAX_SEQUENCE_FRAME_BYTES {
        return Err(MediaError::Invalid(format!(
            "PNG frame exceeds per-frame limit of {} bytes",
            limits::MAX_SEQUENCE_FRAME_BYTES
        )));
    }
    let decoder = PngDecoder::with_limits(Cursor::new(bytes), png_limits())
        .map_err(|e| MediaError::Decode(format!("PNG sequence frame header invalid: {e}")))?;
    let (width, height) = decoder.dimensions();
    limits::frame_bytes(width, height)?;
    let has_alpha = decoder.color_type().has_alpha();
    Ok((decoder, width, height, has_alpha))
}

/// Fully decode one PNG frame after the header, dimension and pixel checks, and return
/// its width, height and alpha flag. The decoded pixels (native colour type, no RGBA
/// conversion) are dropped before returning, so packing holds at most one decoded frame.
/// This catches a valid header over corrupt image data at import, not at playback.
fn validate_png(bytes: &[u8]) -> Result<(u32, u32, bool)> {
    let (decoder, width, height, has_alpha) = inspect_png_header(bytes)?;
    let mut pixels =
        vec![0_u8; usize::try_from(decoder.total_bytes()).map_err(|_| limits::invalid())?];
    decoder
        .read_image(&mut pixels)
        .map_err(|e| MediaError::Decode(format!("PNG sequence frame decode failed: {e}")))?;
    drop(pixels);
    Ok((width, height, has_alpha))
}

fn decode_png(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>, bool)> {
    let (decoder, width, height, has_alpha) = inspect_png_header(bytes)?;
    let image = image::DynamicImage::from_decoder(decoder)
        .map_err(|e| MediaError::Decode(format!("PNG sequence frame decode failed: {e}")))?;
    let rgba = image.to_rgba8();
    Ok((width, height, rgba.into_raw(), has_alpha))
}

/// Whether `bytes` carries the `AMSEQ001` PNG sequence header.
#[must_use]
pub(crate) fn is_sequence(bytes: &[u8]) -> bool {
    bytes.starts_with(SEQUENCE_MAGIC)
}

/// Streaming packer that validates PNG headers frame by frame into a seekable staging buffer
/// (typically an anonymous temp file) and emits the final `AMSEQ001` buffer with one exact
/// allocation.
pub struct SequencePacker<W: Write + Read + Seek> {
    frame_rate: FrameRate,
    dims: Option<(u32, u32)>,
    has_alpha: bool,
    lengths: Vec<u32>,
    payload_bytes: usize,
    staging: BufWriter<W>,
}

impl<W: Write + Read + Seek> SequencePacker<W> {
    /// Start packing a sequence at `frame_rate`, buffering frame payloads into `staging`.
    pub fn new(frame_rate: FrameRate, staging: W) -> Result<Self> {
        if frame_rate.numerator() == 0 || frame_rate.denominator() == 0 {
            return Err(MediaError::Invalid("frame rate must be positive".into()));
        }
        Ok(Self {
            frame_rate,
            dims: None,
            has_alpha: false,
            lengths: Vec::new(),
            payload_bytes: 0,
            staging: BufWriter::new(staging),
        })
    }

    /// Validate and append one PNG frame to the staging buffer.
    pub fn push_frame(&mut self, png_bytes: &[u8]) -> Result<()> {
        if self.lengths.len() >= limits::MAX_SEQUENCE_FRAMES {
            return Err(MediaError::Invalid(format!(
                "sequence exceeds maximum of {} frames",
                limits::MAX_SEQUENCE_FRAMES
            )));
        }
        if png_bytes.len() > limits::MAX_SEQUENCE_FRAME_BYTES {
            return Err(MediaError::Invalid(format!(
                "PNG frame exceeds per-frame limit of {} bytes",
                limits::MAX_SEQUENCE_FRAME_BYTES
            )));
        }
        let next_payload = self
            .payload_bytes
            .checked_add(png_bytes.len())
            .ok_or_else(limits::invalid)?;
        let next_total = (self.lengths.len() + 1)
            .checked_mul(4)
            .and_then(|n| n.checked_add(HEADER_LEN))
            .and_then(|n| n.checked_add(next_payload))
            .ok_or_else(limits::invalid)?;
        if next_total > limits::MAX_SEQUENCE_BYTES {
            return Err(MediaError::Invalid(format!(
                "PNG sequence exceeds aggregate limit of {} bytes",
                limits::MAX_SEQUENCE_BYTES
            )));
        }

        let (width, height, frame_alpha) = validate_png(png_bytes)?;
        match self.dims {
            None => self.dims = Some((width, height)),
            Some(dims) if dims != (width, height) => {
                let index = self.lengths.len();
                return Err(MediaError::Format(format!(
                    "sequence frame {index} has dimensions {width}x{height}, expected {}x{}",
                    dims.0, dims.1
                )));
            }
            Some(_) => {}
        }
        let len = u32::try_from(png_bytes.len()).map_err(|_| limits::invalid())?;
        self.staging
            .write_all(png_bytes)
            .map_err(|e| MediaError::Io(e.to_string()))?;
        self.lengths.push(len);
        self.payload_bytes = next_payload;
        self.has_alpha |= frame_alpha;
        Ok(())
    }

    /// Assemble the final `AMSEQ001` container bytes and validated sequence metadata.
    pub fn finish(self) -> Result<(Vec<u8>, SequenceMetadata)> {
        if self.lengths.is_empty() {
            return Err(MediaError::Invalid("sequence contains no frames".into()));
        }
        let (width, height) = self.dims.ok_or_else(limits::invalid)?;
        let frames = self.lengths.len();
        let frame_count_i64 = i64::try_from(frames).map_err(|_| limits::invalid())?;
        let duration = self
            .frame_rate
            .frame_to_time(frame_count_i64, Rounding::Ceil)
            .map_err(|_| limits::invalid())?;
        let total_len = frames
            .checked_mul(4)
            .and_then(|n| n.checked_add(HEADER_LEN))
            .and_then(|n| n.checked_add(self.payload_bytes))
            .filter(|&n| n <= limits::MAX_SEQUENCE_BYTES)
            .ok_or_else(limits::invalid)?;

        let mut staging = self
            .staging
            .into_inner()
            .map_err(|e| MediaError::Io(e.error().to_string()))?;
        staging
            .seek(SeekFrom::Start(0))
            .map_err(|e| MediaError::Io(e.to_string()))?;

        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(SEQUENCE_MAGIC);
        out.extend_from_slice(&self.frame_rate.numerator().to_le_bytes());
        out.extend_from_slice(&self.frame_rate.denominator().to_le_bytes());
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.push(u8::from(self.has_alpha));
        out.extend_from_slice(&[0_u8; 3]);
        out.extend_from_slice(
            &u32::try_from(frames)
                .map_err(|_| limits::invalid())?
                .to_le_bytes(),
        );
        for len in self.lengths {
            out.extend_from_slice(&len.to_le_bytes());
        }
        std::io::copy(&mut staging, &mut out).map_err(|e| MediaError::Io(e.to_string()))?;
        if out.len() != total_len {
            return Err(MediaError::Io("sequence staging read truncated".into()));
        }
        Ok((
            out,
            SequenceMetadata {
                width,
                height,
                frame_rate: self.frame_rate,
                frames,
                has_alpha: self.has_alpha,
                duration,
            },
        ))
    }
}

/// Pack validated PNG frame blobs into a deterministic `AMSEQ001` sequence asset.
///
/// Enforces frame-count, byte-size, dimension, pixel-count, and PNG header bounds before allocating
/// the combined container buffer.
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
            return Err(MediaError::Invalid(format!(
                "PNG frame exceeds per-frame limit of {} bytes",
                limits::MAX_SEQUENCE_FRAME_BYTES
            )));
        }
        total_len = total_len
            .checked_add(frame.len())
            .filter(|&n| n <= limits::MAX_SEQUENCE_BYTES)
            .ok_or_else(|| {
                MediaError::Invalid(format!(
                    "PNG sequence exceeds aggregate limit of {} bytes",
                    limits::MAX_SEQUENCE_BYTES
                ))
            })?;
    }

    let mut expected_dims: Option<(u32, u32)> = None;
    let mut has_alpha = false;
    for (index, frame) in frames.iter().enumerate() {
        let (width, height, frame_alpha) = validate_png(frame)?;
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
    if bytes.len() > limits::MAX_SEQUENCE_BYTES || bytes.len() < HEADER_LEN {
        return Err(limits::invalid());
    }
    if !is_sequence(bytes) {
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
    // Validate frame 0's PNG header and dimensions without decoding full pixel data.
    let (first, last) = ranges[0];
    let (_, w0, h0, _) = inspect_png_header(&bytes[first..last])?;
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
    use image::ImageFormat;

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

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffff_u32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    #[test]
    fn sequence_packer_streams_and_rejects_oversized_pixel_header_before_decode() {
        let f0 = png_bytes(8, 4, [255, 0, 0, 255]);
        let f1 = png_bytes(8, 4, [0, 255, 0, 128]);
        let fps = FrameRate::new(24, 1).unwrap();
        let mut packer = SequencePacker::new(fps, Cursor::new(Vec::new())).unwrap();
        packer.push_frame(&f0).unwrap();
        packer.push_frame(&f1).unwrap();
        let (packed, meta) = packer.finish().unwrap();
        assert_eq!(packed, encode_png_sequence(&[&f0, &f1], fps).unwrap());
        assert_eq!(meta.width, 8);
        assert_eq!(meta.height, 4);
        assert_eq!(meta.frames, 2);
        assert!(meta.has_alpha);

        // Forge an IHDR declaring 6000x6000 (36 MP > 32 MP MAX_PIXELS) on a tiny 1x1 RGB PNG.
        let mut forged = Vec::new();
        image::RgbImage::from_pixel(1, 1, image::Rgb([10, 20, 30]))
            .write_to(&mut Cursor::new(&mut forged), ImageFormat::Png)
            .unwrap();
        // Bytes 12..16 are "IHDR", 16..20 width, 20..24 height, 29..33 CRC(IHDR..height+flags).
        forged[16..20].copy_from_slice(&6000_u32.to_be_bytes());
        forged[20..24].copy_from_slice(&6000_u32.to_be_bytes());
        let crc = crc32(&forged[12..29]);
        forged[29..33].copy_from_slice(&crc.to_be_bytes());

        assert!(inspect_png_header(&forged).is_err());
        assert!(decode_png(&forged).is_err());
    }

    #[test]
    fn sequence_packer_rejects_valid_header_over_corrupt_image_data() {
        let good = png_bytes(8, 4, [10, 20, 30, 255]);
        // Corrupt the zlib stream inside IDAT and fix up the chunk CRC, so the
        // signature, IHDR and chunk framing stay valid and only decoding fails.
        let mut corrupt = good.clone();
        let idat = corrupt
            .windows(4)
            .position(|w| w == b"IDAT")
            .expect("IDAT chunk");
        let len = u32::from_be_bytes(corrupt[idat - 4..idat].try_into().unwrap()) as usize;
        for byte in &mut corrupt[idat + 4 + 2..idat + 4 + len] {
            *byte ^= 0xa5;
        }
        let crc = crc32(&corrupt[idat..idat + 4 + len]);
        corrupt[idat + 4 + len..idat + 8 + len].copy_from_slice(&crc.to_be_bytes());
        assert!(
            inspect_png_header(&corrupt).is_ok(),
            "header must still parse"
        );

        let fps = FrameRate::new(24, 1).unwrap();
        let mut packer = SequencePacker::new(fps, Cursor::new(Vec::new())).unwrap();
        packer.push_frame(&good).unwrap();
        let err = packer.push_frame(&corrupt).unwrap_err();
        assert!(matches!(err, MediaError::Decode(_)), "{err}");
        assert!(encode_png_sequence(&[&good, &corrupt], fps).is_err());
    }
}
