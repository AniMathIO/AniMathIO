//! Offline frame-stepped export (H.264/AAC MP4 or VP9/Opus `WebM`) using the preview renderer and
//! audio mixer.
use animathio_core::AssetMap;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};

use animathio_audio::{AudioPool, Mixer, SymphoniaSource};
use animathio_core::{
    ClipKind, FrameRate, Project, Rounding, Scene, TICKS_PER_SECOND, Time, TimeRange, evaluate,
};
use animathio_media::{
    AudioConfig, EncoderConfig, FilmCraftBackend, MediaBackend, MediaError, Mp4Encoder, Quality,
    VideoConfig, Vp9GopEncoder, WebmEncoder,
};
use animathio_render::{Frame, RenderCtx, render_strict};
use serde::{Deserialize, Serialize};

mod audio_source;
mod chapters;
mod output;
mod plugin_check;

pub use chapters::{ChapterError, MAX_CHAPTERS, embed_chapters};

pub use output::AtomicOutput;

/// Output container and codecs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    /// MP4 with H.264 video and AAC audio (the default). Can embed chapters.
    #[default]
    Mp4,
    /// `WebM` with VP9 video and Opus audio. No chapters.
    Webm,
}

impl Format {
    /// Every format, in selector order.
    pub const ALL: [Self; 2] = [Self::Mp4, Self::Webm];

    /// Stable lowercase name used in JSON, the CLI and MCP (`mp4`, `webm`); also the file extension.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Webm => "webm",
        }
    }

    /// File extension without the dot.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        self.name()
    }

    /// Human-readable choice for selectors.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Mp4 => "MP4 (H.264 + AAC)",
            Self::Webm => "WebM (VP9 + Opus)",
        }
    }

    /// Whether timeline markers can be embedded as chapters in this container.
    #[must_use]
    pub const fn supports_chapters(self) -> bool {
        matches!(self, Self::Mp4)
    }

    /// The format a file name asks for, from its extension (`.mp4`, `.webm`, any case).
    #[must_use]
    pub fn for_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?;
        Self::ALL
            .into_iter()
            .find(|format| format.extension().eq_ignore_ascii_case(extension))
    }

    /// Resolve an optional explicit choice against the output path: an explicit format wins and
    /// must agree with a `.mp4`/`.webm` extension, otherwise the extension picks the format and
    /// MP4 is the default.
    pub fn resolve(explicit: Option<Self>, path: &Path) -> Result<Self, Error> {
        match explicit {
            Some(format) => {
                format.check_path(path)?;
                Ok(format)
            }
            None => Ok(Self::for_path(path).unwrap_or_default()),
        }
    }

    /// Fail when `path` ends in the extension of the other format.
    pub fn check_path(self, path: &Path) -> Result<(), Error> {
        match Self::for_path(path) {
            Some(other) if other != self => Err(Error::Invalid(format!(
                "the output file ends in .{} but the export format is {}; use a .{} file name or choose {}",
                other.extension(),
                self.name(),
                self.extension(),
                other.name(),
            ))),
            _ => Ok(()),
        }
    }
}

impl std::fmt::Display for Format {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for Format {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Error> {
        Self::ALL
            .into_iter()
            .find(|format| format.name().eq_ignore_ascii_case(value.trim()))
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "unknown export format '{value}'; supported formats are mp4 and webm"
                ))
            })
    }
}

/// Where an offline export writes its video file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination {
    /// Final output path; missing parent directories are created.
    pub path: PathBuf,
    /// Replace an existing file instead of failing with [`Error::AlreadyExists`].
    pub overwrite: bool,
}
impl Destination {
    /// Destination that refuses to replace an existing file.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            overwrite: false,
        }
    }

    /// Same destination, replacing an existing file.
    #[must_use]
    pub fn overwriting(mut self) -> Self {
        self.overwrite = true;
        self
    }
}

/// Offline export failure.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Invalid range or settings.
    #[error("invalid export: {0}")]
    Invalid(String),
    /// The output exists and overwriting was not requested.
    #[error("output already exists (pass --overwrite to replace it): {0}")]
    AlreadyExists(PathBuf),
    /// The output file could not be created or written.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The progress callback requested cancellation.
    #[error("export cancelled")]
    Cancelled,
    /// Rendering failed.
    #[error(transparent)]
    Render(#[from] animathio_render::Error),
    /// Decoding or encoding failed.
    #[error(transparent)]
    Media(#[from] animathio_media::MediaError),
    /// Audio preparation or mixing failed.
    #[error(transparent)]
    Audio(#[from] animathio_audio::Error),
    /// Timeline arithmetic failed.
    #[error(transparent)]
    Model(#[from] animathio_core::Error),
    /// A plugin clip in the export range is missing or failed to render.
    #[error("clip {clip} (plugin '{plugin}') cannot be exported: {message}")]
    Plugin {
        /// Clip whose plugin could not run.
        clip: u64,
        /// Plugin id the clip refers to.
        plugin: String,
        /// Why it could not be resolved.
        message: String,
    },
    /// A clip in the export range has nothing to show but a placeholder.
    #[error("clip {clip} cannot be exported: {message}")]
    Clip {
        /// The clip.
        clip: u64,
        /// Why it cannot be rendered.
        message: String,
    },
    /// An audio file used in the project cannot be decoded.
    #[error("the audio of \"{name}\" cannot be exported: {message}")]
    AudioAsset {
        /// File name of the asset.
        name: String,
        /// Why it cannot be decoded.
        message: String,
    },
    /// The finished MP4 could not take the chapter list.
    #[error("cannot embed chapters: {0}")]
    Chapters(#[from] ChapterError),
}

/// Serializable output choices. Resolution comes from the project.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// Override the project frame rate, including rational NTSC rates.
    pub frame_rate: Option<FrameRate>,
    /// Constant quality, 0..=51 (lower is better). The same scale for both formats.
    pub crf: f32,
    /// Embed the timeline markers inside the exported range as a Nero `chpl` chapter list
    /// (at most [`MAX_CHAPTERS`]). Nothing is written when no marker is in range. MP4 only:
    /// `WebM` output carries no chapters and ignores this.
    #[serde(default = "default_embed_chapters")]
    pub embed_chapters: bool,
    /// Output container and codecs.
    #[serde(default)]
    pub format: Format,
}

fn default_embed_chapters() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            frame_rate: None,
            crf: 23.0,
            embed_chapters: true,
            format: Format::Mp4,
        }
    }
}

/// Frame progress, called before encoding and after every completed frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    /// Fully encoded video frames.
    pub completed: u64,
    /// Total video frames in the requested half-open range.
    pub total: u64,
}

/// Engine resources for one offline job. Construct and use on the export worker.
pub struct Exporter {
    ctx: RenderCtx,
    mixer: Mixer,
}
impl Exporter {
    /// Prepare video/image resources and native audio outside playback.
    pub fn new(project: &Project, assets: &AssetMap) -> Result<Self, Error> {
        // The caller's shared bytes, used by both the audio decoders and the render
        // context: cloning the map clones `Arc`s, so the export copies no asset (a PNG
        // sequence can reach the container cap) and shares it with preview and the project.
        let shared = assets.clone();
        let mut pool = AudioPool::default();
        let backend = FilmCraftBackend::new();
        let ids: BTreeSet<_> = project
            .tracks()
            .iter()
            .flat_map(|t| t.clips().values())
            .filter_map(|c| {
                if let ClipKind::Audio(id) = &c.kind {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        for id in ids {
            let bytes = shared
                .get(id)
                .ok_or_else(|| Error::Invalid(format!("missing audio asset {id:?}")))?;
            if !bytes.has_id(id) {
                return Err(Error::Invalid("asset hash mismatch".into()));
            }
            let bytes = Arc::clone(
                bytes
                    .in_memory()
                    .ok_or_else(|| Error::Invalid(format!("asset {id:?} is not audio")))?,
            );
            // The media backend's limits also guard its video demuxers. What it refuses is
            // opened with the streaming decoder the editor plays audio with, so whatever
            // plays also exports.
            if let Ok(source) = backend_audio(&backend, bytes.clone()) {
                pool.insert(id.clone(), &source)?;
            } else {
                let source =
                    SymphoniaSource::from_bytes(bytes).map_err(|error| Error::AudioAsset {
                        name: asset_name(project, id),
                        message: error.to_string(),
                    })?;
                pool.insert(id.clone(), &source)?;
            }
        }
        Ok(Self {
            ctx: RenderCtx::from_assets(shared)?,
            mixer: pool.prepare(48_000, 2)?,
        })
    }

    /// Install the plugin runner for clip effects (see
    /// `PluginHost::effect_processor`). Exporting a project whose clips have effects
    /// fails without one.
    pub fn set_effect_processor(
        &mut self,
        processor: impl animathio_core::EffectProcessor + 'static,
    ) {
        self.ctx.set_effect_processor(processor);
    }

    /// Install the plugin runner for clip and track audio effects (see
    /// `PluginHost::audio_effect_processor`). Exporting a project that has active audio effects
    /// fails without one.
    pub fn set_audio_effect_processor(
        &mut self,
        processor: impl animathio_core::AudioEffectProcessor + 'static,
    ) {
        self.mixer = self
            .mixer
            .clone()
            .with_effect_processor(Arc::new(processor));
    }

    /// Render exactly the frame used as encoder input. Uses the same evaluation and renderer as preview.
    pub fn render_frame(
        &mut self,
        project: &Project,
        time: Time,
        resolve: &mut impl FnMut(Scene) -> Scene,
    ) -> Result<Frame, Error> {
        let scene = evaluate(project, time);
        let pending = plugin_check::pending_plugins(&scene);
        let resolve_timer = animathio_core::timing::Timer::new("resolve-plugins");
        let scene = resolve(scene);
        drop(resolve_timer);
        plugin_check::check_resolved(&pending, &scene)?;
        render_strict(&scene, &mut self.ctx, resolution(project)).map_err(|error| match &error {
            animathio_render::Error::VideoFrame { asset, time, .. } => {
                let clip = scene.clips.iter().find(|clip| {
                    clip.kind == ClipKind::Video(asset.clone())
                        && (clip.source_time == *time || clip.source_taps.contains(time))
                });
                match clip {
                    Some(clip) => Error::Clip {
                        clip: clip.id.0,
                        message: format!("\"{}\": {error}", asset_name(project, asset)),
                    },
                    None => error.into(),
                }
            }
            _ => error.into(),
        })
    }

    /// Render, mix and encode offline. Returning `false` from `progress` cancels the job.
    /// The final partial video frame is included; audio ends at the exact requested end.
    ///
    /// The whole file is returned in memory; [`Exporter::export_to_file`] streams it to disk.
    pub fn export(
        &mut self,
        project: &Project,
        range: TimeRange,
        settings: Settings,
        progress: impl FnMut(Progress) -> bool,
        resolve: impl FnMut(Scene) -> Scene,
    ) -> Result<Vec<u8>, Error> {
        let output = Cursor::new(Vec::new());
        Ok(self
            .export_into(project, range, settings, output, progress, resolve)?
            .into_inner())
    }

    /// [`Exporter::export`] into `output`, which is written as the frames are encoded, so
    /// the size of the video is bounded by the output and not by memory.
    fn export_into<W: Read + Write + Seek + Send>(
        &mut self,
        project: &Project,
        range: TimeRange,
        settings: Settings,
        output: W,
        mut progress: impl FnMut(Progress) -> bool,
        mut resolve: impl FnMut(Scene) -> Scene,
    ) -> Result<W, Error> {
        project.validate()?;
        let rate = settings.frame_rate.unwrap_or(project.frame_rate());
        let total = frame_count(project, range, rate)?;
        let (width, height) = resolution(project);
        let mut video = VideoConfig::new(width, height, rate);
        video.quality = Quality::Crf(settings.crf);
        if !progress(Progress {
            completed: 0,
            total,
        }) {
            return Err(Error::Cancelled);
        }
        if settings.format == Format::Webm {
            let gop_len = u64::from(WebmEncoder::keyframe_interval_for(rate));
            let num_gops = total.div_ceil(gop_len);
            let workers = webm_gop_workers(num_gops, width, height);
            if workers > 1 && !has_video_clips_in_range(project, range) {
                return self.export_webm_parallel(
                    project,
                    range,
                    rate,
                    video,
                    output,
                    total,
                    gop_len,
                    num_gops,
                    workers,
                    &mut progress,
                    &mut resolve,
                );
            }
        }
        let mut encoder = FormatEncoder::new(settings.format, video, output)?;
        let aborted = AtomicBool::new(false);
        // One queued frame bounds memory while rendering overlaps encoding. The
        // worker receives owned buffers, preserving frame/audio order without copies.
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<(Frame, Vec<f32>)>(1);
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let aborted = &aborted;
            let worker = scope.spawn(move || -> Result<W, Error> {
                for (frame, pcm) in rx {
                    // The owned entry converts frame k one call ahead of the codec, so the
                    // muxer receives `A1 V1 A2 V2 …` where ≤2.12.0 wrote `V1 A1 V2 A2 …`:
                    // MP4 mdat interleaving (and the stco chunk table) differs from 2.12.0,
                    // while the output stays decode-identical and deterministic; WebM's
                    // by-pts drain keeps those files byte-identical. See media's
                    // `ConvertAhead` and the export per-track identity test.
                    encoder.encode_video_frame(frame.pixels)?;
                    encoder.encode_audio(&pcm)?;
                    if done_tx.send(()).is_err() {
                        return Err(Error::Cancelled);
                    }
                }
                // Finishing moves the whole file to put the index first; skip it when the
                // file is about to be dropped.
                if aborted.load(Ordering::Acquire) {
                    return Err(Error::Cancelled);
                }
                encoder.finish().map_err(Error::from)
            });
            let mut submitted = 0;
            let mut completed = 0;
            let produced = self.encode_frames(
                project,
                range,
                rate,
                &mut |_| true,
                &mut resolve,
                |frame, pcm| {
                    tx.send((frame, pcm)).map_err(|_| Error::Cancelled)?;
                    submitted += 1;
                    if submitted > 1 {
                        done_rx.recv().map_err(|_| Error::Cancelled)?;
                        completed += 1;
                        if !progress(Progress { completed, total }) {
                            return Err(Error::Cancelled);
                        }
                    }
                    Ok(())
                },
            );
            aborted.store(produced.is_err(), Ordering::Release);
            drop(tx);
            let worker_result = worker
                .join()
                .map_err(|_| Error::Invalid("encoder worker panicked".into()))?;
            // Prefer the encoder's concrete error over a disconnected channel.
            let mut output = match worker_result {
                Err(Error::Cancelled) => {
                    produced?;
                    return Err(Error::Cancelled);
                }
                result => {
                    let output = result?;
                    produced?;
                    output
                }
            };
            if !progress(Progress {
                completed: total,
                total,
            }) {
                return Err(Error::Cancelled);
            }
            if settings.embed_chapters && settings.format.supports_chapters() {
                chapters::embed_chapters_in(&mut output, project.markers(), range)?;
            }
            Ok(output)
        })
    }

    /// Render, mix and encode into `destination` atomically.
    ///
    /// Missing parent directories are created and an existing file is only
    /// replaced when `destination.overwrite` is set; otherwise the job fails
    /// with [`Error::AlreadyExists`]. A `.mp4` or `.webm` destination must match
    /// `settings.format` (see [`Format::resolve`]). The file is written to a temporary file
    /// next to the destination as it is encoded and renamed into place on success, so
    /// a failed or cancelled export leaves no partial output (and no temp file) behind and the
    /// free disk space is the only limit on its size.
    pub fn export_to_file(
        &mut self,
        project: &Project,
        range: TimeRange,
        settings: Settings,
        destination: &Destination,
        progress: impl FnMut(Progress) -> bool,
        resolve: impl FnMut(Scene) -> Scene,
    ) -> Result<PathBuf, Error> {
        settings.format.check_path(&destination.path)?;
        let mut output = AtomicOutput::create(&destination.path, destination.overwrite)?;
        self.export_into(
            project,
            range,
            settings,
            output.file_mut(),
            progress,
            resolve,
        )?;
        output.commit()
    }

    fn encode_frames(
        &mut self,
        project: &Project,
        range: TimeRange,
        rate: FrameRate,
        progress: &mut impl FnMut(Progress) -> bool,
        resolve: &mut impl FnMut(Scene) -> Scene,
        mut encode: impl FnMut(Frame, Vec<f32>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let total = frame_count(project, range, rate)?;
        for index in 0..total {
            let time = frame_time(range, rate, index)?;
            let frame = self.render_frame(project, time, resolve)?;
            let pcm = self.mix_frame_audio(project, range, rate, index)?;
            encode(frame, pcm)?;
            if !progress(Progress {
                completed: index + 1,
                total,
            }) {
                return Err(Error::Cancelled);
            }
        }
        Ok(())
    }

    fn mix_frame_audio(
        &mut self,
        project: &Project,
        range: TimeRange,
        rate: FrameRate,
        index: u64,
    ) -> Result<Vec<f32>, Error> {
        let time = frame_time(range, rate, index)?;
        let next = rate.frame_to_time(
            i64::try_from(index + 1).map_err(|_| Error::Invalid("frame overflow".into()))?,
            Rounding::Nearest,
        )?;
        let end = Time(range.start.0.saturating_add(next.0).min(range.end.0));
        let mix_timer = animathio_core::timing::Timer::new("audio-mix");
        let pcm = self.mixer.mix(project, TimeRange::new(time, end)?)?;
        drop(mix_timer);
        Ok(pcm)
    }

    /// Encode `WebM` across independent keyframe-aligned GOP workers with bounded per-slot queues
    /// (`sync_channel(1)`), muxing completed GOPs and mixing audio in chronological order.
    #[allow(clippy::too_many_arguments)]
    fn export_webm_parallel<W: Read + Write + Seek>(
        &mut self,
        project: &Project,
        range: TimeRange,
        rate: FrameRate,
        video: VideoConfig,
        output: W,
        total: u64,
        gop_len: u64,
        num_gops: u64,
        workers: usize,
        progress: &mut impl FnMut(Progress) -> bool,
        resolve: &mut impl FnMut(Scene) -> Scene,
    ) -> Result<W, Error> {
        let mut encoder = WebmEncoder::with_writer(
            EncoderConfig::with_audio(video, AudioConfig::new(48_000, 2, 128_000)),
            output,
        )?;
        let cancelled = AtomicBool::new(false);
        let (done_tx, done_rx) = std::sync::mpsc::channel::<WorkerEvent>();

        let result = std::thread::scope(|scope| -> Result<W, Error> {
            let mut slots = Vec::with_capacity(workers);
            let mut handles = Vec::with_capacity(workers);
            for slot_id in 0..workers {
                let (tx, rx) = std::sync::mpsc::sync_channel::<SlotJob>(1);
                let tx_done = done_tx.clone();
                let cancel_ref = &cancelled;
                let handle = scope.spawn(move || {
                    run_vp9_gop_worker(slot_id, video, rx, &tx_done, cancel_ref);
                });
                handles.push(handle);
                let gop_id = slot_id as u64;
                let (start, end) = gop_bounds(gop_id, gop_len, total);
                slots.push(SlotState {
                    tx: Some(tx),
                    gop_id,
                    next_local: 0,
                    gop_frames: end - start,
                    in_flight: 0,
                });
            }
            drop(done_tx);

            let outcome = self.drive_webm_workers(
                project,
                range,
                rate,
                total,
                gop_len,
                num_gops,
                &mut slots,
                &done_rx,
                &cancelled,
                &mut encoder,
                progress,
                resolve,
            );
            cancelled.store(true, Ordering::Release);
            for slot in &mut slots {
                slot.tx.take();
            }
            let mut worker_panicked = false;
            for handle in handles {
                if handle.join().is_err() {
                    worker_panicked = true;
                }
            }
            // A panicked worker also closes its queue, which the driver sees as a cancellation;
            // report the panic instead.
            if worker_panicked {
                return Err(Error::Invalid("encoder worker panicked".into()));
            }
            outcome?;
            encoder.finish_writer().map_err(Error::from)
        })?;

        if !progress(Progress {
            completed: total,
            total,
        }) {
            return Err(Error::Cancelled);
        }
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn drive_webm_workers<W: Read + Write + Seek>(
        &mut self,
        project: &Project,
        range: TimeRange,
        rate: FrameRate,
        total: u64,
        gop_len: u64,
        num_gops: u64,
        slots: &mut [SlotState],
        done_rx: &Receiver<WorkerEvent>,
        cancelled: &AtomicBool,
        encoder: &mut WebmEncoder<W>,
        progress: &mut impl FnMut(Progress) -> bool,
        resolve: &mut impl FnMut(Scene) -> Scene,
    ) -> Result<(), Error> {
        let mut next_gop = slots.len() as u64;
        let mut mux = MuxCoordinator {
            completed: 0,
            next_mux_gop: 0,
            completed_gops: BTreeMap::new(),
        };

        // Prime one frame per worker so all VP9 encoders start immediately.
        for slot in slots.iter_mut() {
            if let Err(err) =
                self.submit_next_slot_frame(project, range, rate, gop_len, slot, resolve)
            {
                return Err(prefer_worker_error(done_rx, err));
            }
        }

        while mux.completed < total {
            while let Ok(event) = done_rx.try_recv() {
                self.handle_worker_event(
                    event, project, range, rate, total, gop_len, slots, &mut mux, encoder, progress,
                )?;
            }
            if mux.completed >= total {
                break;
            }
            if let Some(slot_idx) =
                next_fillable_slot(slots, &mut next_gop, gop_len, total, num_gops)
            {
                let slot = &mut slots[slot_idx];
                if let Err(err) =
                    self.submit_next_slot_frame(project, range, rate, gop_len, slot, resolve)
                {
                    return Err(prefer_worker_error(done_rx, err));
                }
                if slot.next_local == slot.gop_frames && next_gop >= num_gops {
                    slot.tx.take();
                }
                continue;
            }
            let event = done_rx
                .recv()
                .map_err(|_| Error::Invalid("encoder worker panicked".into()))?;
            self.handle_worker_event(
                event, project, range, rate, total, gop_len, slots, &mut mux, encoder, progress,
            )?;
        }

        for slot in slots.iter_mut() {
            slot.tx.take();
        }
        while mux.next_mux_gop < num_gops {
            let event = done_rx
                .recv()
                .map_err(|_| Error::Invalid("encoder worker panicked".into()))?;
            self.handle_worker_event(
                event, project, range, rate, total, gop_len, slots, &mut mux, encoder, progress,
            )?;
        }
        cancelled.store(true, Ordering::Release);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_worker_event<W: Read + Write + Seek>(
        &mut self,
        event: WorkerEvent,
        project: &Project,
        range: TimeRange,
        rate: FrameRate,
        total: u64,
        gop_len: u64,
        slots: &mut [SlotState],
        mux: &mut MuxCoordinator,
        encoder: &mut WebmEncoder<W>,
        progress: &mut impl FnMut(Progress) -> bool,
    ) -> Result<(), Error> {
        match event {
            WorkerEvent::Panicked => {
                return Err(Error::Invalid("encoder worker panicked".into()));
            }
            WorkerEvent::FrameDone { slot, result } => {
                result?;
                slots[slot].in_flight = slots[slot].in_flight.saturating_sub(1);
                mux.completed += 1;
                if mux.completed < total
                    && !progress(Progress {
                        completed: mux.completed,
                        total,
                    })
                {
                    return Err(Error::Cancelled);
                }
            }
            WorkerEvent::GopDone { gop_id, packets } => {
                mux.completed_gops.insert(gop_id, packets);
                while let Some(gop_packets) = mux.completed_gops.remove(&mux.next_mux_gop) {
                    let (start, _) = gop_bounds(mux.next_mux_gop, gop_len, total);
                    for (offset, (key, data)) in gop_packets.into_iter().enumerate() {
                        let frame_idx = start + offset as u64;
                        encoder.push_encoded_video_frame(key, data)?;
                        let pcm = self.mix_frame_audio(project, range, rate, frame_idx)?;
                        encoder.encode_audio(&pcm)?;
                    }
                    mux.next_mux_gop += 1;
                }
            }
        }
        Ok(())
    }

    fn submit_next_slot_frame(
        &mut self,
        project: &Project,
        range: TimeRange,
        rate: FrameRate,
        gop_len: u64,
        slot: &mut SlotState,
        resolve: &mut impl FnMut(Scene) -> Scene,
    ) -> Result<(), Error> {
        let index = slot.gop_id * gop_len + slot.next_local;
        let time = frame_time(range, rate, index)?;
        let frame = self.render_frame(project, time, resolve)?;
        let is_last_in_gop = slot.next_local + 1 == slot.gop_frames;
        let Some(tx) = slot.tx.as_ref() else {
            return Err(Error::Invalid("encoder slot closed unexpectedly".into()));
        };
        tx.send(SlotJob::Frame {
            gop_id: slot.gop_id,
            pixels: frame.pixels,
            is_last_in_gop,
        })
        .map_err(|_| Error::Cancelled)?;
        slot.next_local += 1;
        slot.in_flight += 1;
        Ok(())
    }
}

enum SlotJob {
    Frame {
        gop_id: u64,
        pixels: Vec<u8>,
        is_last_in_gop: bool,
    },
}

enum WorkerEvent {
    FrameDone {
        slot: usize,
        result: Result<(), MediaError>,
    },
    GopDone {
        gop_id: u64,
        packets: Vec<(bool, Vec<u8>)>,
    },
    Panicked,
}

/// Reports a panicking worker. The other workers keep the event channel open, so without this the
/// driver would wait forever for frames the panicked worker never finishes.
struct PanicNotice<'a>(&'a std::sync::mpsc::Sender<WorkerEvent>);

impl Drop for PanicNotice<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = self.0.send(WorkerEvent::Panicked);
        }
    }
}

struct MuxCoordinator {
    completed: u64,
    next_mux_gop: u64,
    completed_gops: BTreeMap<u64, Vec<(bool, Vec<u8>)>>,
}

struct SlotState {
    tx: Option<SyncSender<SlotJob>>,
    gop_id: u64,
    next_local: u64,
    gop_frames: u64,
    in_flight: usize,
}

/// Upper bound for raw RGBA frames held by all GOP workers together (512 MiB).
const MAX_QUEUED_FRAME_BYTES: u64 = 512 * 1024 * 1024;

/// Worker count for `num_gops`, bounded by the CPU and, for large frames, by memory: every worker
/// holds up to two RGBA frames (one encoding, one queued).
fn webm_gop_workers(num_gops: u64, width: u32, height: u32) -> usize {
    let available = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(1, 8));
    let worker_bytes = (u64::from(width) * u64::from(height) * 4 * 2).max(1);
    let limit = num_gops.min(MAX_QUEUED_FRAME_BYTES / worker_bytes).max(1);
    available.min(usize::try_from(limit).unwrap_or(usize::MAX))
}

fn has_video_clips_in_range(project: &Project, range: TimeRange) -> bool {
    project.tracks().iter().any(|track| {
        track.clips().values().any(|clip| {
            matches!(clip.kind, ClipKind::Video(_))
                && clip.range.end > range.start
                && clip.range.start < range.end
        })
    })
}

fn gop_bounds(gop_id: u64, gop_len: u64, total: u64) -> (u64, u64) {
    let start = gop_id * gop_len;
    let end = start.saturating_add(gop_len).min(total);
    (start, end)
}

fn frame_time(range: TimeRange, rate: FrameRate, index: u64) -> Result<Time, Error> {
    let offset = rate.frame_to_time(
        i64::try_from(index).map_err(|_| Error::Invalid("frame overflow".into()))?,
        Rounding::Nearest,
    )?;
    range
        .start
        .0
        .checked_add(offset.0)
        .map(Time)
        .ok_or_else(|| Error::Invalid("time overflow".into()))
}

fn next_fillable_slot(
    slots: &mut [SlotState],
    next_gop: &mut u64,
    gop_len: u64,
    total: u64,
    num_gops: u64,
) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for (idx, slot) in slots.iter().enumerate() {
        if slot.tx.is_none() || slot.in_flight >= 2 {
            continue;
        }
        let has_work = slot.next_local < slot.gop_frames || *next_gop < num_gops;
        if has_work && best.is_none_or(|(_, best_flight)| slot.in_flight < best_flight) {
            best = Some((idx, slot.in_flight));
        }
    }
    let (idx, _) = best?;
    let slot = &mut slots[idx];
    if slot.next_local >= slot.gop_frames {
        let gop_id = *next_gop;
        *next_gop += 1;
        let (start, end) = gop_bounds(gop_id, gop_len, total);
        slot.gop_id = gop_id;
        slot.next_local = 0;
        slot.gop_frames = end - start;
    }
    Some(idx)
}

fn prefer_worker_error(done_rx: &Receiver<WorkerEvent>, fallback: Error) -> Error {
    while let Ok(event) = done_rx.try_recv() {
        if let WorkerEvent::FrameDone {
            result: Err(err), ..
        } = event
        {
            return Error::Media(err);
        }
    }
    fallback
}

fn run_vp9_gop_worker(
    slot: usize,
    video: VideoConfig,
    rx: Receiver<SlotJob>,
    done_tx: &std::sync::mpsc::Sender<WorkerEvent>,
    cancelled: &AtomicBool,
) {
    let _panic_notice = PanicNotice(done_tx);
    let mut gop_enc = match Vp9GopEncoder::new(video) {
        Ok(enc) => enc,
        Err(err) => {
            let _ = done_tx.send(WorkerEvent::FrameDone {
                slot,
                result: Err(err),
            });
            return;
        }
    };
    let mut current_gop: Option<u64> = None;
    let mut gop_packets: Vec<(bool, Vec<u8>)> = Vec::new();

    for job in rx {
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        let SlotJob::Frame {
            gop_id,
            pixels,
            is_last_in_gop,
        } = job;
        if current_gop != Some(gop_id) {
            if current_gop.is_some() {
                gop_enc.reset_gop();
                gop_packets.clear();
            }
            current_gop = Some(gop_id);
        }
        let encoded = gop_enc.encode_rgba(&pixels);
        drop(pixels);
        match encoded {
            Ok(pkt) => {
                gop_packets.push((pkt.key, pkt.data));
                if done_tx
                    .send(WorkerEvent::FrameDone {
                        slot,
                        result: Ok(()),
                    })
                    .is_err()
                {
                    break;
                }
                if is_last_in_gop
                    && done_tx
                        .send(WorkerEvent::GopDone {
                            gop_id,
                            packets: std::mem::take(&mut gop_packets),
                        })
                        .is_err()
                {
                    break;
                }
            }
            Err(err) => {
                let _ = done_tx.send(WorkerEvent::FrameDone {
                    slot,
                    result: Err(err),
                });
                break;
            }
        }
    }
}

/// The selected container's encoder behind one interface.
enum FormatEncoder<W: Read + Write + Seek> {
    Mp4(Box<Mp4Encoder<W>>),
    Webm(Box<WebmEncoder<W>>),
}

impl<W: Read + Write + Seek> FormatEncoder<W> {
    /// 48 kHz stereo audio at 128 kbit/s in both containers.
    fn new(format: Format, video: VideoConfig, output: W) -> Result<Self, Error> {
        let config = EncoderConfig::with_audio(video, AudioConfig::new(48_000, 2, 128_000));
        Ok(match format {
            Format::Mp4 => Self::Mp4(Box::new(Mp4Encoder::with_writer(config, output)?)),
            Format::Webm => Self::Webm(Box::new(WebmEncoder::with_writer(config, output)?)),
        })
    }

    fn encode_video_frame(&mut self, rgba: Vec<u8>) -> Result<(), animathio_media::MediaError> {
        match self {
            Self::Mp4(encoder) => encoder.encode_video_frame_owned(rgba),
            Self::Webm(encoder) => encoder.encode_video_frame_owned(rgba),
        }
    }

    fn encode_audio(&mut self, interleaved: &[f32]) -> Result<(), animathio_media::MediaError> {
        match self {
            Self::Mp4(encoder) => encoder.encode_audio(interleaved),
            Self::Webm(encoder) => encoder.encode_audio(interleaved),
        }
    }

    fn finish(self) -> Result<W, animathio_media::MediaError> {
        match self {
            Self::Mp4(encoder) => encoder.finish_writer(),
            Self::Webm(encoder) => encoder.finish_writer(),
        }
    }
}

/// The asset's file name, for messages.
fn asset_name(project: &Project, id: &animathio_core::AssetId) -> String {
    project
        .assets()
        .get(id)
        .map_or_else(|| id.as_str().to_owned(), |asset| asset.name.clone())
}

/// An audio asset opened through the media backend.
fn backend_audio(
    backend: &FilmCraftBackend,
    bytes: Arc<[u8]>,
) -> Result<audio_source::DecoderSource, Error> {
    let info = backend.probe_bytes("media", bytes.clone())?;
    let decoder = backend.open_audio_bytes("media", bytes)?;
    let audio = decoder.info().clone();
    let frames = usize::try_from(
        (i128::from(info.duration.0) * i128::from(audio.sample_rate)
            + i128::from(TICKS_PER_SECOND)
            - 1)
            / i128::from(TICKS_PER_SECOND),
    )
    .map_err(|_| Error::Invalid("audio duration overflow".into()))?;
    Ok(audio_source::DecoderSource::new(
        decoder,
        audio.sample_rate,
        u16::try_from(audio.channels)
            .map_err(|_| Error::Invalid("channel count overflow".into()))?,
        frames as u64,
    ))
}

fn frame_count(project: &Project, range: TimeRange, rate: FrameRate) -> Result<u64, Error> {
    if range.start.0 < 0 || range.end <= range.start || range.end > duration(project) {
        return Err(Error::Invalid(
            "range must be nonempty and inside the project".into(),
        ));
    }
    let count = rate.time_to_frame(Time(range.end.0 - range.start.0), Rounding::Ceil)?;
    let count = u64::try_from(count).map_err(|_| Error::Invalid("frame count overflow".into()))?;
    if count > animathio_media::limits::MAX_FRAMES
        || rate.frame_to_time(1, Rounding::Nearest)?.0 <= 0
    {
        return Err(Error::Invalid(
            "frame count/rate exceeds export limits".into(),
        ));
    }
    Ok(count)
}

/// Effective output resolution, mirroring the headless CLI's historical 640×360 fallback when a
/// dimension is unset (`0`).
#[must_use]
pub fn resolution(project: &Project) -> (u32, u32) {
    (
        if project.width() == 0 {
            640
        } else {
            project.width()
        },
        if project.height() == 0 {
            360
        } else {
            project.height()
        },
    )
}

/// Effective duration, deriving it from clips when the project has no explicit duration.
#[must_use]
pub fn duration(project: &Project) -> Time {
    if project.duration().0 > 0 {
        project.duration()
    } else {
        project
            .tracks()
            .iter()
            .flat_map(|t| t.clips().values())
            .map(|c| c.range.end)
            .max()
            .unwrap_or_default()
    }
}

/// Convenience export without a plugin resolver: it fails with [`Error::Plugin`] if the
/// project has plugin clips in range. Call `Exporter::export` with a plugin resolver for those.
pub fn export(
    project: &Project,
    assets: &AssetMap,
    range: TimeRange,
    settings: Settings,
    progress: impl FnMut(Progress) -> bool,
) -> Result<Vec<u8>, Error> {
    frame_count(
        project,
        range,
        settings.frame_rate.unwrap_or(project.frame_rate()),
    )?;
    Exporter::new(project, assets)?.export(project, range, settings, progress, |scene| scene)
}

/// Convenience atomic export without a plugin resolver (see [`export`]).
/// The returned path is the destination, which is only created on success.
pub fn export_to_file(
    project: &Project,
    assets: &AssetMap,
    range: TimeRange,
    settings: Settings,
    destination: &Destination,
    progress: impl FnMut(Progress) -> bool,
) -> Result<PathBuf, Error> {
    frame_count(
        project,
        range,
        settings.frame_rate.unwrap_or(project.frame_rate()),
    )?;
    Exporter::new(project, assets)?.export_to_file(
        project,
        range,
        settings,
        destination,
        progress,
        |scene| scene,
    )
}

#[cfg(test)]
mod tests;
