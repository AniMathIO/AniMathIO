//! Content-addressed PNG image sequence container (`AMSEQ001`) and decoder.
//!
//! Packing a numbered PNG sequence into one deterministic asset blob keeps the project
//! schema resource-free and self-contained (`.amio` archives, undo/redo, preview, export
//! and retiming all work through [`crate::MediaBackend`] without filesystem coupling).

use std::borrow::Cow;
use std::io::{BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use animathio_core::{AssetBytes, FrameRate, Rounding, Time};
use png::{BitDepth, ColorType, InterlaceInfo};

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

/// Inspect a PNG header and enforce dimension and pixel caps before decoding or RGBA conversion.
fn inspect_png_header(bytes: &[u8]) -> Result<png::Reader<Cursor<&[u8]>>> {
    if !bytes.starts_with(PNG_SIGNATURE) {
        return Err(MediaError::Format("sequence frame is not a PNG".into()));
    }
    if bytes.len() > limits::MAX_SEQUENCE_FRAME_BYTES {
        return Err(MediaError::Invalid(format!(
            "PNG frame exceeds per-frame limit of {} bytes",
            limits::MAX_SEQUENCE_FRAME_BYTES
        )));
    }
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: 128 * 1024 * 1024,
        },
    );
    let info = decoder
        .read_header_info()
        .map_err(|e| MediaError::Decode(format!("PNG sequence frame header invalid: {e}")))?;
    limits::frame_bytes(info.width, info.height)?;
    // Expand palettes, sub-byte grayscale and tRNS. Keep 16-bit samples in each row
    // so the conversion rounds exactly as image::DynamicImage::to_rgba8 did.
    decoder.set_transformations(png::Transformations::EXPAND);
    decoder
        .read_info()
        .map_err(|e| MediaError::Decode(format!("PNG sequence frame header invalid: {e}")))
}

fn png_decode_error(error: png::DecodingError) -> MediaError {
    MediaError::Decode(format!("PNG sequence frame decode failed: {error}"))
}

/// Decode all rows of the first image, including their IDAT checks, and discard them.
/// Import validates corrupt image data without allocating a frame-sized pixel buffer.
fn validate_png(bytes: &[u8]) -> Result<(u32, u32, bool)> {
    let mut reader = inspect_png_header(bytes)?;
    let (width, height) = reader.info().size();
    let has_alpha = matches!(
        reader.output_color_type().0,
        ColorType::GrayscaleAlpha | ColorType::Rgba
    );
    while reader.next_row().map_err(png_decode_error)?.is_some() {}
    Ok((width, height, has_alpha))
}

fn decode_png(bytes: &[u8]) -> Result<(u32, u32, Arc<[u8]>)> {
    let mut reader = inspect_png_header(bytes)?;
    let (width, height) = reader.info().size();
    let (color, depth) = reader.output_color_type();
    let len = limits::frame_bytes(width, height)?;
    // Allocate the final shared RGBA8 frame directly. The decoder only holds rows of
    // native-depth samples, plus one converted scanline for each Adam7 pass.
    let mut pixels: Arc<[u8]> = std::iter::repeat_n(0_u8, len).collect();
    let rgba = Arc::get_mut(&mut pixels).expect("a new frame has one owner");
    let stride = width as usize * 4;
    let source_pixel_size = pixel_size(color, depth);
    let mut scanline = Vec::new();
    let mut offset = 0;
    while let Some(row) = reader.next_interlaced_row().map_err(png_decode_error)? {
        match row.interlace() {
            InterlaceInfo::Null(_) => {
                rgba_row(row.data(), &mut rgba[offset..offset + stride], color, depth);
                offset += stride;
            }
            InterlaceInfo::Adam7(pass) => {
                scanline.resize(row.data().len() / source_pixel_size * 4, 0);
                rgba_row(row.data(), &mut scanline, color, depth);
                png::expand_interlaced_row(rgba, stride, &scanline, pass, 32);
            }
        }
    }
    Ok((width, height, pixels))
}

fn pixel_size(color: ColorType, depth: BitDepth) -> usize {
    color.samples() * if depth == BitDepth::Sixteen { 2 } else { 1 }
}

fn rgba_row(input: &[u8], output: &mut [u8], color: ColorType, depth: BitDepth) {
    if color == ColorType::Rgba && depth == BitDepth::Eight {
        output.copy_from_slice(input);
        return;
    }
    let samples = color.samples();
    for (source, rgba) in input
        .chunks_exact(pixel_size(color, depth))
        .zip(output.chunks_exact_mut(4))
    {
        let mut channels = [0, 0, 0, 255];
        if depth == BitDepth::Sixteen {
            for (dst, sample) in channels.iter_mut().zip(source.as_chunks::<2>().0) {
                *dst = ((u32::from(u16::from_be_bytes(*sample)) + 128) / 257) as u8;
            }
        } else {
            channels[..samples].copy_from_slice(source);
        }
        let [r, g, b, a] = channels;
        let pixel = match color {
            ColorType::Grayscale => [r, r, r, 255],
            ColorType::GrayscaleAlpha => [r, r, r, g],
            ColorType::Rgb | ColorType::Rgba => [r, g, b, a],
            ColorType::Indexed => unreachable!("PNG decoder expands palette entries"),
        };
        rgba.copy_from_slice(&pixel);
    }
}

/// Whether `bytes` carries the `AMSEQ001` PNG sequence header.
#[must_use]
pub(crate) fn is_sequence(bytes: &[u8]) -> bool {
    bytes.starts_with(SEQUENCE_MAGIC)
}

/// Streaming packer that validates PNG frames one by one into a seekable staging buffer
/// (typically an anonymous temp file), then emits the final `AMSEQ001` container either as
/// one exact in-memory allocation ([`Self::finish`]) or streamed to a writer such as the
/// asset cache ([`Self::finish_to`]).
pub struct SequencePacker<W: Write + Read + Seek> {
    frame_rate: FrameRate,
    dims: Option<(u32, u32)>,
    has_alpha: bool,
    lengths: Vec<u32>,
    payload_bytes: u64,
    max_bytes: u64,
    staging: BufWriter<W>,
}

impl<W: Write + Read + Seek> SequencePacker<W> {
    /// Start packing a sequence at `frame_rate`, buffering frame payloads into `staging`,
    /// for an in-memory container (at most [`limits::MAX_IN_MEMORY_SEQUENCE_BYTES`]).
    pub fn new(frame_rate: FrameRate, staging: W) -> Result<Self> {
        Self::with_max_bytes(
            frame_rate,
            staging,
            limits::MAX_IN_MEMORY_SEQUENCE_BYTES as u64,
        )
    }

    /// Like [`Self::new`] with a container size limit, at most
    /// [`limits::MAX_SEQUENCE_BYTES`]; a container above the in-memory limit must be
    /// emitted with [`Self::finish_to`].
    pub fn with_max_bytes(frame_rate: FrameRate, staging: W, max_bytes: u64) -> Result<Self> {
        if frame_rate.numerator() == 0 || frame_rate.denominator() == 0 {
            return Err(MediaError::Invalid("frame rate must be positive".into()));
        }
        Ok(Self {
            frame_rate,
            dims: None,
            has_alpha: false,
            lengths: Vec::new(),
            payload_bytes: 0,
            max_bytes: max_bytes.min(limits::MAX_SEQUENCE_BYTES),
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
            .checked_add(png_bytes.len() as u64)
            .ok_or_else(limits::invalid)?;
        let next_total = container_len(self.lengths.len() + 1, next_payload)?;
        if next_total > self.max_bytes {
            return Err(MediaError::Invalid(format!(
                "PNG sequence exceeds aggregate limit of {} bytes",
                self.max_bytes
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

    /// Size in bytes of the container [`Self::finish_to`] would write now.
    #[must_use]
    pub fn container_len(&self) -> u64 {
        container_len(self.lengths.len(), self.payload_bytes).unwrap_or(u64::MAX)
    }

    /// Assemble the final `AMSEQ001` container in memory (at most
    /// [`limits::MAX_IN_MEMORY_SEQUENCE_BYTES`]) with validated sequence metadata.
    pub fn finish(self) -> Result<(Vec<u8>, SequenceMetadata)> {
        let total_len = container_len(self.lengths.len(), self.payload_bytes)
            .ok()
            .filter(|&n| n <= limits::MAX_IN_MEMORY_SEQUENCE_BYTES as u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| {
                MediaError::Invalid(format!(
                    "PNG sequence exceeds in-memory limit of {} bytes",
                    limits::MAX_IN_MEMORY_SEQUENCE_BYTES
                ))
            })?;
        let mut out = Vec::with_capacity(total_len);
        let metadata = self.finish_to(&mut out)?;
        Ok((out, metadata))
    }

    /// Stream the final `AMSEQ001` container (header, length table, then the staged
    /// frames) into `out` without holding it in memory, and return its metadata.
    pub fn finish_to(self, out: &mut dyn Write) -> Result<SequenceMetadata> {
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
        let total_len = container_len(frames, self.payload_bytes)?;
        if total_len > self.max_bytes {
            return Err(limits::invalid());
        }
        let io = |e: std::io::Error| MediaError::Io(e.to_string());
        let mut staging = self
            .staging
            .into_inner()
            .map_err(|e| MediaError::Io(e.error().to_string()))?;
        staging.seek(SeekFrom::Start(0)).map_err(io)?;

        let mut header = Vec::with_capacity(HEADER_LEN + frames * 4);
        header.extend_from_slice(SEQUENCE_MAGIC);
        header.extend_from_slice(&self.frame_rate.numerator().to_le_bytes());
        header.extend_from_slice(&self.frame_rate.denominator().to_le_bytes());
        header.extend_from_slice(&width.to_le_bytes());
        header.extend_from_slice(&height.to_le_bytes());
        header.push(u8::from(self.has_alpha));
        header.extend_from_slice(&[0_u8; 3]);
        header.extend_from_slice(
            &u32::try_from(frames)
                .map_err(|_| limits::invalid())?
                .to_le_bytes(),
        );
        for len in &self.lengths {
            header.extend_from_slice(&len.to_le_bytes());
        }
        out.write_all(&header).map_err(io)?;
        let copied =
            std::io::copy(&mut (&mut staging).take(self.payload_bytes), out).map_err(io)?;
        if copied != self.payload_bytes {
            return Err(MediaError::Io("sequence staging read truncated".into()));
        }
        Ok(SequenceMetadata {
            width,
            height,
            frame_rate: self.frame_rate,
            frames,
            has_alpha: self.has_alpha,
            duration,
        })
    }
}

/// Bytes of a container with `frames` frames and `payload` frame bytes.
fn container_len(frames: usize, payload: u64) -> Result<u64> {
    (frames as u64)
        .checked_mul(4)
        .and_then(|n| n.checked_add(HEADER_LEN as u64))
        .and_then(|n| n.checked_add(payload))
        .ok_or_else(limits::invalid)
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
            .filter(|&n| n <= limits::MAX_IN_MEMORY_SEQUENCE_BYTES)
            .ok_or_else(|| {
                MediaError::Invalid(format!(
                    "PNG sequence exceeds aggregate limit of {} bytes",
                    limits::MAX_IN_MEMORY_SEQUENCE_BYTES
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
    /// Byte range of each frame inside the container, checked against its length.
    ranges: Vec<(u64, u64)>,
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

/// Read `len` bytes at `offset`, bounds-checked against the container. A disk-backed
/// container that was truncated or cannot be read fails here instead of returning short
/// data.
fn read_range(bytes: &AssetBytes, offset: u64, len: u64) -> Result<Cow<'_, [u8]>> {
    let end = offset
        .checked_add(len)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(limits::invalid)?;
    if let Some(memory) = bytes.in_memory() {
        // In range: `end <= len`, and an in-memory length fits in usize.
        return Ok(Cow::Borrowed(&memory[offset as usize..end as usize]));
    }
    let mut buffer = vec![0_u8; usize::try_from(len).map_err(|_| limits::invalid())?];
    bytes
        .read_exact_at(offset, &mut buffer)
        .map_err(|e| MediaError::Io(format!("PNG sequence read failed: {e}")))?;
    Ok(Cow::Owned(buffer))
}

/// Validate an `AMSEQ001` container's header and frame table and return its frame index.
/// Only the header, the table, each frame's PNG signature and frame 0's PNG header are
/// read, so a disk-backed container is indexed without loading its frames.
fn parse_sequence(bytes: &AssetBytes) -> Result<SequenceIndex> {
    let total = bytes.len();
    if total > limits::MAX_SEQUENCE_BYTES || total < HEADER_LEN as u64 {
        return Err(limits::invalid());
    }
    let header = read_range(bytes, 0, HEADER_LEN as u64)?;
    if !is_sequence(&header) {
        return Err(MediaError::Format("invalid PNG sequence header".into()));
    }
    let fps_num = u32_le(&header, 8)?;
    let fps_den = u32_le(&header, 12)?;
    let frame_rate =
        FrameRate::new(fps_num, fps_den).map_err(|e| MediaError::Format(e.to_string()))?;
    let width = u32_le(&header, 16)?;
    let height = u32_le(&header, 20)?;
    limits::frame_bytes(width, height)?;
    let flags = header[24];
    if flags > FLAG_HAS_ALPHA || header[25..28] != [0, 0, 0] {
        return Err(MediaError::Format("invalid PNG sequence flags".into()));
    }
    let has_alpha = (flags & FLAG_HAS_ALPHA) != 0;
    let frame_count = u32_le(&header, 28)? as usize;
    if frame_count == 0 || frame_count > limits::MAX_SEQUENCE_FRAMES {
        return Err(limits::invalid());
    }
    let table = read_range(bytes, HEADER_LEN as u64, frame_count as u64 * 4)?;
    let mut cursor = HEADER_LEN as u64 + frame_count as u64 * 4;
    let mut ranges = Vec::with_capacity(frame_count);
    for i in 0..frame_count {
        let len = u64::from(u32_le(&table, i * 4)?);
        if len < PNG_SIGNATURE.len() as u64 || len > limits::MAX_SEQUENCE_FRAME_BYTES as u64 {
            return Err(limits::invalid());
        }
        let end = cursor
            .checked_add(len)
            .filter(|&e| e <= total)
            .ok_or_else(limits::invalid)?;
        if read_range(bytes, cursor, PNG_SIGNATURE.len() as u64)?.as_ref() != PNG_SIGNATURE {
            return Err(MediaError::Format(format!(
                "sequence frame {i} is not a PNG"
            )));
        }
        ranges.push((cursor, end));
        cursor = end;
    }
    if cursor != total {
        return Err(MediaError::Format("trailing PNG sequence bytes".into()));
    }
    // Validate frame 0's PNG header and dimensions without decoding full pixel data.
    let (first, last) = ranges[0];
    let first_frame = read_range(bytes, first, last - first)?;
    let (w0, h0) = inspect_png_header(&first_frame)?.info().size();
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

/// Probe an `AMSEQ001` PNG sequence (in memory or disk-backed) and return [`MediaInfo`]
/// with [`MediaKind::Sequence`].
pub(crate) fn probe_sequence(bytes: &AssetBytes) -> Result<MediaInfo> {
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

/// Open a [`VideoDecoder`] over an `AMSEQ001` PNG sequence. A disk-backed sequence is read
/// one frame at a time.
pub(crate) fn open_sequence(bytes: AssetBytes) -> Result<Box<dyn VideoDecoder>> {
    let index = parse_sequence(&bytes)?;
    let info = stream_info(&index);
    Ok(Box::new(PngSequenceDecoder {
        bytes,
        ranges: index.ranges,
        info,
    }))
}

/// Frame-exact decoder over a validated `AMSEQ001` PNG sequence. Each frame is read (from
/// memory or the asset cache), bounds-checked and decoded with the same PNG limits and
/// dimension check as at import.
pub struct PngSequenceDecoder {
    bytes: AssetBytes,
    ranges: Vec<(u64, u64)>,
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
        let png = read_range(&self.bytes, start, end - start)?;
        let (width, height, pixels) = decode_png(&png)?;
        if (width, height) != (self.info.width, self.info.height) {
            return Err(MediaError::Format(format!(
                "sequence frame {idx} has mismatched dimensions {width}x{height}"
            )));
        }
        Ok(Arc::new(Frame {
            width,
            height,
            pixels,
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

    // Isolate peak RSS from the other media tests. The 16-bit fixture itself is also
    // generated a row at a time, so it only contributes a small compressed buffer.
    #[cfg(target_os = "linux")]
    #[test]
    fn large_16_bit_png_has_bounded_peak_rss() {
        const CHILD: &str = "ANIMATHIO_TEST_SEQUENCE_RSS_CHILD";
        fn peak_kib() -> u64 {
            std::fs::read_to_string("/proc/self/status")
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix("VmHWM:"))
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap()
        }

        if std::env::var_os(CHILD).is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "sequence::tests::large_16_bit_png_has_bounded_peak_rss",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                child.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        }

        let (width, height) = (4096, 2048);
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Sixteen);
        encoder.set_compression(png::Compression::Fastest);
        let mut writer = encoder.write_header().unwrap();
        let mut stream = writer.stream_writer().unwrap();
        let row = [0x00, 0xff, 0x80, 0x00, 0xff, 0x00, 0xfe, 0xff].repeat(width as usize);
        for _ in 0..height {
            stream.write_all(&row).unwrap();
        }
        stream.finish().unwrap();
        writer.finish().unwrap();

        let fps = FrameRate::new(24, 1).unwrap();
        let mut packer = SequencePacker::with_max_bytes(
            fps,
            Cursor::new(Vec::new()),
            container_len(1, png.len() as u64).unwrap(),
        )
        .unwrap();
        packer.push_frame(&png).unwrap();
        let (packed, meta) = packer.finish().unwrap();
        assert!(meta.has_alpha);
        assert!(peak_kib() < 32 * 1024, "import peak: {} KiB", peak_kib());

        let frame = open_sequence(packed.into())
            .unwrap()
            .frame_at(Time(0))
            .unwrap();
        assert_eq!((frame.width, frame.height), (width, height));
        // Round to the nearest 8-bit value, as in the original image conversion.
        assert_eq!(&frame.pixels[..4], &[1, 128, 254, 254]);
        assert_eq!(&frame.pixels[frame.pixels.len() - 4..], &[1, 128, 254, 254]);
        assert!(peak_kib() < 64 * 1024, "playback peak: {} KiB", peak_kib());
    }

    #[test]
    fn interlaced_16_bit_png_preserves_pixels_and_transparency() {
        let png = include_bytes!("../tests/fixtures/interlaced-gray16.png");
        let expected = image::load_from_memory(png).unwrap().to_rgba8();
        let fps = FrameRate::new(24, 1).unwrap();
        let mut packer = SequencePacker::new(fps, Cursor::new(Vec::new())).unwrap();
        packer.push_frame(png).unwrap();
        let (packed, meta) = packer.finish().unwrap();
        assert!(meta.has_alpha);
        let frame = open_sequence(packed.into())
            .unwrap()
            .frame_at(Time(0))
            .unwrap();
        assert_eq!((frame.width, frame.height), (5, 5));
        assert_eq!(&frame.pixels[..4], &[1, 1, 1, 0]);
        assert_eq!(frame.pixels.as_ref(), expected.as_raw());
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
        assert!(probe_sequence(&seq.into()).is_err());
        assert!(probe_sequence(&AssetBytes::from(b"AMSEQ001short")).is_err());
    }

    /// A disk-like source over a buffer whose readable length can shrink, standing in
    /// for a cache file truncated underneath an open decoder.
    #[derive(Debug)]
    struct Shrinking {
        id: animathio_core::AssetId,
        bytes: Vec<u8>,
        readable: std::sync::atomic::AtomicU64,
    }
    impl animathio_core::AssetSource for Shrinking {
        fn id(&self) -> &animathio_core::AssetId {
            &self.id
        }
        fn len(&self) -> u64 {
            self.bytes.len() as u64
        }
        fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
            let readable = self.readable.load(std::sync::atomic::Ordering::SeqCst);
            if offset + buf.len() as u64 > readable {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            let start = usize::try_from(offset).unwrap();
            buf.copy_from_slice(&self.bytes[start..start + buf.len()]);
            Ok(())
        }
    }

    /// #413 part 2: a disk-backed container decodes the same frames as in memory, frame
    /// by frame, and a source that goes short fails that frame instead of returning junk.
    #[test]
    fn disk_backed_sequences_decode_like_memory_and_fail_cleanly_when_truncated() {
        let frames = [
            png_bytes(8, 4, [255, 0, 0, 255]),
            png_bytes(8, 4, [0, 255, 0, 128]),
            png_bytes(8, 4, [0, 0, 255, 0]),
        ];
        let fps = FrameRate::new(24, 1).unwrap();
        let mut packer = SequencePacker::new(fps, Cursor::new(Vec::new())).unwrap();
        for frame in &frames {
            packer.push_frame(frame).unwrap();
        }
        let mut streamed = Vec::new();
        let metadata = packer.finish_to(&mut streamed).unwrap();
        assert_eq!(metadata.frames, 3);
        let refs: Vec<&[u8]> = frames.iter().map(Vec::as_slice).collect();
        assert_eq!(streamed, encode_png_sequence(&refs, fps).unwrap());

        let source = Arc::new(Shrinking {
            id: animathio_core::AssetId::of(&streamed),
            bytes: streamed.clone(),
            readable: std::sync::atomic::AtomicU64::new(streamed.len() as u64),
        });
        let disk = AssetBytes::from_source(source.clone());
        let memory = open_sequence(streamed.into()).unwrap();
        let backend = FilmCraftBackend::new();
        assert_eq!(
            backend.probe_asset("seq", &disk).unwrap().kind,
            MediaKind::Sequence
        );
        let decoder = backend.open_video_asset("seq", &disk).unwrap();
        for index in 0..3_i64 {
            let time = fps.frame_to_time(index, Rounding::Floor).unwrap();
            assert_eq!(
                decoder.frame_at(time).unwrap().pixels,
                memory.frame_at(time).unwrap().pixels
            );
        }
        // Truncate below the last frame: earlier frames still decode, the last one fails.
        let (last_start, _) = parse_sequence(&disk).unwrap().ranges[2];
        source
            .readable
            .store(last_start + 4, std::sync::atomic::Ordering::SeqCst);
        assert!(decoder.frame_at(Time(0)).is_ok());
        let last = fps.frame_to_time(2, Rounding::Floor).unwrap();
        assert!(decoder.frame_at(last).is_err());
        // A disk-backed asset that is not a sequence is rejected, not misread.
        let other = AssetBytes::from_source(Arc::new(Shrinking {
            id: animathio_core::AssetId::of(b"not a sequence"),
            bytes: b"not a sequence".to_vec(),
            readable: std::sync::atomic::AtomicU64::new(14),
        }));
        assert!(backend.probe_asset("x", &other).is_err());
        assert!(backend.open_audio_asset("x", &disk).is_err());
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
