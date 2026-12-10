use crate::wake::WakeSignal;
use animathio_core::AssetMap;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};

use animathio_core::ClipKind;
use animathio_core::Scene;
use animathio_plugin_host::{CommunityStore, PluginHost, SourceJob, SourceKey};
use animathio_render::{BackendKind, RenderCtx, preview_backend, render_preview};
use gpui::RenderImage;

/// One immutable frame job; plugin resolution and rasterization run on the worker.
pub(crate) struct RenderRequest {
    /// A playback frame: it does not invalidate older requests, so the worker may render
    /// its plugin clips in parallel with those of the frames before it.
    pub(crate) playback: bool,
    pub(crate) generation: u64,
    pub(crate) cache_key: Option<[u8; 32]>,
    pub(crate) cache_epoch: u64,
    pub(crate) requested_at: std::time::Instant,
    pub(crate) scene: Scene,
    pub(crate) size: (u32, u32),
}

/// A finished BGRA `RenderImage` ready to present, tagged with the request that
/// produced it so stale results can be dropped.
pub(crate) struct RenderResult {
    pub(crate) generation: u64,
    pub(crate) cache_key: Option<[u8; 32]>,
    pub(crate) cache_epoch: u64,
    pub(crate) size: (u32, u32),
    pub(crate) requested_at: std::time::Instant,
    pub(crate) render_ms: f64,
    pub(crate) failed_effect_clips: std::collections::BTreeSet<animathio_core::ClipId>,
    /// First effect failure of this frame. The frame itself still rendered, with the
    /// failing effects passed through, so the preview never goes black over a missing plugin.
    pub(crate) effect_error: Option<String>,
    pub(crate) image: Result<Arc<RenderImage>, String>,
    #[cfg(test)]
    pub(crate) scene: Scene,
}

pub(crate) enum WorkerMsg {
    Load(Arc<AssetMap>),
    SyncCommunity(CommunityStore),
    /// Switch the preview backend; GPU falls back to CPU when unavailable.
    Backend(BackendKind),
    Render(RenderRequest),
    /// A plugin pool job finished (sent by the pool, never by the UI).
    PoolDone(PoolDone),
    /// The [`RenderWorker`] was dropped; the pool's senders keep the channel open otherwise.
    Shutdown,
}

/// Latest-request-wins render worker. The UI thread only ever posts jobs and
/// drains results; the heavy Vello CPU rasterization happens here.
pub(crate) struct RenderWorker {
    tx: Sender<WorkerMsg>,
    rx: Receiver<RenderResult>,
    active: Arc<AtomicU8>,
    epoch: AtomicU64,
}

/// What the worker is really rendering the preview with, as opposed to what was requested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActiveBackend {
    /// No backend has been selected yet.
    Unknown,
    Cpu,
    Gpu,
    /// The GPU was requested but is unavailable or failed, so the CPU renders.
    CpuFallback,
}

impl ActiveBackend {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Cpu => "cpu",
            Self::Gpu => "gpu",
            Self::CpuFallback => "cpu_fallback",
        }
    }

    fn code(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Cpu => 1,
            Self::Gpu => 2,
            Self::CpuFallback => 3,
        }
    }
    fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Cpu,
            2 => Self::Gpu,
            3 => Self::CpuFallback,
            _ => Self::Unknown,
        }
    }
}

impl RenderWorker {
    /// Start the render thread with an already-loaded host clone, avoiding a second plugin
    /// scan and WASM load at startup, notifying `wake` whenever a finished frame is sent.
    /// Fails when the OS refuses the thread (low resource hosts); callers fall back to
    /// [`RenderWorker::disabled`] and an error state instead of crashing.
    pub(crate) fn spawn_with_wake(
        host: Option<animathio_plugin_host::PluginHost>,
        wake: WakeSignal,
    ) -> Result<Self, String> {
        let (tx, worker_rx) = channel::<WorkerMsg>();
        let (result_tx, rx) = channel::<RenderResult>();
        let active = Arc::new(AtomicU8::new(ActiveBackend::Unknown.code()));
        let stage = Arc::new(Mailbox::default());
        let effects = host
            .as_ref()
            .map(|host| host.effect_processor().for_preview());
        let render_stage = Arc::clone(&stage);
        let worker_active = active.clone();
        let render_wake = wake.clone();
        let pool_tx = tx.clone();
        std::thread::Builder::new()
            .name("animathio-rasterize".into())
            .spawn(move || {
                rasterize_loop(
                    &render_stage,
                    &result_tx,
                    &worker_active,
                    effects,
                    &render_wake,
                );
            })
            .map_err(|error| format!("spawn raster worker: {error}"))?;
        std::thread::Builder::new()
            .name("animathio-render".into())
            .spawn(move || resolve_loop(&worker_rx, &pool_tx, &stage, host))
            .map_err(|error| format!("spawn render worker: {error}"))?;
        Ok(Self {
            tx,
            rx,
            active,
            epoch: AtomicU64::new(0),
        })
    }

    /// An inert worker for when the render thread could not start: posts are
    /// dropped and no frame ever arrives, so the editor shows its error state
    /// instead of a live preview.
    pub(crate) fn disabled() -> Self {
        let (tx, _) = channel::<WorkerMsg>();
        let (_, rx) = channel::<RenderResult>();
        Self {
            tx,
            rx,
            active: Arc::new(AtomicU8::new(ActiveBackend::Cpu.code())),
            epoch: AtomicU64::new(0),
        }
    }

    /// Monotonic epoch bumped on every asset, backend or plugin change.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    /// The backend the preview is really rendered with right now.
    pub(crate) fn active_backend(&self) -> ActiveBackend {
        ActiveBackend::from_code(self.active.load(Ordering::Relaxed))
    }

    pub(crate) fn load(&self, assets: Arc<AssetMap>) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(WorkerMsg::Load(assets));
    }

    pub(crate) fn set_backend(&self, kind: BackendKind) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(WorkerMsg::Backend(kind));
    }

    pub(crate) fn sync_community_plugins(&self, store: CommunityStore) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(WorkerMsg::SyncCommunity(store));
    }

    pub(crate) fn request(&self, request: RenderRequest) {
        let _ = self.tx.send(WorkerMsg::Render(request));
    }

    pub(crate) fn try_result(&self) -> Option<RenderResult> {
        self.rx.try_recv().ok()
    }

    #[cfg(test)]
    pub(crate) fn wait_for_result(&self, generation: u64) -> RenderResult {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let result = self
                .rx
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("preview worker produced a frame");
            if result.generation == generation {
                return result;
            }
        }
    }
}

impl Drop for RenderWorker {
    fn drop(&mut self) {
        // The plugin pool holds senders of the worker channel, so it never disconnects.
        let _ = self.tx.send(WorkerMsg::Shutdown);
    }
}

/// Work the rasterize stage applies before drawing, in the order it was posted.
enum StageControl {
    Load(Arc<AssetMap>),
    Backend(BackendKind),
}

/// A request whose plugin clips are already resolved, waiting for the rasterizer.
struct StagedFrame {
    request: RenderRequest,
    /// Plugin time spent resolving this frame, added to the raster time it reports.
    resolve_ms: f64,
}

#[derive(Default)]
struct MailboxState {
    control: Vec<StageControl>,
    /// Only the newest resolved frame is kept; an older one is dropped unrendered.
    frame: Option<StagedFrame>,
    closed: bool,
}

/// Hand-off between the two render stages. Control messages are never dropped; a staged
/// frame is replaced by a newer one, so a slow rasterizer never builds a backlog.
#[derive(Default)]
struct Mailbox {
    state: Mutex<MailboxState>,
    ready: Condvar,
}

impl Mailbox {
    fn post(&self, update: impl FnOnce(&mut MailboxState)) {
        if let Ok(mut state) = self.state.lock() {
            update(&mut state);
            self.ready.notify_one();
        }
    }

    /// Block until there is something to do; `None` once closed and drained.
    fn take(&self) -> Option<(Vec<StageControl>, Option<StagedFrame>)> {
        let mut state = self.state.lock().ok()?;
        loop {
            if !state.control.is_empty() || state.frame.is_some() {
                return Some((std::mem::take(&mut state.control), state.frame.take()));
            }
            if state.closed {
                return None;
            }
            state = self.ready.wait(state).ok()?;
        }
    }
}

/// Closes the mailbox when the resolve stage ends, so the rasterize thread exits.
struct CloseOnDrop(Arc<Mailbox>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.post(|state| state.closed = true);
    }
}

/// Most plugin renders of playback frames run at once, beside the rasterizer and UI.
fn plugin_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1).clamp(1, 3))
}

/// A finished pool job: the epoch it started in, its cache key and its output (or the
/// error message `resolve` would show).
pub(crate) type PoolDone = (u64, SourceKey, Result<ClipKind, String>);

type PoolJob = (u64, SourceJob);

/// Finished plugin outputs by key, kept until no waiting frame needs them.
type ReadyOutputs = HashMap<SourceKey, Result<ClipKind, String>>;

/// Threads that run uncached plugin clips of playback frames, so a slow plugin
/// (a supersampled 3D raster can take longer than a frame) renders several upcoming
/// frames at once instead of one after another. Results go back into the worker's own
/// channel as [`WorkerMsg::PoolDone`], so the worker just blocks on that channel.
struct PluginPool {
    jobs: Sender<PoolJob>,
    threads: usize,
}

impl PluginPool {
    fn spawn(threads: usize, done_tx: &Sender<WorkerMsg>) -> Self {
        let (jobs, job_rx) = channel::<PoolJob>();
        let job_rx = Arc::new(Mutex::new(job_rx));
        let mut spawned = 0;
        for index in 0..threads {
            let job_rx = Arc::clone(&job_rx);
            let done_tx = done_tx.clone();
            let started = std::thread::Builder::new()
                .name(format!("animathio-plugin-{index}"))
                .spawn(move || {
                    loop {
                        let job = match job_rx.lock() {
                            Ok(rx) => rx.recv(),
                            Err(_) => return,
                        };
                        let Ok((epoch, job)) = job else {
                            return;
                        };
                        // A panicking plugin job must not leave its frame waiting forever.
                        let output =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(job.run))
                                .unwrap_or_else(|_| {
                                    Err(animathio_plugin_host::HostError::Trapped(
                                        "plugin render panicked".into(),
                                    ))
                                })
                                .map_err(|error| error.to_string());
                        if done_tx
                            .send(WorkerMsg::PoolDone((epoch, job.key, output)))
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            if started.is_ok() {
                spawned += 1;
            }
        }
        Self {
            jobs,
            threads: spawned,
        }
    }
}

/// Whether `request` resolves on the pool: playback frames always (when the pool is
/// ready), while a seek pools only when nothing else is queued, so it never queues
/// behind stale playback renders; a busy pool keeps seeks on the inline path.
fn pooled_request(request: &RenderRequest, pool_ready: bool, resolver: &ResolveState) -> bool {
    pool_ready
        && (request.playback
            || (resolver.in_flight.is_empty()
                && resolver.queued.is_none()
                && resolver.waiting.is_empty()))
}

/// Where [`ResolveState`] runs plugin jobs (a stub in tests).
trait JobPool {
    /// How many jobs run at once.
    fn threads(&self) -> usize;
    /// Queue `job`; its result arrives later as a [`PoolDone`] tagged `epoch`.
    fn submit(&self, epoch: u64, job: SourceJob) -> bool;
}

impl JobPool for PluginPool {
    fn threads(&self) -> usize {
        self.threads
    }

    fn submit(&self, epoch: u64, job: SourceJob) -> bool {
        self.jobs.send((epoch, job)).is_ok()
    }
}

/// What [`ResolveState`] needs from the plugin host (a stub in tests).
trait SourceHost {
    fn uncached_source_jobs(&mut self, scene: &Scene, size: (u32, u32)) -> Vec<SourceJob>;
    fn resolve_with(&mut self, scene: &Scene, size: (u32, u32), ready: &ReadyOutputs) -> Scene;
}

impl SourceHost for PluginHost {
    fn uncached_source_jobs(&mut self, scene: &Scene, size: (u32, u32)) -> Vec<SourceJob> {
        PluginHost::uncached_source_jobs(self, scene, size)
    }

    fn resolve_with(&mut self, scene: &Scene, size: (u32, u32), ready: &ReadyOutputs) -> Scene {
        PluginHost::resolve_with(self, scene, size, ready)
    }
}

/// A playback frame whose plugin clips are rendering on the pool.
struct Waiting {
    request: RenderRequest,
    keys: Vec<SourceKey>,
}

/// Stage one: apply project/plugin changes and run plugin clips for the newest requests.
/// It overlaps with the rasterizer drawing the previous frame, and during playback runs
/// the plugins of consecutive frames in parallel on a [`PluginPool`]; every frame's
/// pixels are still exactly what one `resolve` and `render` of its scene produce.
fn resolve_loop(
    rx: &Receiver<WorkerMsg>,
    pool_tx: &Sender<WorkerMsg>,
    stage: &Arc<Mailbox>,
    mut host: Option<animathio_plugin_host::PluginHost>,
) {
    let _close = CloseOnDrop(Arc::clone(stage));
    let pool = host
        .as_ref()
        .map(|_| PluginPool::spawn(plugin_threads(), pool_tx));
    let mut resolver = ResolveState::default();
    while let Ok(first) = rx.recv() {
        let mut pending = vec![first];
        while let Ok(next) = rx.try_recv() {
            pending.push(next);
        }
        // Drain whatever is queued now, keep only the newest render, and apply any
        // asset and plugin changes before it. Older requests are discarded unrendered.
        let mut assets = None;
        let mut backend = None;
        let mut community = None;
        let mut latest = None;
        let mut done = Vec::new();
        for msg in pending {
            match msg {
                WorkerMsg::Load(loaded) => assets = Some(loaded),
                WorkerMsg::SyncCommunity(store) => community = Some(store),
                WorkerMsg::Backend(kind) => backend = Some(kind),
                WorkerMsg::Render(request) => latest = Some(request),
                WorkerMsg::PoolDone(result) => done.push(result),
                WorkerMsg::Shutdown => return,
            }
        }
        if community.is_some() || assets.is_some() {
            // Plugin outputs still running belong to the previous plugins or assets.
            resolver.reset();
        }
        if let (Some(store), Some(host)) = (community, &mut host) {
            // The effect processor shares this host's registry.
            host.sync_community_plugins(&store);
        }
        if let Some(assets) = assets {
            if let Some(host) = &mut host {
                // Raster plugins with the asset-read capability read project assets.
                host.set_assets((*assets).clone());
                // Frames cached for the previous project (an 8K one can be hundreds of
                // MB) are useless now; free them instead of waiting for eviction.
                host.clear_output_cache();
            }
            stage.post(|mailbox| mailbox.control.push(StageControl::Load(assets)));
        }
        if let Some(kind) = backend {
            stage.post(|mailbox| mailbox.control.push(StageControl::Backend(kind)));
        }
        if let (Some(host), Some(pool)) = (&mut host, &pool) {
            // Also restarts a queued frame after a reset emptied the pool.
            resolver.collect(done, host, pool, stage);
        }
        if let Some(request) = latest {
            let pool_ready = pool.as_ref().is_some_and(|pool| pool.threads > 0);
            let pooled = pooled_request(&request, pool_ready, &resolver);
            if let (true, Some(host), Some(pool)) = (pooled, &mut host, &pool) {
                // `pooled_request` pools a seek only when waiting, in-flight and queued
                // are all empty, so this call clears nothing under the current invariant —
                // it is a defensive no-op kept in case the pooling rule ever loosens. A
                // playback frame must not supersede: older frames may still complete and
                // post while the pool works on newer ones.
                if !request.playback {
                    resolver.supersede_waiting();
                }
                resolver.queued = Some(request);
                resolver.start_queued(host, pool, stage);
                resolver.prune();
            } else {
                resolver.resolve_now(host.as_mut(), request, stage);
            }
        }
    }
}

#[derive(Default)]
struct ResolveState {
    /// Bumped when plugins or assets change, so older pool results are ignored.
    epoch: u64,
    in_flight: HashSet<SourceKey>,
    /// Finished outputs (or failures) of pool jobs that a waiting frame still needs. They
    /// are handed to `resolve` directly: the bounded raster cache holds only two 4K
    /// frames, so outputs stored there could be evicted before their frame resolves.
    ready: ReadyOutputs,
    waiting: Vec<Waiting>,
    /// The newest playback frame not started yet because the pool is busy.
    queued: Option<RenderRequest>,
    /// Newest generation handed to the rasterizer; older frames are never posted after it.
    posted: u64,
}

impl ResolveState {
    fn reset(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.in_flight.clear();
        self.ready.clear();
        self.waiting.clear();
    }

    /// Keep finished plugin outputs, post the newest frame whose plugins are all done
    /// (older finished frames would only be replaced in the mailbox) and start the
    /// queued frame when the pool has room.
    fn collect<H: SourceHost, P: JobPool>(
        &mut self,
        done: Vec<PoolDone>,
        host: &mut H,
        pool: &P,
        stage: &Mailbox,
    ) {
        for (epoch, key, output) in done {
            if epoch != self.epoch {
                continue;
            }
            self.in_flight.remove(&key);
            self.ready.insert(key, output);
        }
        let ready = &self.ready;
        if let Some(index) = self
            .waiting
            .iter()
            .rposition(|entry| entry.keys.iter().all(|key| ready.contains_key(key)))
        {
            let entry = self.waiting.remove(index);
            self.resolve_and_post(Some(&mut *host), entry.request, stage);
        }
        self.start_queued(host, pool, stage);
        self.prune();
    }

    /// Drop finished outputs no waiting frame needs any more.
    fn prune(&mut self) {
        let waiting = &self.waiting;
        self.ready
            .retain(|key, _| waiting.iter().any(|entry| entry.keys.contains(key)));
    }

    /// Start the queued playback frame's plugins when the pool has room.
    fn start_queued<H: SourceHost, P: JobPool>(&mut self, host: &mut H, pool: &P, stage: &Mailbox) {
        let Some(request) = self.queued.take() else {
            return;
        };
        if request.generation <= self.posted {
            return;
        }
        let jobs = host.uncached_source_jobs(&request.scene, request.size);
        let keys: Vec<SourceKey> = jobs.iter().map(|job| job.key).collect();
        if keys.iter().all(|key| self.ready.contains_key(key)) {
            // Nothing left to render: every plugin output is cached or finished.
            self.resolve_and_post(Some(host), request, stage);
            return;
        }
        let fresh: Vec<SourceJob> = jobs
            .into_iter()
            .filter(|job| !self.in_flight.contains(&job.key) && !self.ready.contains_key(&job.key))
            .collect();
        if !self.in_flight.is_empty() && self.in_flight.len() + fresh.len() > pool.threads() {
            self.queued = Some(request);
            return;
        }
        self.waiting.push(Waiting { request, keys });
        for job in fresh {
            let key = job.key;
            if self.in_flight.insert(key) && !pool.submit(self.epoch, job) {
                self.in_flight.remove(&key);
            }
        }
    }

    /// Drop waiting frames and their ready outputs, the way [`Self::resolve_now`] does.
    /// The pooled path calls this defensively only: `pooled_request` lets a seek pool just
    /// when nothing is waiting, so there it clears nothing today. Playback frames must
    /// never call this: their older frames may still complete and post while the pool
    /// works on newer ones.
    fn supersede_waiting(&mut self) {
        self.waiting.clear();
        self.ready.clear();
    }

    /// Seeks and edits resolve right away when the pool is busy, ahead of any queued
    /// frames. An idle pool takes seeks through [`ResolveState::start_queued`] instead,
    /// so their uncached plugin clips still render in parallel.
    fn resolve_now<H: SourceHost>(
        &mut self,
        host: Option<&mut H>,
        request: RenderRequest,
        stage: &Mailbox,
    ) {
        self.waiting.clear();
        self.queued = None;
        self.ready.clear();
        self.resolve_and_post(host, request, stage);
    }

    fn resolve_and_post<H: SourceHost>(
        &mut self,
        host: Option<&mut H>,
        mut request: RenderRequest,
        stage: &Mailbox,
    ) {
        if request.generation <= self.posted {
            return;
        }
        self.posted = request.generation;
        // Frames still waiting for older plugin renders can no longer be shown.
        let posted = self.posted;
        self.waiting
            .retain(|entry| entry.request.generation > posted);
        let resolve_start = std::time::Instant::now();
        if let Some(host) = host {
            request.scene = host.resolve_with(&request.scene, request.size, &self.ready);
        }
        let resolve_ms = resolve_start.elapsed().as_secs_f64() * 1000.0;
        stage.post(|state| {
            state.frame = Some(StagedFrame {
                request,
                resolve_ms,
            });
        });
    }
}

/// Stage two: owns the render context and backend, rasterizes resolved scenes.
fn rasterize_loop(
    stage: &Mailbox,
    tx: &Sender<RenderResult>,
    active: &AtomicU8,
    effects: Option<animathio_plugin_host::EffectHandle>,
    wake: &WakeSignal,
) {
    let mut ctx = RenderCtx::default();
    if let Some(effects) = &effects {
        ctx.set_effect_processor(effects.clone());
    }
    while let Some((control, frame)) = stage.take() {
        for control in control {
            match control {
                StageControl::Load(assets) => {
                    // Rebuilding the context drops resources from the previous project but
                    // keeps the (possibly GPU) backend and its device.
                    match RenderCtx::from_assets((*assets).clone()) {
                        Ok(mut loaded) => {
                            let current =
                                ctx.set_backend(Box::new(animathio_render::CpuBackend::default()));
                            loaded.set_backend(current);
                            if let Some(effects) = &effects {
                                loaded.set_effect_processor(effects.clone());
                            }
                            ctx = loaded;
                        }
                        Err(error) => eprintln!("render resources: {error}"),
                    }
                }
                StageControl::Backend(requested) => {
                    let selected = preview_backend(requested);
                    let used = match (&selected.fallback, selected.kind) {
                        (Some(error), _) => {
                            eprintln!("preview renderer: CPU ({error})");
                            ActiveBackend::CpuFallback
                        }
                        (None, BackendKind::Gpu) => ActiveBackend::Gpu,
                        (None, BackendKind::Cpu) => ActiveBackend::Cpu,
                    };
                    eprintln!("preview renderer: {used:?}");
                    active.store(used.code(), Ordering::Relaxed);
                    ctx.set_backend(selected.backend);
                }
            }
        }
        if let Some(StagedFrame {
            request,
            resolve_ms,
        }) = frame
        {
            let raster_start = std::time::Instant::now();
            let (image, effect_failures) = render_image(&mut ctx, &request, active);
            let render_ms = resolve_ms + raster_start.elapsed().as_secs_f64() * 1000.0;
            let failed_effect_clips = effect_failures.iter().map(|(id, _)| *id).collect();
            let effect_error = effect_failures.into_iter().next().map(|(_, error)| error);
            let _ = tx.send(RenderResult {
                failed_effect_clips,
                generation: request.generation,
                cache_key: request.cache_key,
                cache_epoch: request.cache_epoch,
                size: request.size,
                requested_at: request.requested_at,
                render_ms,
                effect_error,
                image,
                #[cfg(test)]
                scene: request.scene,
            });
            wake.notify();
        }
    }
}

type EffectFailures = Vec<(animathio_core::ClipId, String)>;

fn render_image(
    ctx: &mut RenderCtx,
    request: &RenderRequest,
    active: &AtomicU8,
) -> (Result<Arc<RenderImage>, String>, EffectFailures) {
    let preview = match render_preview(&request.scene, ctx, request.size) {
        Ok(preview) => preview,
        Err(animathio_render::Error::Gpu(error)) => {
            // A GPU failure mid-session (device lost, size limit): fall back to CPU.
            eprintln!("preview renderer: GPU failed ({error}); using CPU");
            ctx.set_backend(Box::new(animathio_render::CpuBackend::default()));
            active.store(ActiveBackend::CpuFallback.code(), Ordering::Relaxed);
            match render_preview(&request.scene, ctx, request.size) {
                Ok(preview) => preview,
                Err(error) => return (Err(error.to_string()), Vec::new()),
            }
        }
        Err(error) => {
            eprintln!("preview render failed: {error}");
            return (Err(error.to_string()), Vec::new());
        }
    };
    let failures = preview.effect_failures;
    (to_image(preview.frame), failures)
}

fn to_image(frame: animathio_render::Frame) -> Result<Arc<RenderImage>, String> {
    let mut pixels = frame.pixels;
    // GPUI's RenderImage path expects BGRA bytes despite image::RgbaImage's name.
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let image =
        image::RgbaImage::from_raw(frame.size.0, frame.size.1, pixels).ok_or("invalid frame")?;
    Ok(Arc::new(RenderImage::new([image::Frame::new(image)])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use animathio_core::{ClipId, SceneClip, Time, TrackId, Transform};
    use std::cell::{Cell, RefCell};

    /// A host whose plugin clip `n` (from its `{"n": n}` params) renders to the marker
    /// `ClipKind::Error("out n")`, counting renders `resolve` had to run itself.
    #[derive(Default)]
    struct StubHost {
        misses: usize,
    }

    fn clip_key(clip: &SceneClip) -> Option<(u8, SourceKey)> {
        let ClipKind::Plugin { params, .. } = &clip.kind else {
            return None;
        };
        let n = u8::try_from(params["n"].as_u64()?).ok()?;
        Some((n, SourceKey::new(true, [n; 32])))
    }

    fn output(n: u8) -> ClipKind {
        ClipKind::Error(format!("out {n}"))
    }

    impl SourceHost for StubHost {
        fn uncached_source_jobs(&mut self, scene: &Scene, _: (u32, u32)) -> Vec<SourceJob> {
            scene
                .clips
                .iter()
                .filter_map(clip_key)
                .map(|(n, key)| SourceJob {
                    key,
                    run: Box::new(move || Ok(output(n))),
                })
                .collect()
        }

        fn resolve_with(&mut self, scene: &Scene, _: (u32, u32), ready: &ReadyOutputs) -> Scene {
            let mut scene = scene.clone();
            for clip in &mut scene.clips {
                let Some((n, key)) = clip_key(clip) else {
                    continue;
                };
                clip.kind = match ready.get(&key) {
                    Some(Ok(kind)) => kind.clone(),
                    Some(Err(message)) => ClipKind::Error(format!("failed: {message}")),
                    None => {
                        self.misses += 1;
                        output(n)
                    }
                };
            }
            scene
        }
    }

    /// A pool that only records jobs; tests finish them in any order they like.
    struct StubPool {
        threads: usize,
        jobs: RefCell<Vec<(u64, SourceJob)>>,
        submitted: Cell<usize>,
    }

    impl StubPool {
        fn new(threads: usize) -> Self {
            Self {
                threads,
                jobs: RefCell::new(Vec::new()),
                submitted: Cell::new(0),
            }
        }

        /// Run the queued job for clip `n` and return its result message.
        fn finish(&self, n: u8) -> PoolDone {
            let mut jobs = self.jobs.borrow_mut();
            let index = jobs
                .iter()
                .position(|(_, job)| job.key == SourceKey::new(true, [n; 32]))
                .expect("job was submitted");
            let (epoch, job) = jobs.remove(index);
            (
                epoch,
                job.key,
                (job.run)().map_err(|error| error.to_string()),
            )
        }
    }

    impl JobPool for StubPool {
        fn threads(&self) -> usize {
            self.threads
        }

        fn submit(&self, epoch: u64, job: SourceJob) -> bool {
            self.submitted.set(self.submitted.get() + 1);
            self.jobs.borrow_mut().push((epoch, job));
            true
        }
    }

    fn request(generation: u64, clips: &[u8]) -> RenderRequest {
        RenderRequest {
            playback: true,
            generation,
            cache_key: None,
            cache_epoch: 0,
            requested_at: std::time::Instant::now(),
            scene: Scene {
                background: [0, 0, 0, 255],
                canvas: (16, 16),
                clips: clips
                    .iter()
                    .map(|&n| SceneClip {
                        track: TrackId(1),
                        id: ClipId(u64::from(n)),
                        kind: ClipKind::Plugin {
                            plugin_id: "stub".into(),
                            params: serde_json::json!({ "n": n }),
                        },
                        source_time: Time(0),
                        source_taps: Vec::new(),
                        transform: Transform::default(),
                        fit: animathio_core::Fit::default(),
                        params: std::collections::BTreeMap::new(),
                        effects: Vec::new(),
                        transition: None,
                    })
                    .collect(),
            },
            size: (16, 16),
        }
    }

    fn start(
        resolver: &mut ResolveState,
        host: &mut StubHost,
        pool: &StubPool,
        frame: RenderRequest,
    ) {
        resolver.queued = Some(frame);
        resolver.start_queued(host, pool, &Mailbox::default());
    }

    /// The generation and clip kinds of the frame posted to `stage`, taking it.
    fn posted(stage: &Mailbox) -> Option<(u64, Vec<ClipKind>)> {
        let frame = stage.state.lock().unwrap().frame.take()?;
        Some((
            frame.request.generation,
            frame
                .request
                .scene
                .clips
                .into_iter()
                .map(|clip| clip.kind)
                .collect(),
        ))
    }

    #[test]
    fn out_of_order_results_resolve_each_frame_without_rendering_again() {
        let (mut resolver, mut host, pool, stage) = (
            ResolveState::default(),
            StubHost::default(),
            StubPool::new(4),
            Mailbox::default(),
        );
        start(&mut resolver, &mut host, &pool, request(1, &[1, 2]));
        start(&mut resolver, &mut host, &pool, request(2, &[3, 4]));
        assert_eq!(pool.submitted.get(), 4);

        // Frame 1's first clip, then frame 2's, then frame 1's last: nothing may be lost.
        resolver.collect(vec![pool.finish(1)], &mut host, &pool, &stage);
        resolver.collect(vec![pool.finish(3)], &mut host, &pool, &stage);
        assert_eq!(posted(&stage), None);
        resolver.collect(vec![pool.finish(2)], &mut host, &pool, &stage);
        assert_eq!(posted(&stage), Some((1, vec![output(1), output(2)])));
        resolver.collect(vec![pool.finish(4)], &mut host, &pool, &stage);
        assert_eq!(posted(&stage), Some((2, vec![output(3), output(4)])));
        assert_eq!(host.misses, 0);
        assert_eq!(
            resolver.ready.keys().collect::<Vec<_>>(),
            [] as [&SourceKey; 0]
        );
    }

    #[test]
    fn results_arriving_together_post_only_the_newest_frame() {
        let (mut resolver, mut host, pool, stage) = (
            ResolveState::default(),
            StubHost::default(),
            StubPool::new(4),
            Mailbox::default(),
        );
        start(&mut resolver, &mut host, &pool, request(1, &[1]));
        start(&mut resolver, &mut host, &pool, request(2, &[2]));
        let done = vec![pool.finish(2), pool.finish(1)];
        resolver.collect(done, &mut host, &pool, &stage);
        assert_eq!(posted(&stage), Some((2, vec![output(2)])));
        assert_eq!(host.misses, 0);
        assert_eq!(resolver.waiting.len(), 0);
        assert_eq!(resolver.ready.len(), 0);
    }

    #[test]
    fn a_failed_job_resolves_to_its_error_without_running_again() {
        let (mut resolver, mut host, pool, stage) = (
            ResolveState::default(),
            StubHost::default(),
            StubPool::new(2),
            Mailbox::default(),
        );
        start(&mut resolver, &mut host, &pool, request(1, &[1]));
        let (epoch, key, _) = pool.finish(1);
        resolver.collect(
            vec![(epoch, key, Err("trapped".into()))],
            &mut host,
            &pool,
            &stage,
        );
        assert_eq!(
            posted(&stage),
            Some((1, vec![ClipKind::Error("failed: trapped".into())]))
        );
        assert_eq!(host.misses, 0);
        assert_eq!(pool.submitted.get(), 1);
    }

    #[test]
    fn pooled_request_pools_playback_and_only_idle_seeks() {
        let (mut resolver, _host, _pool, _stage) = (
            ResolveState::default(),
            StubHost::default(),
            StubPool::new(4),
            Mailbox::default(),
        );
        let playback = request(1, &[1]);
        assert!(pooled_request(&playback, true, &resolver));
        assert!(!pooled_request(&playback, false, &resolver));
        let mut seek = request(2, &[]);
        seek.playback = false;
        assert!(
            pooled_request(&seek, true, &resolver),
            "idle pool pools a seek"
        );
        resolver.in_flight.insert(SourceKey::new(true, [1; 32]));
        assert!(
            !pooled_request(&seek, true, &resolver),
            "a busy pool keeps the seek inline"
        );
        resolver.in_flight.clear();
        resolver.queued = Some(request(3, &[]));
        assert!(!pooled_request(&seek, true, &resolver));
        resolver.queued = None;
        resolver.waiting.push(Waiting {
            request: request(4, &[]),
            keys: Vec::new(),
        });
        assert!(!pooled_request(&seek, true, &resolver));
    }

    #[test]
    fn an_idle_pool_resolves_a_seeks_plugins_in_parallel() {
        let (mut resolver, mut host, pool, stage) = (
            ResolveState::default(),
            StubHost::default(),
            StubPool::new(4),
            Mailbox::default(),
        );
        let mut seek = request(1, &[1, 2]);
        seek.playback = false;
        start(&mut resolver, &mut host, &pool, seek);
        // Both clips went to the pool; nothing rendered inline.
        assert_eq!(pool.submitted.get(), 2);
        assert_eq!(host.misses, 0);
        resolver.collect(vec![pool.finish(1)], &mut host, &pool, &stage);
        resolver.collect(vec![pool.finish(2)], &mut host, &pool, &stage);
        assert_eq!(posted(&stage), Some((1, vec![output(1), output(2)])));
        assert_eq!(host.misses, 0);
    }

    #[test]
    fn a_busy_pool_keeps_seeks_inline_and_drops_late_playback_results() {
        let (mut resolver, mut host, pool, stage) = (
            ResolveState::default(),
            StubHost::default(),
            StubPool::new(4),
            Mailbox::default(),
        );
        start(&mut resolver, &mut host, &pool, request(1, &[1]));
        let mut seek = request(2, &[2]);
        seek.playback = false;
        // A playback job is in flight, so the seek resolves inline.
        assert!(!pooled_request(&seek, true, &resolver));
        resolver.resolve_now(Some(&mut host), seek, &stage);
        assert_eq!(posted(&stage), Some((2, vec![output(2)])));
        assert_eq!(host.misses, 1);
        resolver.collect(vec![pool.finish(1)], &mut host, &pool, &stage);
        assert_eq!(
            posted(&stage),
            None,
            "the stale playback frame stays dropped"
        );
    }

    #[test]
    fn a_pooled_playback_frame_keeps_older_waiting_frames() {
        let (mut resolver, mut host, pool, stage) = (
            ResolveState::default(),
            StubHost::default(),
            StubPool::new(4),
            Mailbox::default(),
        );
        start(&mut resolver, &mut host, &pool, request(1, &[1]));
        // The pooled path for a playback frame queues it without superseding; frame 1
        // still posts once its plugin job finishes.
        resolver.queued = Some(request(2, &[2]));
        resolver.start_queued(&mut host, &pool, &stage);
        resolver.collect(vec![pool.finish(1)], &mut host, &pool, &stage);
        assert_eq!(posted(&stage), Some((1, vec![output(1)])));
    }

    #[test]
    fn a_pooled_seek_supersedes_older_waiting_frames() {
        let (mut resolver, mut host, pool, stage) = (
            ResolveState::default(),
            StubHost::default(),
            StubPool::new(4),
            Mailbox::default(),
        );
        start(&mut resolver, &mut host, &pool, request(1, &[1]));
        let mut seek = request(2, &[2]);
        seek.playback = false;
        // The pooled-seek branch in `resolve_loop` calls `supersede_waiting` defensively;
        // the real branch can never reach this state (`pooled_request` demands an empty
        // waiting set), so the test drives the call directly to pin the drop semantics.
        resolver.supersede_waiting();
        resolver.queued = Some(seek);
        resolver.start_queued(&mut host, &pool, &stage);
        resolver.prune();
        resolver.collect(vec![pool.finish(1)], &mut host, &pool, &stage);
        assert_eq!(posted(&stage), None, "the superseded frame never posts");
        resolver.collect(vec![pool.finish(2)], &mut host, &pool, &stage);
        assert_eq!(posted(&stage), Some((2, vec![output(2)])));
        assert_eq!(host.misses, 0);
    }

    #[test]
    fn a_seek_clears_waiting_frames_and_their_late_results() {
        let (mut resolver, mut host, pool, stage) = (
            ResolveState::default(),
            StubHost::default(),
            StubPool::new(2),
            Mailbox::default(),
        );
        start(&mut resolver, &mut host, &pool, request(1, &[1]));
        let mut seek = request(2, &[]);
        seek.playback = false;
        resolver.resolve_now(Some(&mut host), seek, &stage);
        assert_eq!(posted(&stage), Some((2, Vec::new())));
        assert_eq!(resolver.waiting.len(), 0);

        resolver.collect(vec![pool.finish(1)], &mut host, &pool, &stage);
        assert_eq!(posted(&stage), None);
        assert_eq!(resolver.ready.len(), 0);
    }

    #[test]
    fn an_epoch_reset_drops_late_results() {
        let (mut resolver, mut host, pool, stage) = (
            ResolveState::default(),
            StubHost::default(),
            StubPool::new(2),
            Mailbox::default(),
        );
        start(&mut resolver, &mut host, &pool, request(1, &[1]));
        let late = pool.finish(1);
        resolver.reset();
        resolver.collect(vec![late], &mut host, &pool, &stage);
        assert_eq!(posted(&stage), None);
        assert_eq!(resolver.ready.len(), 0);
        assert_eq!(resolver.in_flight.len(), 0);
    }

    #[test]
    fn a_queued_frame_starts_after_a_reset_without_a_new_request() {
        let (mut resolver, mut host, pool, stage) = (
            ResolveState::default(),
            StubHost::default(),
            StubPool::new(2),
            Mailbox::default(),
        );
        start(&mut resolver, &mut host, &pool, request(1, &[1, 2]));
        start(&mut resolver, &mut host, &pool, request(2, &[3, 4]));
        assert_eq!(pool.submitted.get(), 2);
        assert!(resolver.queued.is_some());

        resolver.reset();
        resolver.collect(Vec::new(), &mut host, &pool, &stage);
        assert!(resolver.queued.is_none());
        assert_eq!(pool.submitted.get(), 4);
        let done = vec![pool.finish(3), pool.finish(4)];
        resolver.collect(done, &mut host, &pool, &stage);
        assert_eq!(posted(&stage), Some((2, vec![output(3), output(4)])));
        assert_eq!(host.misses, 0);
    }
}
