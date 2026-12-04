//! The pluggable media backend trait and the FilmCraft implementation.
//!
//! The FFmpeg fallback backend is intentionally not implemented yet; the trait is shaped so it
//! can be added later without touching callers.

use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use animathio_core::{AssetBytes, FrameRate, TICKS_PER_SECOND, Time};
use filmcraft_media::{FrameRequest, SharedSource};

use crate::color::{self, ColorInfo};
use crate::frame::Frame;
use crate::info::{AudioStreamInfo, MediaInfo, MediaKind, VideoStreamInfo};
use crate::time::{from_filmcraft, to_filmcraft};
use crate::{MediaError, Result};

/// Decodes video frames for one asset.
pub trait VideoDecoder: Send + Sync {
    /// Static metadata for this stream.
    fn info(&self) -> &VideoStreamInfo;
    /// Decode the frame displayed at `media_time` as straight-alpha RGBA8.
    fn frame_at(&self, media_time: Time) -> Result<Arc<Frame>>;
}

/// Decodes PCM ranges for one asset.
pub trait AudioDecoder: Send + Sync {
    /// Static metadata for this stream.
    fn info(&self) -> &AudioStreamInfo;
    /// Decode `len` frames of interleaved f32 samples starting at `media_time`, at the stream's sample rate.
    fn samples(&self, media_time: Time, len: usize) -> Result<Arc<[f32]>>;
}

/// A media backend: probes files and opens decoders. Implementations are cheap, shared handles;
/// decoded resources are owned by the [`MediaPool`](crate::MediaPool).
pub trait MediaBackend: Send + Sync {
    /// Read metadata from in-memory encoded media.
    fn probe_bytes(&self, _name: &str, _bytes: Arc<[u8]>) -> Result<MediaInfo> {
        Err(MediaError::Format("byte loading unavailable".into()))
    }
    /// Open video from verified in-memory asset bytes.
    fn open_video_bytes(&self, _name: &str, _bytes: Arc<[u8]>) -> Result<Box<dyn VideoDecoder>> {
        Err(MediaError::Format("byte loading unavailable".into()))
    }
    /// Open audio from verified in-memory asset bytes.
    fn open_audio_bytes(&self, _name: &str, _bytes: Arc<[u8]>) -> Result<Box<dyn AudioDecoder>> {
        Err(MediaError::Format("byte loading unavailable".into()))
    }
    /// Read metadata from an asset in memory or on disk. In-memory bytes go through
    /// [`Self::probe_bytes`]; a backend that can read disk-backed assets overrides this.
    fn probe_asset(&self, name: &str, bytes: &AssetBytes) -> Result<MediaInfo> {
        match bytes.in_memory() {
            Some(memory) => self.probe_bytes(name, Arc::clone(memory)),
            None => Err(MediaError::Format("disk-backed assets unsupported".into())),
        }
    }
    /// Open video from an asset in memory or on disk (see [`Self::probe_asset`]).
    fn open_video_asset(&self, name: &str, bytes: &AssetBytes) -> Result<Box<dyn VideoDecoder>> {
        match bytes.in_memory() {
            Some(memory) => self.open_video_bytes(name, Arc::clone(memory)),
            None => Err(MediaError::Format("disk-backed assets unsupported".into())),
        }
    }
    /// Open audio from an asset in memory. Disk-backed assets are PNG sequences, which
    /// have no audio.
    fn open_audio_asset(&self, name: &str, bytes: &AssetBytes) -> Result<Box<dyn AudioDecoder>> {
        match bytes.in_memory() {
            Some(memory) => self.open_audio_bytes(name, Arc::clone(memory)),
            None => Err(MediaError::NoStream("audio")),
        }
    }
    /// Read static metadata from a file.
    fn probe(&self, path: &Path) -> Result<MediaInfo>;
    /// Open a video decoder for `path`.
    fn open_video(&self, path: &Path) -> Result<Box<dyn VideoDecoder>>;
    /// Open an audio decoder for `path`.
    fn open_audio(&self, path: &Path) -> Result<Box<dyn AudioDecoder>>;
}

/// The FilmCraft backend (MP4/MOV/Matroska/WebM/Ogg/MPEG-TS and standalone audio, via
/// `filmcraft-codecs`).
///
/// Decoding uses FilmCraft's GOP-aware seek. Byte-based loading shares one encoded asset allocation.
#[derive(Default)]
pub struct FilmCraftBackend;

impl FilmCraftBackend {
    /// Create an empty backend.
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    fn load(path: &Path) -> Result<Arc<[u8]>> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .map_err(|e| MediaError::Io(e.to_string()))?
            .take(crate::limits::MAX_INPUT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| MediaError::Io(e.to_string()))?;
        crate::limits::input(&bytes)?;
        Ok(bytes.into())
    }
}

fn open_source(name: &str, bytes: Arc<[u8]>) -> Result<SharedSource> {
    crate::limits::input(&bytes)?;
    let source = filmcraft_codecs::open_bytes(name, bytes).map_err(|e| match e {
        filmcraft_media::MediaError::Unsupported(msg) | filmcraft_media::MediaError::Io(msg) => {
            MediaError::Format(msg)
        }
        other => MediaError::Decode(other.to_string()),
    })?;
    let info = source.info();
    if info.duration.0 < 0 {
        return Err(crate::limits::invalid());
    }
    if let Some(v) = &info.video {
        crate::limits::frame_bytes(v.width, v.height)?;
        let frames = i128::from(info.duration.0) * i128::from(v.frame_rate.num)
            / i128::from(filmcraft_time::TICKS_PER_SECOND)
            / i128::from(v.frame_rate.den.max(1));
        if frames > i128::from(crate::limits::MAX_FRAMES) {
            return Err(crate::limits::invalid());
        }
    }
    for a in &info.audio_streams {
        crate::limits::audio(a.sample_rate, a.channels as usize, 0)?;
    }
    Ok(source)
}

fn map_media_error(e: filmcraft_media::MediaError) -> MediaError {
    match e {
        filmcraft_media::MediaError::NoStream(kind) => MediaError::NoStream(kind),
        filmcraft_media::MediaError::Unsupported(msg) | filmcraft_media::MediaError::Io(msg) => {
            MediaError::Format(msg)
        }
        other => MediaError::Decode(other.to_string()),
    }
}

fn core_frame_rate(num: i64, den: i64) -> FrameRate {
    let num = u32::try_from(num.max(0)).unwrap_or(30);
    let den = u32::try_from(den.max(0)).unwrap_or(1);
    FrameRate::new(num, den).unwrap_or_default()
}

fn media_info(source: &SharedSource, bytes: &[u8]) -> MediaInfo {
    let mi = source.info();
    let kind = match mi.kind {
        filmcraft_media::MediaKind::Movie => MediaKind::Movie,
        filmcraft_media::MediaKind::AudioOnly => MediaKind::AudioOnly,
        filmcraft_media::MediaKind::Still => MediaKind::Still,
        filmcraft_media::MediaKind::ImageSequence | filmcraft_media::MediaKind::Synthetic => {
            MediaKind::Sequence
        }
    };
    let mut video = None;
    if let Some(v) = mi.video.as_ref() {
        let (color, vfr) = color::resolve(bytes, v.color);
        video = Some(VideoStreamInfo {
            width: v.width,
            height: v.height,
            frame_rate: core_frame_rate(v.frame_rate.num, v.frame_rate.den),
            vfr,
            color,
            codec: v.codec.clone(),
            pixel_format: v.pixel_format.clone(),
            has_alpha: v.has_alpha,
        });
    }
    MediaInfo {
        kind,
        duration: from_filmcraft(mi.duration),
        video,
        audio: mi
            .audio_streams
            .iter()
            .map(|a| AudioStreamInfo {
                sample_rate: a.sample_rate,
                channels: a.channels,
                codec: a.codec.clone(),
            })
            .collect(),
        container: mi.container.clone(),
    }
}

/// A FilmCraft-backed video decoder with explicit BT.601-defaulted colour conversion.
pub struct FilmCraftVideoDecoder {
    source: SharedSource,
    info: VideoStreamInfo,
    color: ColorInfo,
}

impl VideoDecoder for FilmCraftVideoDecoder {
    fn info(&self) -> &VideoStreamInfo {
        &self.info
    }

    fn frame_at(&self, media_time: Time) -> Result<Arc<Frame>> {
        let _timer = animathio_core::timing::Timer::new("decode");
        if media_time.0 < 0 {
            return Err(crate::limits::invalid());
        }
        let demux = animathio_core::timing::Timer::new("decode-codec");
        let frame = self
            .source
            .video_frame(FrameRequest::full(to_filmcraft(media_time)))
            .map_err(map_media_error)?;
        drop(demux);
        crate::limits::frame_bytes(frame.width, frame.height)?;
        let _convert = animathio_core::timing::Timer::new("decode-yuv-to-rgba");
        let rgba = color::frame_to_rgba8(&frame, self.color)?;
        Ok(Arc::new(Frame {
            width: frame.width,
            height: frame.height,
            pixels: Arc::from(rgba.into_boxed_slice()),
            pts: media_time,
            color: self.color,
        }))
    }
}

fn parse_atom_header(bytes: &[u8]) -> Option<(&[u8; 4], usize, usize)> {
    if bytes.len() < 8 {
        return None;
    }
    let raw_size = u32::from_be_bytes(bytes[0..4].try_into().ok()?);
    let kind: &[u8; 4] = bytes[4..8].try_into().ok()?;
    let (size, header) = match raw_size {
        0 => (bytes.len(), 8),
        1 => {
            if bytes.len() < 16 {
                return None;
            }
            let ext = u64::from_be_bytes(bytes[8..16].try_into().ok()?);
            (usize::try_from(ext).ok()?, 16)
        }
        _ => (raw_size as usize, 8),
    };
    if size < header || size > bytes.len() {
        return None;
    }
    Some((kind, size, header))
}

/// Major and compatible brands of the QuickTime / ISO base media family the demuxer
/// handles (MP4, MOV, M4V, 3GP, fragmented/DASH MP4).
const VIDEO_BRANDS: &[&[u8; 4]] = &[
    b"qt  ", b"isom", b"iso2", b"iso3", b"iso4", b"iso5", b"iso6", b"iso7", b"iso8", b"iso9",
    b"mp41", b"mp42", b"mp71", b"avc1", b"av01", b"hvc1", b"hev1", b"M4V ", b"M4VH", b"M4VP",
    b"f4v ", b"3gp4", b"3gp5", b"3gp6", b"3gp7", b"3gg6", b"3g2a", b"dash", b"msdh", b"msix",
    b"mmp4", b"MSNV", b"XAVC",
];

fn ftyp_brands(bytes: &[u8]) -> Option<(&[u8; 4], &[[u8; 4]])> {
    let (kind, size, header) = parse_atom_header(bytes)?;
    if kind != b"ftyp" {
        return None;
    }
    let (major, rest) = bytes[header..size].split_first_chunk::<4>()?;
    // Major brand, minor version, then a list of 4-byte compatible brands.
    Some((major, rest.get(4..)?.as_chunks::<4>().0))
}

/// `ftyp` must name a known video brand as its major brand or among its compatible
/// brands, so an arbitrary file that happens to carry an `ftyp` header (HEIF images,
/// AVIF and other brands with no video-family compatible brand) falls through to
/// the audio probe instead of being routed to the video demuxer.
fn known_video_brand(bytes: &[u8]) -> bool {
    ftyp_brands(bytes).is_some_and(|(major, compatible)| {
        VIDEO_BRANDS.contains(&major)
            || compatible.iter().any(|brand| VIDEO_BRANDS.contains(&brand))
    })
}

/// Whether `bytes` should be routed to the MP4/MOV demuxer: ISOBMFF framing and,
/// when the file opens with `ftyp`, a known video brand.
pub(crate) fn isobmff_container(bytes: &[u8]) -> bool {
    isobmff_framed(bytes)
        && (parse_atom_header(bytes).is_some_and(|(kind, _, _)| kind != b"ftyp")
            || known_video_brand(bytes))
}

/// Whether `bytes` has ISOBMFF/QuickTime top-level framing, whatever its brand.
/// Input bounds use this, so a forged or unknown brand cannot skip the sample-table
/// checks.
pub(crate) fn isobmff_framed(bytes: &[u8]) -> bool {
    let Some((first_kind, _, _)) = parse_atom_header(bytes) else {
        return false;
    };
    if first_kind == b"ftyp" {
        return true;
    }
    if !matches!(first_kind, b"moov" | b"mdat" | b"wide" | b"free" | b"skip") {
        return false;
    }
    // Non-`ftyp` QuickTime files still must have valid top-level atom framing and
    // a structural container marker (`moov` with a child atom, or `ftyp`) so stray
    // 4-byte matches fall through to the other probes.
    let mut seen_moov_or_ftyp = false;
    let mut offset = 0usize;
    let mut atoms = 0usize;
    while offset < bytes.len() {
        if atoms >= 64 {
            break;
        }
        let Some((kind, size, header)) = parse_atom_header(&bytes[offset..]) else {
            return false;
        };
        if !kind.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
            return false;
        }
        if kind == b"moov" {
            let body = &bytes[offset + header..offset + size];
            let Some((child, _, _)) = parse_atom_header(body) else {
                return false;
            };
            if !child.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
                return false;
            }
            seen_moov_or_ftyp = true;
        } else if kind == b"ftyp" {
            seen_moov_or_ftyp = true;
        }
        offset += size;
        atoms += 1;
    }
    seen_moov_or_ftyp && (offset == bytes.len() || atoms >= 64)
}

fn indexed_container(bytes: &[u8]) -> bool {
    isobmff_container(bytes)
        || bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3])
        || crate::sequence::is_sequence(bytes)
}

/// Open audio-only media (WAV, MP3, FLAC, Vorbis, Opus, ...) as a streaming source: the
/// asset is scanned once for its exact length, never held decoded in memory. The source
/// shares `bytes`, so the caller's encoded copy is the only one.
fn bounded_audio(bytes: Arc<[u8]>) -> Result<animathio_audio::SymphoniaSource> {
    crate::limits::input(&bytes)?;
    let major_brand = ftyp_brands(&bytes).map(|(major, _)| *major);
    let source = animathio_audio::SymphoniaSource::from_bytes_with_limits(
        bytes,
        animathio_audio::DecodeLimits {
            max_duration: std::time::Duration::from_hours(4),
            max_samples: animathio_audio::MAX_INTERLEAVED_SAMPLES,
        },
    )
    .map_err(|e| {
        major_brand.map_or_else(
            || MediaError::Decode(e.to_string()),
            |brand| {
                MediaError::Format(format!(
                    "unsupported MP4/MOV video brand {:?}; audio probe failed: {e}",
                    String::from_utf8_lossy(&brand)
                ))
            },
        )
    })?;
    let info = source.info();
    crate::limits::audio(info.rate, usize::from(info.channels), 0)?;
    Ok(source)
}

struct BoundedAudioDecoder {
    reader: std::sync::Mutex<Box<dyn animathio_audio::PcmReader>>,
    rate: u32,
    channels: usize,
    info: AudioStreamInfo,
}
impl AudioDecoder for BoundedAudioDecoder {
    fn info(&self) -> &AudioStreamInfo {
        &self.info
    }
    fn samples(&self, media_time: Time, len: usize) -> Result<Arc<[f32]>> {
        crate::limits::audio(self.info.sample_rate, self.info.channels as usize, len)?;
        if media_time.0 < 0 {
            return Err(crate::limits::invalid());
        }
        let start = u64::try_from(sample_index(media_time, self.rate))
            .map_err(|_| crate::limits::invalid())?;
        let mut output = Vec::with_capacity(len * self.channels);
        self.reader
            .lock()
            .map_err(|_| crate::limits::invalid())?
            .read_at(start, len, &mut output)
            .map_err(|e| MediaError::Decode(e.to_string()))?;
        output.resize(len * self.channels, 0.0);
        Ok(output.into())
    }
}

/// A FilmCraft-backed audio decoder returning interleaved f32 PCM.
pub struct FilmCraftAudioDecoder {
    source: SharedSource,
    info: AudioStreamInfo,
}

impl AudioDecoder for FilmCraftAudioDecoder {
    fn info(&self) -> &AudioStreamInfo {
        &self.info
    }

    fn samples(&self, media_time: Time, len: usize) -> Result<Arc<[f32]>> {
        if media_time.0 < 0 {
            return Err(crate::limits::invalid());
        }
        let sample_rate = self.info.sample_rate;
        crate::limits::audio(sample_rate, self.info.channels as usize, len)?;
        if sample_rate == 0 {
            return Err(MediaError::NoStream("audio"));
        }
        let start = sample_index(media_time, sample_rate);
        let buffer = self
            .source
            .audio(start, len, sample_rate)
            .map_err(map_media_error)?;
        Ok(Arc::from(buffer.interleaved().into_boxed_slice()))
    }
}

fn sample_index(time: Time, sample_rate: u32) -> i64 {
    let n = i128::from(time.0) * i128::from(sample_rate);
    let d = i128::from(TICKS_PER_SECOND);
    n.div_euclid(d)
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

impl MediaBackend for FilmCraftBackend {
    fn probe_asset(&self, name: &str, bytes: &AssetBytes) -> Result<MediaInfo> {
        match bytes.in_memory() {
            Some(memory) => self.probe_bytes(name, Arc::clone(memory)),
            // Disk-backed assets are PNG sequences; the index check rejects anything else.
            None => crate::sequence::probe_sequence(bytes),
        }
    }
    fn open_video_asset(&self, name: &str, bytes: &AssetBytes) -> Result<Box<dyn VideoDecoder>> {
        match bytes.in_memory() {
            Some(memory) => self.open_video_bytes(name, Arc::clone(memory)),
            None => crate::sequence::open_sequence(bytes.clone()),
        }
    }
    fn probe(&self, path: &Path) -> Result<MediaInfo> {
        self.probe_bytes("media", Self::load(path)?)
    }
    fn probe_bytes(&self, name: &str, bytes: Arc<[u8]>) -> Result<MediaInfo> {
        if crate::sequence::is_sequence(&bytes) {
            return crate::sequence::probe_sequence(&bytes.into());
        }
        if !indexed_container(&bytes) {
            let source = bounded_audio(bytes)?;
            let pcm = source.info();
            return Ok(MediaInfo {
                kind: MediaKind::AudioOnly,
                duration: Time(
                    i64::try_from(
                        i128::from(pcm.frames) * i128::from(TICKS_PER_SECOND)
                            / i128::from(pcm.rate),
                    )
                    .map_err(|_| crate::limits::invalid())?,
                ),
                video: None,
                audio: vec![AudioStreamInfo {
                    sample_rate: pcm.rate,
                    channels: u32::from(pcm.channels),
                    codec: "PCM (Symphonia)".into(),
                }],
                container: "audio".into(),
            });
        }
        let source = open_source(name, bytes.clone())?;
        Ok(media_info(&source, &bytes))
    }

    fn open_video(&self, path: &Path) -> Result<Box<dyn VideoDecoder>> {
        self.open_video_bytes("media", Self::load(path)?)
    }
    fn open_video_bytes(&self, name: &str, bytes: Arc<[u8]>) -> Result<Box<dyn VideoDecoder>> {
        if crate::sequence::is_sequence(&bytes) {
            return crate::sequence::open_sequence(bytes.into());
        }
        if !indexed_container(&bytes) {
            return Err(MediaError::NoStream("video"));
        }
        let source = open_source(name, bytes.clone())?;
        let mi = source.info();
        let v = mi.video.as_ref().ok_or(MediaError::NoStream("video"))?;
        let (color, vfr) = color::resolve(&bytes, v.color);
        let info = VideoStreamInfo {
            width: v.width,
            height: v.height,
            frame_rate: core_frame_rate(v.frame_rate.num, v.frame_rate.den),
            vfr,
            color,
            codec: v.codec.clone(),
            pixel_format: v.pixel_format.clone(),
            has_alpha: v.has_alpha,
        };
        Ok(Box::new(FilmCraftVideoDecoder {
            source,
            info,
            color,
        }))
    }

    fn open_audio(&self, path: &Path) -> Result<Box<dyn AudioDecoder>> {
        self.open_audio_bytes("media", Self::load(path)?)
    }
    fn open_audio_bytes(&self, name: &str, bytes: Arc<[u8]>) -> Result<Box<dyn AudioDecoder>> {
        if crate::sequence::is_sequence(&bytes) {
            return Err(MediaError::NoStream("audio"));
        }
        if !indexed_container(&bytes) {
            let source = bounded_audio(bytes)?;
            let stream = source.info();
            let info = AudioStreamInfo {
                sample_rate: stream.rate,
                channels: u32::from(stream.channels),
                codec: "PCM (Symphonia)".into(),
            };
            let reader = animathio_audio::AudioSource::open_reader(&source)
                .map_err(|e| MediaError::Decode(e.to_string()))?;
            return Ok(Box::new(BoundedAudioDecoder {
                reader: std::sync::Mutex::new(reader),
                rate: stream.rate,
                channels: usize::from(stream.channels),
                info,
            }));
        }
        let source = open_source(name, bytes)?;
        let mi = source.info();
        let a = mi.audio().ok_or(MediaError::NoStream("audio"))?;
        let info = AudioStreamInfo {
            sample_rate: a.sample_rate,
            channels: a.channels,
            codec: a.codec.clone(),
        };
        Ok(Box::new(FilmCraftAudioDecoder { source, info }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mono 16-bit PCM WAV of `frames` silent samples at 8 kHz.
    fn wav(frames: u32) -> Vec<u8> {
        let data = frames * 2;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16_u32.to_le_bytes());
        out.extend_from_slice(&1_u16.to_le_bytes());
        out.extend_from_slice(&1_u16.to_le_bytes());
        out.extend_from_slice(&8000_u32.to_le_bytes());
        out.extend_from_slice(&16000_u32.to_le_bytes());
        out.extend_from_slice(&2_u16.to_le_bytes());
        out.extend_from_slice(&16_u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data.to_le_bytes());
        out.resize(out.len() + data as usize, 0);
        out
    }

    /// #413: an audio decoder shares the caller's encoded bytes instead of copying them.
    #[test]
    fn audio_decoders_share_the_encoded_bytes() {
        let bytes: Arc<[u8]> = wav(800).into();
        let backend = FilmCraftBackend::new();
        backend.probe_bytes("t", bytes.clone()).unwrap();
        assert_eq!(Arc::strong_count(&bytes), 1);
        let decoder = backend.open_audio_bytes("t", bytes.clone()).unwrap();
        assert!(Arc::strong_count(&bytes) > 1);
        drop(decoder);
        assert_eq!(Arc::strong_count(&bytes), 1);
    }

    fn atom(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(&u32::try_from(8 + body.len()).unwrap().to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn quicktime_sniffing_requires_valid_atom_structure() {
        let mvhd = atom(*b"mvhd", &[0_u8; 16]);
        let moov = atom(*b"moov", &mvhd);
        let mut mov = atom(*b"wide", &[]);
        mov.extend_from_slice(&atom(*b"mdat", &[1, 2, 3, 4]));
        mov.extend_from_slice(&moov);
        assert!(isobmff_container(&mov));
        assert!(isobmff_container(&moov));

        // Stray 4-byte match with invalid atom size falls through instead of routing as MOV.
        let mut bogus_size = Vec::from(&[0, 0, 0, 2]);
        bogus_size.extend_from_slice(b"moov00000000");
        assert!(!isobmff_container(&bogus_size));

        // `ftyp` needs a known video brand (major or compatible).
        let mut mp4 = atom(*b"ftyp", b"isom\0\0\x02\0isomiso2mp41");
        mp4.extend_from_slice(&atom(*b"mdat", &[]));
        assert!(isobmff_container(&mp4));
        assert!(isobmff_container(&atom(*b"ftyp", b"XXXX\0\0\0\0mp42")));
        assert!(!isobmff_container(&atom(*b"ftyp", b"heic\0\0\0\0mif1heic")));
        assert!(!isobmff_container(&atom(*b"ftyp", b"crx \0\0\0\0crx ")));
        assert!(!isobmff_container(&atom(*b"ftyp", b"isom")));

        // `free` header without structural `moov`/`ftyp` container falls through.
        let non_container = atom(*b"free", &[0_u8; 16]);
        assert!(!isobmff_container(&non_container));
    }

    #[test]
    fn probe_reports_the_unlisted_mp4_major_brand() {
        let bytes = atom(*b"ftyp", b"XXXX\0\0\0\0YYYY").into();
        let err = FilmCraftBackend::new()
            .probe_bytes("unlisted.mp4", bytes)
            .unwrap_err();
        assert!(
            matches!(&err, MediaError::Format(msg) if msg.contains("MP4/MOV video brand \"XXXX\"")),
            "{err}"
        );
    }
}
