//! MP4 export: H.264 video + AAC audio via the FilmCraft encoders.

use std::io::{Cursor, Read, Seek, Write};

use animathio_core::FrameRate;
use filmcraft_aac::{Encoder as AacEncoder, EncoderConfig as AacEncoderConfig};
use filmcraft_h264enc::{
    ColorConfig, Encoder as H264Encoder, EncoderConfig as H264EncoderConfig, Packet, PacketFormat,
    Preset, Profile, RateControl, YuvFrame,
};
use filmcraft_isobmff::{
    AvcConfig, Brand, Mp4Writer, SampleEntry, TrackConfig, WriteSample, WriterOptions,
};

use crate::{MediaError, Result};

/// Encoder quality target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Quality {
    /// Constant quality (roughly the QP of P frames, 0–51; lower is better).
    Crf(f32),
    /// Constant bitrate target in kbit/s.
    CbrKbps(u32),
}

/// Video encoder configuration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoConfig {
    /// Width in pixels (must be even for 4:2:0).
    pub width: u32,
    /// Height in pixels (must be even for 4:2:0).
    pub height: u32,
    /// Output frame rate (exact rational).
    pub frame_rate: FrameRate,
    /// Quality target.
    pub quality: Quality,
    /// Encoder worker threads (`0` = auto-detect available cores).
    pub threads: usize,
}

impl VideoConfig {
    /// A 1280×720, 30 fps, CRF 23 configuration (`threads: 0` = auto).
    #[must_use]
    pub fn new(width: u32, height: u32, frame_rate: FrameRate) -> Self {
        Self {
            width,
            height,
            frame_rate,
            quality: Quality::Crf(23.0),
            threads: 0,
        }
    }
}

/// AAC audio encoder configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioConfig {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Channel count (1–8).
    pub channels: usize,
    /// Target bitrate in bits per second.
    pub bitrate_bps: u32,
}

impl AudioConfig {
    /// 48 kHz stereo at 128 kbit/s.
    #[must_use]
    pub fn new(sample_rate: u32, channels: usize, bitrate_bps: u32) -> Self {
        Self {
            sample_rate,
            channels,
            bitrate_bps,
        }
    }
}

/// MP4 encoder configuration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EncoderConfig {
    /// Video settings.
    pub video: VideoConfig,
    /// Audio settings; `None` produces a video-only MP4.
    pub audio: Option<AudioConfig>,
    /// Whether to move the `moov` box to the front (`faststart`).
    pub faststart: bool,
}

impl EncoderConfig {
    /// A video-only configuration.
    #[must_use]
    pub fn video_only(video: VideoConfig) -> Self {
        Self {
            video,
            audio: None,
            faststart: true,
        }
    }

    /// A video + audio configuration.
    #[must_use]
    pub fn with_audio(video: VideoConfig, audio: AudioConfig) -> Self {
        Self {
            video,
            audio: Some(audio),
            faststart: true,
        }
    }
}

/// A streaming MP4 (H.264 + optional AAC) encoder writing to `W`: an in-memory buffer by
/// default, or a file ([`Mp4Encoder::with_writer`]) so the encoded media never has to fit in
/// memory. The output has no size limit of its own.
///
/// Frames are fed in presentation order — with the pipelined
/// [`encode_video_frame_owned`](Self::encode_video_frame_owned) or the inline
/// [`encode_video_frame`](Self::encode_video_frame); audio is fed as interleaved f32 PCM
/// with [`encode_audio`](Self::encode_audio). The video stream signals BT.709 colour
/// explicitly in its VUI.
pub struct Mp4Encoder<W: Write + Seek = Cursor<Vec<u8>>> {
    width: u32,
    height: u32,
    fps_den: u32,
    audio_channels: usize,
    faststart: bool,
    h264: H264Encoder,
    aac: Option<AacEncoder>,
    mux: Mp4Writer<W>,
    video_track: usize,
    audio_track: Option<usize>,
    frame_index: u64,
    audio_buf: Vec<f32>,
    /// One frame of RGBA→YUV conversion running ahead of the codec.
    convert: ConvertAhead,
}

impl Mp4Encoder {
    /// Create an encoder writing to memory.
    pub fn new(config: EncoderConfig) -> Result<Self> {
        Self::with_writer(config, Cursor::new(Vec::new()))
    }

    /// Flush encoders and finish the MP4, returning the file bytes.
    pub fn finish(self) -> Result<Vec<u8>> {
        Ok(self.finish_writer()?.into_inner())
    }
}

impl<W: Read + Write + Seek> Mp4Encoder<W> {
    /// Create an encoder writing to `writer`. `faststart` reads the media back to move it
    /// behind the index, so the writer must be readable too.
    #[allow(clippy::too_many_lines)]
    pub fn with_writer(config: EncoderConfig, writer: W) -> Result<Self> {
        let video = config.video;
        let audio_config = config.audio;
        crate::limits::frame_bytes(video.width, video.height)?;
        if video.threads > 64
            || matches!(video.quality, Quality::Crf(v) if !v.is_finite() || !(0.0..=51.0).contains(&v))
        {
            return Err(MediaError::Invalid("invalid encoder threads or CRF".into()));
        }
        if let Some(a) = audio_config {
            crate::limits::audio(a.sample_rate, a.channels, 0)?;
        }
        if video.width == 0 || video.height == 0 {
            return Err(MediaError::Invalid(
                "video dimensions must be positive".into(),
            ));
        }
        if !video.width.is_multiple_of(2) || !video.height.is_multiple_of(2) {
            return Err(MediaError::Invalid(
                "video dimensions must be even for 4:2:0".into(),
            ));
        }
        let fps_num = video.frame_rate.numerator();
        let fps_den = video.frame_rate.denominator();

        let mut h264_cfg = H264EncoderConfig::new(video.width, video.height, fps_num, fps_den);
        h264_cfg.profile = Profile::High;
        h264_cfg.preset = Preset::Balanced;
        h264_cfg.rate = match video.quality {
            Quality::Crf(crf) => RateControl::Crf(crf),
            Quality::CbrKbps(kbps) => RateControl::Cbr { kbps },
        };
        h264_cfg.keyint = fps_num.saturating_mul(2).max(1);
        h264_cfg.bframes = 2;
        h264_cfg.format = PacketFormat::LengthPrefixed;
        h264_cfg.threads = if video.threads == 0 {
            std::thread::available_parallelism().map_or(2, |n| n.get().clamp(1, 16))
        } else {
            video.threads
        };
        // Explicit BT.709, limited-range signalling (also the default, written here on purpose).
        h264_cfg.color = ColorConfig {
            primaries: 1,
            transfer: 1,
            matrix: 1,
            full_range: false,
        };
        let h264 = H264Encoder::new(h264_cfg).map_err(|e| MediaError::Decode(e.to_string()))?;

        let avc_cfg = AvcConfig::parse(&h264.avcc()).unwrap_or_else(|_| {
            let (sps, pps) = h264.sps_pps();
            AvcConfig::new(vec![sps], vec![pps], 4)
        });
        let video_entry = SampleEntry::avc(avc_cfg, video.width as u16, video.height as u16);

        let audio_channels = audio_config.map_or(0, |a| a.channels);
        let mut aac = None;
        let mut audio_entry = None;
        if let Some(audio) = audio_config {
            if audio.sample_rate == 0 || audio.channels == 0 || audio.channels > 8 {
                return Err(MediaError::Invalid("invalid audio configuration".into()));
            }
            let aac_encoder = AacEncoder::new(AacEncoderConfig::cbr(
                audio.sample_rate,
                audio.channels,
                audio.bitrate_bps,
            ))
            .map_err(|e| MediaError::Decode(e.to_string()))?;
            audio_entry = Some(SampleEntry::aac(
                aac_encoder.audio_specific_config(),
                audio.channels as u32,
                audio.sample_rate,
            ));
            aac = Some(aac_encoder);
        }

        let mut mux = Mp4Writer::new(writer, WriterOptions::new(Brand::Mp4)).map_err(mux_error)?;

        let mut video_track_cfg = TrackConfig::new(video_entry, fps_num);
        if h264.delay() > 0 {
            video_track_cfg.media_start = Some(i64::from(fps_den));
        }
        let video_track = mux.add_track(video_track_cfg).map_err(mux_error)?;

        let mut audio_track = None;
        if let (Some(entry), Some(aac_encoder)) = (audio_entry, aac.as_ref()) {
            let sample_rate = audio_config.map_or(0, |a| a.sample_rate);
            let mut audio_track_cfg = TrackConfig::new(entry, sample_rate);
            audio_track_cfg.media_start = Some(i64::from(aac_encoder.priming_samples()));
            audio_track = Some(mux.add_track(audio_track_cfg).map_err(mux_error)?);
        }

        Ok(Self {
            width: video.width,
            height: video.height,
            fps_den,
            audio_channels,
            faststart: config.faststart,
            h264,
            aac,
            mux,
            video_track,
            audio_track,
            frame_index: 0,
            audio_buf: Vec::new(),
            convert: ConvertAhead::new(),
        })
    }

    /// Encode one RGBA8 frame in presentation order, converting inline on the calling
    /// thread.
    ///
    /// This is the ≤2.12.0 interleaving — frame k's video sample reaches the muxer before
    /// audio k, with no conversion overlap — so it is the reference order for the export
    /// byte-identity tests. Export paths use
    /// [`encode_video_frame_owned`](Self::encode_video_frame_owned) instead, whose one-frame
    /// conversion shift changes only the MP4 mdat interleaving (see [`ConvertAhead`]).
    pub fn encode_video_frame(&mut self, rgba: &[u8]) -> Result<()> {
        let _timer = animathio_core::timing::Timer::new("encode-video");
        let expected = crate::limits::frame_bytes(self.width, self.height)?;
        if self.frame_index >= crate::limits::MAX_FRAMES {
            return Err(crate::limits::invalid());
        }
        if rgba.len() != expected {
            return Err(MediaError::Invalid(format!(
                "frame buffer is {len} bytes, expected {expected}",
                len = rgba.len()
            )));
        }
        let (y, u, v) = rgba_to_yuv420(rgba, self.width, self.height);
        self.encode_yuv_planes(&YuvPlanes { y, u, v })
    }

    /// Encode one RGBA8 frame given as owned bytes, so the conversion thread can take
    /// the buffer instead of copying it. This is the pipelined export path; see
    /// [`ConvertAhead`] for its muxing-order effect on MP4.
    pub fn encode_video_frame_owned(&mut self, rgba: Vec<u8>) -> Result<()> {
        let _timer = animathio_core::timing::Timer::new("encode-video");

        let expected = crate::limits::frame_bytes(self.width, self.height)?;
        if self.frame_index >= crate::limits::MAX_FRAMES {
            return Err(crate::limits::invalid());
        }
        if rgba.len() != expected {
            return Err(MediaError::Invalid(format!(
                "frame buffer is {len} bytes, expected {expected}",
                len = rgba.len()
            )));
        }
        // Hand this frame to the converter before encoding the previous one, so the
        // conversion overlaps the encoder's threaded work instead of serializing with it.
        let previous = self.convert.submit(rgba, self.width, self.height)?;
        if let Some(planes) = previous {
            self.encode_yuv_planes(&planes)?;
        }
        Ok(())
    }

    /// Encode one already converted frame: H.264 in presentation order, then the muxer.
    fn encode_yuv_planes(&mut self, planes: &YuvPlanes) -> Result<()> {
        let _h264 = animathio_core::timing::Timer::new("encode-h264");
        let yuv = YuvFrame {
            y: &planes.y,
            u: &planes.u,
            v: &planes.v,
            y_stride: self.width as usize,
            uv_stride: (self.width / 2) as usize,
        };
        let frame_index = i64::try_from(self.frame_index)
            .map_err(|_| MediaError::Invalid("frame count overflow".into()))?;
        let pts = frame_index
            .checked_mul(i64::from(self.fps_den))
            .ok_or_else(crate::limits::invalid)?;
        let packets = self
            .h264
            .encode(&yuv, pts)
            .map_err(|e| MediaError::Decode(e.to_string()))?;
        for packet in packets {
            self.write_video_packet(&packet)?;
        }
        self.frame_index += 1;
        Ok(())
    }

    /// Feed interleaved f32 PCM samples (a whole number of frames).
    pub fn encode_audio(&mut self, interleaved: &[f32]) -> Result<()> {
        let _timer = animathio_core::timing::Timer::new("encode-audio");

        if self.audio_track.is_none() {
            return Err(MediaError::NoStream("audio"));
        }
        let channels = self.audio_channels;
        if !interleaved.len().is_multiple_of(channels) {
            return Err(MediaError::Invalid(
                "audio sample count is not a whole number of frames".into(),
            ));
        }
        if interleaved.len() > crate::limits::MAX_AUDIO_SAMPLES
            || interleaved.iter().any(|s| !s.is_finite())
        {
            return Err(crate::limits::invalid());
        }
        let frame_len = channels * filmcraft_aac::FRAME_LEN;
        let mut remaining = interleaved;
        if !self.audio_buf.is_empty() {
            let needed = (frame_len - self.audio_buf.len()).min(remaining.len());
            self.audio_buf.extend_from_slice(&remaining[..needed]);
            remaining = &remaining[needed..];
            if self.audio_buf.len() == frame_len {
                let chunk = std::mem::take(&mut self.audio_buf);
                self.encode_audio_frame(&chunk, channels)?;
            }
        }
        let mut chunks = remaining.chunks_exact(frame_len);
        for chunk in &mut chunks {
            self.encode_audio_frame(chunk, channels)?;
        }
        self.audio_buf.extend_from_slice(chunks.remainder());
        Ok(())
    }

    /// Flush encoders and finish the MP4, returning the writer.
    pub fn finish_writer(mut self) -> Result<W> {
        let _timer = animathio_core::timing::Timer::new("encode-flush-mux");
        // Encode the last submitted frame, whose conversion may still be running.
        while let Some(planes) = self.convert.take()? {
            self.encode_yuv_planes(&planes)?;
        }
        if self.audio_track.is_some() {
            let channels = self.audio_channels;
            let frame_len = channels * filmcraft_aac::FRAME_LEN;
            if !self.audio_buf.is_empty() {
                self.audio_buf.resize(frame_len, 0.0);
                let chunk = std::mem::take(&mut self.audio_buf);
                self.encode_audio_frame(&chunk, channels)?;
            }
            if let Some(aac) = self.aac.as_mut() {
                for au in aac.flush() {
                    self.write_audio_access_unit(&au)?;
                }
            }
        }
        let packets = self.h264.flush();
        for packet in &packets {
            self.write_video_packet(packet)?;
        }
        if self.faststart {
            self.mux.finish_faststart()
        } else {
            self.mux.finish()
        }
        .map_err(mux_error)
    }

    fn encode_audio_frame(&mut self, chunk: &[f32], channels: usize) -> Result<()> {
        let planar: Vec<Vec<f32>> = (0..channels)
            .map(|c| chunk.iter().skip(c).step_by(channels).copied().collect())
            .collect();
        let slices: Vec<&[f32]> = planar.iter().map(Vec::as_slice).collect();
        let access_units = self
            .aac
            .as_mut()
            .ok_or(MediaError::NoStream("audio"))?
            .encode(&slices);
        for au in access_units {
            self.write_audio_access_unit(&au)?;
        }
        Ok(())
    }

    fn write_video_packet(&mut self, packet: &Packet) -> Result<()> {
        self.mux
            .write_sample(
                self.video_track,
                WriteSample {
                    data: &packet.data,
                    duration: self.fps_den,
                    composition_offset: (packet.pts - packet.dts) as i32,
                    is_sync: packet.keyframe,
                },
            )
            .map_err(mux_error)
    }

    fn write_audio_access_unit(&mut self, au: &[u8]) -> Result<()> {
        let Some(track) = self.audio_track else {
            return Ok(());
        };
        self.mux
            .write_sample(
                track,
                WriteSample {
                    data: au,
                    duration: filmcraft_aac::FRAME_LEN as u32,
                    composition_offset: 0,
                    is_sync: true,
                },
            )
            .map_err(mux_error)
    }
}

/// A muxer failure; writing the file (a full disk) stays recognisable as an I/O error.
fn mux_error(error: filmcraft_isobmff::Error) -> MediaError {
    match error {
        filmcraft_isobmff::Error::Io(error) => MediaError::Io(error.to_string()),
        other => MediaError::Format(format!("MP4 muxer: {other}")),
    }
}

/// The planar 4:2:0 output of one RGBA→YUV conversion.
pub(crate) struct YuvPlanes {
    pub(crate) y: Vec<u8>,
    pub(crate) u: Vec<u8>,
    pub(crate) v: Vec<u8>,
}

/// RGBA→YUV conversions running one frame ahead of the codec on their own threads, so a
/// conversion overlaps the codec's threaded work instead of serializing with it on the
/// encoder thread. One pending conversion at a time keeps frames converting and encoding
/// in submission order, so the codec's input is exactly what an inline conversion fed it.
///
/// The one-frame shift also changes the order the MP4 muxer receives its samples in: with
/// [`Mp4Encoder::encode_video_frame_owned`], frame k's video packet is emitted on the call
/// for frame k+1 (the last one in `finish`), so `mdat` now interleaves `A1 V1 A2 V2 …`
/// where ≤2.12.0 wrote `V1 A1 V2 A2 …`. Per-track sample order, pts and codec inputs are
/// unchanged, so MP4 output stays decode-identical and deterministic even though its
/// container bytes (mdat layout, stco chunk table) differ. The WebM muxer merges its
/// queued packets by pts before writing, so WebM output stays byte-identical.
pub(crate) struct ConvertAhead {
    pending: Option<std::thread::JoinHandle<Result<YuvPlanes>>>,
}

impl ConvertAhead {
    pub(crate) const fn new() -> Self {
        Self { pending: None }
    }

    /// Queue `rgba` for conversion, returning the planes of the frame queued one call
    /// earlier. That blocks only when the codec has caught up with the converter. The
    /// owned buffer moves to the converter thread instead of being copied again.
    pub(crate) fn submit(
        &mut self,
        rgba: Vec<u8>,
        width: u32,
        height: u32,
    ) -> Result<Option<YuvPlanes>> {
        let previous = self.take()?;
        let handle = std::thread::Builder::new()
            .name("animathio-yuv".into())
            .spawn(move || {
                let _convert = animathio_core::timing::Timer::new("encode-rgba-to-yuv");
                let (y, u, v) = rgba_to_yuv420(&rgba, width, height);
                Ok(YuvPlanes { y, u, v })
            })
            .map_err(|error| MediaError::Io(format!("spawn color converter: {error}")))?;
        self.pending = Some(handle);
        Ok(previous)
    }

    /// The planes of the oldest conversion still pending, if any.
    pub(crate) fn take(&mut self) -> Result<Option<YuvPlanes>> {
        let Some(handle) = self.pending.take() else {
            return Ok(None);
        };
        match handle.join() {
            Ok(planes) => planes.map(Some),
            Err(_) => Err(MediaError::Io("color converter thread panicked".into())),
        }
    }
}

/// `i / 255` for every byte value; the same `f64` the per-pixel division produced.
const UNIT_LUT: [f64; 256] = {
    let mut table = [0.0; 256];
    let mut value = 0;
    while value < 256 {
        table[value] = value as f64 / 255.0;
        value += 1;
    }
    table
};

/// Convert straight-alpha RGBA8 to planar 4:2:0 YUV with BT.709 limited-range coefficients and
/// 2×2 chroma averaging. Output is independent of the worker count:
/// each band of two luma rows is converted by exactly the same arithmetic.
pub(crate) fn rgba_to_yuv420(rgba: &[u8], width: u32, height: u32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w / 2, h / 2);
    let mut y = vec![0u8; w * h];
    let mut u = vec![0u8; cw * ch];
    let mut v = vec![0u8; cw * ch];
    rgba_to_yuv420_into(rgba, width, height, &mut y, &mut u, &mut v);
    (y, u, v)
}

/// Convert straight-alpha RGBA8 into caller-provided 4:2:0 YUV plane buffers on a single
/// thread (no worker spawns, for callers already parallelizing across frames/GOPs).
pub(crate) fn rgba_to_yuv420_single_into(
    rgba: &[u8],
    width: u32,
    height: u32,
    y: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
) {
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w / 2, h / 2);
    if cw == 0 || ch == 0 {
        return;
    }
    debug_assert_eq!(rgba.len(), w * h * 4);
    debug_assert_eq!(y.len(), w * h);
    debug_assert_eq!(u.len(), cw * ch);
    debug_assert_eq!(v.len(), cw * ch);
    yuv_band(rgba, w, y, u, v);
}

/// Convert straight-alpha RGBA8 into caller-provided 4:2:0 YUV plane buffers.
pub(crate) fn rgba_to_yuv420_into(
    rgba: &[u8],
    width: u32,
    height: u32,
    y: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
) {
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w / 2, h / 2);
    if cw == 0 || ch == 0 {
        return;
    }
    debug_assert_eq!(rgba.len(), w * h * 4);
    debug_assert_eq!(y.len(), w * h);
    debug_assert_eq!(u.len(), cw * ch);
    debug_assert_eq!(v.len(), cw * ch);
    // Small frames are not worth the thread spawn.
    let workers = if w * h >= 640 * 360 {
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .clamp(1, 8)
    } else {
        1
    };
    let bands = ch.div_ceil(workers).max(1);
    std::thread::scope(|scope| {
        let mut y_rest = y;
        let mut u_rest = u;
        let mut v_rest = v;
        let mut first = 0;
        while first < ch {
            let rows = bands.min(ch - first);
            let (yb, yr) = y_rest.split_at_mut(rows * 2 * w);
            let (ub, ur) = u_rest.split_at_mut(rows * cw);
            let (vb, vr) = v_rest.split_at_mut(rows * cw);
            (y_rest, u_rest, v_rest) = (yr, ur, vr);
            let src = &rgba[first * 2 * w * 4..(first + rows) * 2 * w * 4];
            if first + rows == ch {
                yuv_band(src, w, yb, ub, vb);
            } else {
                scope.spawn(move || yuv_band(src, w, yb, ub, vb));
            }
            first += rows;
        }
    });
}

/// Convert a horizontal band of whole pairs of luma rows (`src` holds `2 * chroma_rows` rows of
/// RGBA) in a single pass.
fn yuv_band(src: &[u8], w: usize, y: &mut [u8], u: &mut [u8], v: &mut [u8]) {
    let cw = w / 2;
    let lut = &UNIT_LUT;
    let luma = |r: f64, g: f64, b: f64| -> u8 {
        let yv = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        crate::color::round_u8(16.0 + 219.0 * yv)
    };
    let row_bytes = w * 4;
    for (((src_pair, y_pair), u_row), v_row) in src
        .chunks_exact(row_bytes * 2)
        .zip(y.chunks_exact_mut(w * 2))
        .zip(u.chunks_exact_mut(cw))
        .zip(v.chunks_exact_mut(cw))
    {
        let (src0, src1) = src_pair.split_at(row_bytes);
        let (y0, y1) = y_pair.split_at_mut(w);
        for ((((s0, s1), ys0), ys1), (us, vs)) in src0
            .as_chunks::<8>()
            .0
            .iter()
            .zip(src1.as_chunks::<8>().0)
            .zip(y0.as_chunks_mut::<2>().0)
            .zip(y1.as_chunks_mut::<2>().0)
            .zip(u_row.iter_mut().zip(v_row.iter_mut()))
        {
            let (r00, g00, b00) = (
                lut[usize::from(s0[0])],
                lut[usize::from(s0[1])],
                lut[usize::from(s0[2])],
            );
            let (r01, g01, b01) = (
                lut[usize::from(s0[4])],
                lut[usize::from(s0[5])],
                lut[usize::from(s0[6])],
            );
            let (r10, g10, b10) = (
                lut[usize::from(s1[0])],
                lut[usize::from(s1[1])],
                lut[usize::from(s1[2])],
            );
            let (r11, g11, b11) = (
                lut[usize::from(s1[4])],
                lut[usize::from(s1[5])],
                lut[usize::from(s1[6])],
            );

            ys0[0] = luma(r00, g00, b00);
            ys0[1] = luma(r01, g01, b01);
            ys1[0] = luma(r10, g10, b10);
            ys1[1] = luma(r11, g11, b11);

            let rf = (r00 + r01 + r10 + r11) / 4.0;
            let gf = (g00 + g01 + g10 + g11) / 4.0;
            let bf = (b00 + b01 + b10 + b11) / 4.0;
            let yv = 0.2126 * rf + 0.7152 * gf + 0.0722 * bf;
            let cb = (bf - yv) / 1.8556;
            let cr = (rf - yv) / 1.5748;
            *us = crate::color::round_u8(128.0 + 224.0 * cb);
            *vs = crate::color::round_u8(128.0 + 224.0 * cr);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_yuv420(rgba: &[u8], width: u32, height: u32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let (w, h) = (width as usize, height as usize);
        let mut y = vec![0u8; w * h];
        let cw = w / 2;
        let ch = h / 2;
        let mut u = vec![0u8; cw * ch];
        let mut v = vec![0u8; cw * ch];

        for row in 0..h {
            for col in 0..w {
                let (rf, gf, bf) = rgb_at(rgba, w, row, col);
                let yv = 0.2126 * rf + 0.7152 * gf + 0.0722 * bf;
                y[row * w + col] = (16.0 + 219.0 * yv).round().clamp(0.0, 255.0) as u8;
            }
        }

        for row in (0..ch).map(|r| r * 2) {
            for col in (0..cw).map(|c| c * 2) {
                let (mut rf, mut gf, mut bf) = (0.0, 0.0, 0.0);
                for dy in 0..2 {
                    for dx in 0..2 {
                        let (r, g, b) = rgb_at(rgba, w, row + dy, col + dx);
                        rf += r;
                        gf += g;
                        bf += b;
                    }
                }
                rf /= 4.0;
                gf /= 4.0;
                bf /= 4.0;
                let yv = 0.2126 * rf + 0.7152 * gf + 0.0722 * bf;
                let cb = (bf - yv) / 1.8556;
                let cr = (rf - yv) / 1.5748;
                let idx = (row / 2) * cw + col / 2;
                u[idx] = (128.0 + 224.0 * cb).round().clamp(0.0, 255.0) as u8;
                v[idx] = (128.0 + 224.0 * cr).round().clamp(0.0, 255.0) as u8;
            }
        }

        (y, u, v)
    }

    fn rgb_at(rgba: &[u8], w: usize, row: usize, col: usize) -> (f64, f64, f64) {
        let p = &rgba[(row * w + col) * 4..(row * w + col) * 4 + 3];
        (
            f64::from(p[0]) / 255.0,
            f64::from(p[1]) / 255.0,
            f64::from(p[2]) / 255.0,
        )
    }

    fn noisy_frame(seed: u32, pixels: usize) -> Vec<u8> {
        let mut seed = seed;
        (0..pixels * 4)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn convert_ahead_planes_match_inline_conversion_in_order() {
        let (w, h) = (64u32, 36u32);
        let frames: Vec<Vec<u8>> = (0..4)
            .map(|seed| noisy_frame(seed + 1, (w * h) as usize))
            .collect();
        let mut pipe = ConvertAhead::new();
        assert!(pipe.submit(frames[0].clone(), w, h).unwrap().is_none());
        for index in 1..frames.len() {
            let planes = pipe
                .submit(frames[index].clone(), w, h)
                .unwrap()
                .expect("previous planes");
            assert_eq!(
                (planes.y, planes.u, planes.v),
                rgba_to_yuv420(&frames[index - 1], w, h)
            );
        }
        let last = pipe.take().unwrap().expect("last planes");
        assert_eq!((last.y, last.u, last.v), rgba_to_yuv420(&frames[3], w, h));
        assert!(pipe.take().unwrap().is_none());
    }

    #[test]
    fn pipelined_frames_encode_in_submission_order_and_deterministically() {
        let rate = FrameRate::new(30, 1).expect("30 fps is valid");
        let encode = |first: &[u8], second: &[u8]| -> Vec<u8> {
            let mut encoder =
                Mp4Encoder::new(EncoderConfig::video_only(VideoConfig::new(32, 32, rate)))
                    .expect("encoder");
            encoder
                .encode_video_frame_owned(first.to_vec())
                .expect("first frame");
            encoder
                .encode_video_frame_owned(second.to_vec())
                .expect("second frame");
            encoder.finish().expect("finish")
        };
        let dark = [10u8, 12, 16, 255].repeat(32 * 32);
        let bright = [230u8, 232, 236, 255].repeat(32 * 32);
        let dark_first = encode(&dark, &bright);
        let bright_first = encode(&bright, &dark);
        assert_ne!(dark_first, bright_first, "frame order must reach the codec");
        assert_eq!(
            dark_first,
            encode(&dark, &bright),
            "encoding is deterministic"
        );
    }

    #[test]
    fn banded_table_conversion_matches_the_per_pixel_reference() {
        // Large enough to take the threaded path, with an odd band split.
        for (w, h) in [(646u32, 362u32), (64, 36)] {
            let mut seed = 7_u32;
            let rgba: Vec<u8> = (0..w * h * 4)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 24) as u8
                })
                .collect();
            assert_eq!(
                rgba_to_yuv420(&rgba, w, h),
                reference_yuv420(&rgba, w, h),
                "{w}x{h}"
            );
            let (wu, hu) = (w as usize, h as usize);
            let (mut y, mut u, mut v) = (
                vec![0u8; wu * hu],
                vec![0u8; (wu / 2) * (hu / 2)],
                vec![0u8; (wu / 2) * (hu / 2)],
            );
            rgba_to_yuv420_single_into(&rgba, w, h, &mut y, &mut u, &mut v);
            assert_eq!((y, u, v), reference_yuv420(&rgba, w, h), "single {w}x{h}");
        }
    }

    /// A writer that keeps nothing: only its position and length are real.
    #[derive(Default)]
    struct NullFile {
        pos: u64,
        len: u64,
    }
    impl Write for NullFile {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.pos += buf.len() as u64;
            self.len = self.len.max(self.pos);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Read for NullFile {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = usize::try_from(self.len - self.pos)
                .unwrap_or(usize::MAX)
                .min(buf.len());
            self.pos += n as u64;
            Ok(n)
        }
    }
    impl Seek for NullFile {
        fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
            self.pos = match to {
                std::io::SeekFrom::Start(n) => n,
                std::io::SeekFrom::End(n) => self.len.checked_add_signed(n).unwrap(),
                std::io::SeekFrom::Current(n) => self.pos.checked_add_signed(n).unwrap(),
            };
            Ok(self.pos)
        }
    }

    /// The input limit (256 MiB per imported file) is not an output limit.
    #[test]
    fn mp4_output_may_exceed_the_input_limit() {
        let rate = FrameRate::new(30, 1).expect("30 fps is valid");
        let config = EncoderConfig::with_audio(
            VideoConfig::new(32, 32, rate),
            AudioConfig::new(48_000, 2, 128_000),
        );
        let mut encoder = Mp4Encoder::with_writer(config, NullFile::default()).expect("encoder");
        let packet = vec![0; 1 << 20];
        for _ in 0..300 {
            encoder.write_audio_access_unit(&packet).expect("packet");
        }
        let file = encoder.finish_writer().expect("finish");
        assert!(file.len > crate::limits::MAX_INPUT_BYTES as u64);
    }

    #[test]
    fn video_config_defaults_to_auto_threads_and_validates_thread_limit() {
        let rate = FrameRate::new(30, 1).expect("30 fps is valid");
        let mut cfg = VideoConfig::new(32, 32, rate);
        assert_eq!(cfg.threads, 0);

        cfg.threads = 4;
        assert!(Mp4Encoder::new(EncoderConfig::video_only(cfg)).is_ok());

        cfg.threads = 65;
        assert!(Mp4Encoder::new(EncoderConfig::video_only(cfg)).is_err());
    }
}
