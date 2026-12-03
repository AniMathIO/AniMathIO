use crate::{Backend, Error, Frame, FrameSource, ImageCache, ResourcePool, Size, check_size};
use animathio_core::{
    AssetId, ClipKind, Color as CoreColor, PathVerb, Scene, SceneClip, SceneTransition, StrokeCap,
    StrokeJoin, StrokeStyle, TextElement, Transform, TransitionKind, TransitionRole, VectorElement,
    VectorScene, WipeDirection,
};
use animathio_text_layout::{
    Align, MAX_FONT_SIZE, TextLayouter, block_offset,
    parley::{self, PositionedLayoutItem},
};
#[cfg(test)]
use std::collections::BTreeMap;
use std::sync::Arc;
use vello_cpu::{
    Glyph, Image, ImageSource, Level, PixelMetadata, Pixmap, RenderContext, RenderSettings,
    Resources,
    color::{AlphaColor, Srgb},
    kurbo::{Affine, BezPath, Cap, Join, Rect, Shape as _, Stroke},
    peniko::{ImageAlphaType, ImageSampler},
};

/// Single-threaded Vello CPU reference backend, with embedded fonts only.
#[derive(Default)]
pub struct CpuBackend {
    pub(crate) canvas: Size,
    /// The shared text layout (`animathio-text-layout`), the same one the plugin host's
    /// `text-layout` import runs.
    text: TextLayouter,
    /// Renderer resources reused across frames: `vello_cpu`'s glyph prep and atlas caches
    /// maintain bounded entries across renders, so text-heavy scenes reuse glyph work.
    resources: Resources,
    /// Decoded-image paints keyed by asset, LRU-bounded by both
    /// [`crate::IMAGE_PAINT_CACHE_ENTRIES`] and [`crate::IMAGE_PAINT_CACHE_BYTES`] of
    /// decoded pixels, and pruned whenever [`ResourcePool::gc`] drops an image.
    images: ImageCache<Arc<Pixmap>>,
}

/// Render settings shared by every CPU render: runtime-detected SIMD (`Level::fallback`
/// pinned the backend to `vello_cpu`'s scalar pipeline even on AVX2/NEON hardware) and a
/// single thread, matching the deterministic reference semantics.
fn render_settings() -> RenderSettings {
    RenderSettings {
        level: Level::try_detect().unwrap_or_else(Level::baseline),
        num_threads: 0,
    }
}

impl Backend for CpuBackend {
    fn render(
        &mut self,
        scene: &Scene,
        pool: &mut ResourcePool,
        video: &mut dyn FrameSource,
        size: Size,
    ) -> Result<Frame, Error> {
        self.canvas = fit_canvas(scene.canvas, size);
        self.images.prune(pool);
        let (width, height) = check_size(size)?;
        // Rebuild drawing state each frame. Only bounded immutable media/font caches persist.
        let mut ctx = RenderContext::new_with(width, height, render_settings());
        ctx.set_paint(color(scene.background));
        ctx.fill_rect(&Rect::new(0.0, 0.0, f64::from(width), f64::from(height)));
        let mut paired = vec![false; scene.clips.len()];
        for (index, clip) in scene.clips.iter().enumerate() {
            if paired[index] {
                continue;
            }
            // Both sides of a transition are blended into one layer before compositing.
            if let Some(state) = clip.transition
                && let Some(partner) = scene.clips.iter().enumerate().position(|(j, other)| {
                    j != index
                        && other
                            .transition
                            .is_some_and(|o| o.id == state.id && o.role != state.role)
                })
            {
                paired[partner] = true;
                let (outgoing, incoming) = match state.role {
                    TransitionRole::Outgoing => (clip, &scene.clips[partner]),
                    TransitionRole::Incoming => (&scene.clips[partner], clip),
                };
                self.draw_transition(&mut ctx, state, outgoing, incoming, pool, video, size)?;
                continue;
            }
            if matches!(clip.kind, ClipKind::Audio(_)) || clip.transform.opacity == 0.0 {
                continue;
            }
            // Singular transforms have no visible area and cannot be inverted for image paints.
            if clip.transform.scale_x == 0.0 || clip.transform.scale_y == 0.0 {
                continue;
            }
            // Vector scenes are already in canvas pixel coordinates, so they use a
            // pixel-space transform instead of the unit-square transform used by media
            // and normalized vector scenes.
            let transform = match &clip.kind {
                ClipKind::Vector(scene)
                    if scene.coordinate_space == animathio_core::CoordinateSpace::Canvas =>
                {
                    pixel_transform(clip.transform, size)?
                }
                _ => unit_transform(clip.transform, size)?,
            };
            ctx.set_transform(transform);
            if pool.runs_effects(clip) {
                // Rasterize the clip into its own layer, apply the effect chain
                // there, then composite. Effects must not see other clips.
                let mut layer = self.render_effect_layer(clip, pool, video, size, transform)?;
                crate::effects::apply_chain(&mut layer, clip, pool)?;
                ctx.set_transform(Affine::IDENTITY);
                #[allow(clippy::cast_possible_truncation)] // Core validates opacity in [0, 1].
                ctx.push_opacity_layer(clip.transform.opacity as f32);
                composite_layer(&mut ctx, layer)?;
                ctx.pop_layer();
            } else {
                #[allow(clippy::cast_possible_truncation)] // Core validates opacity in [0, 1].
                ctx.push_opacity_layer(clip.transform.opacity as f32);
                self.draw_clip(&mut ctx, size, clip, pool, video)?;
                ctx.pop_layer();
            }
        }
        ctx.flush();
        let mut target = Pixmap::new(width, height);
        ctx.render(&mut target, &mut self.resources);
        Ok(Frame {
            size,
            pixels: target.take_rgba8(ImageAlphaType::Alpha),
        })
    }
}

/// One shaped glyph run: font, pixel size and `(glyph id, x, y)` positions.
pub(crate) struct ShapedRun {
    pub(crate) font: parley::FontData,
    pub(crate) font_size: f32,
    pub(crate) glyphs: Vec<(u32, f32, f32)>,
}

/// Every glyph run of a laid-out block, in layout order, uncentred.
fn runs_of(layout: &parley::Layout<()>) -> Vec<ShapedRun> {
    let mut runs = Vec::new();
    for line in layout.lines() {
        for item in line.items() {
            if let PositionedLayoutItem::GlyphRun(run) = item {
                runs.push(ShapedRun {
                    font: run.run().font().clone(),
                    font_size: run.run().font_size(),
                    glyphs: run.positioned_glyphs().map(|g| (g.id, g.x, g.y)).collect(),
                });
            }
        }
    }
    runs
}

/// Convert a normalized drawing font size into pixels.
pub(crate) fn relative_text_pixel_size(font_size: f64, size: Size) -> Result<f64, Error> {
    let font_size = font_size * f64::from(size.1);
    if !font_size.is_finite() || font_size <= 0.0 || font_size > f64::from(MAX_FONT_SIZE) {
        return Err(Error::Invalid("invalid scene font size"));
    }
    Ok(font_size)
}

pub(crate) fn check_vector_font_size(font_size: f64) -> Result<(), Error> {
    if !font_size.is_finite() || font_size <= 0.0 || font_size > f64::from(MAX_FONT_SIZE) {
        return Err(Error::Invalid("invalid scene font size"));
    }
    Ok(())
}

fn color(value: [u8; 4]) -> AlphaColor<Srgb> {
    AlphaColor::from_rgba8(value[0], value[1], value[2], value[3])
}

pub(crate) fn unit_transform(t: Transform, size: Size) -> Result<Affine, Error> {
    if !transform_valid(t) {
        return Err(Error::Invalid("invalid scene transform"));
    }
    let width = f64::from(size.0);
    let height = f64::from(size.1);
    let transform = Affine::translate((t.x * width, t.y * height))
        * Affine::rotate(t.rotation)
        * Affine::scale_non_uniform(t.scale_x * width, t.scale_y * height)
        * Affine::translate((-0.5, -0.5));
    finite_transform(transform)
}

/// Transform for resolved vector scenes, whose coordinates are already canvas pixels.
/// The default transform (x/y = 0.5, scale 1) is the identity: content is anchored at the
/// canvas center. Position, rotation and scale otherwise behave like other clip kinds.
pub(crate) fn pixel_transform(t: Transform, size: Size) -> Result<Affine, Error> {
    if !transform_valid(t) {
        return Err(Error::Invalid("invalid scene transform"));
    }
    let width = f64::from(size.0);
    let height = f64::from(size.1);
    let transform = Affine::translate((t.x * width, t.y * height))
        * Affine::rotate(t.rotation)
        * Affine::scale_non_uniform(t.scale_x, t.scale_y)
        * Affine::translate((-0.5 * width, -0.5 * height));
    finite_transform(transform)
}

fn transform_valid(t: Transform) -> bool {
    [t.x, t.y, t.scale_x, t.scale_y, t.rotation, t.opacity]
        .iter()
        .all(|v| v.is_finite())
        && (0.0..=1.0).contains(&t.opacity)
}

fn finite_transform(transform: Affine) -> Result<Affine, Error> {
    if !transform.as_coeffs().iter().all(|c| c.is_finite()) {
        return Err(Error::Invalid("scene transform overflow"));
    }
    Ok(transform)
}

fn color_core(value: CoreColor) -> AlphaColor<Srgb> {
    color([value.r, value.g, value.b, value.a])
}

pub(crate) fn vector_path(path: &[PathVerb]) -> BezPath {
    let mut bez = BezPath::new();
    for verb in path {
        match *verb {
            PathVerb::MoveTo(p) => bez.move_to((p.x, p.y)),
            PathVerb::LineTo(p) => bez.line_to((p.x, p.y)),
            PathVerb::QuadTo(c, to) => bez.quad_to((c.x, c.y), (to.x, to.y)),
            PathVerb::CubicTo(c1, c2, to) => {
                bez.curve_to((c1.x, c1.y), (c2.x, c2.y), (to.x, to.y));
            }
            PathVerb::Close => bez.close_path(),
        }
    }
    bez
}

pub(crate) fn vector_stroke(style: &StrokeStyle) -> Stroke {
    let cap = match style.cap {
        StrokeCap::Butt => Cap::Butt,
        StrokeCap::Round => Cap::Round,
        StrokeCap::Square => Cap::Square,
    };
    let join = match style.join {
        StrokeJoin::Miter => Join::Miter,
        StrokeJoin::Round => Join::Round,
        StrokeJoin::Bevel => Join::Bevel,
    };
    Stroke::new(style.width).with_join(join).with_caps(cap)
}

fn transparent(size: Size) -> Frame {
    Frame {
        size,
        pixels: vec![0; size.0 as usize * size.1 as usize * 4],
    }
}

/// Move `frame.pixels` into a premultiplied Vello pixmap without copying when its
/// capacity is 4-byte aligned (falling back to an exact copy only when required by
/// `vello_cpu`'s `bytemuck::try_cast_vec` invariant).
fn into_pixmap(frame: Frame, width: u16, height: u16) -> Pixmap {
    let pixels = if frame.pixels.capacity().is_multiple_of(4) {
        frame.pixels
    } else {
        frame.pixels.as_slice().to_vec()
    };
    Pixmap::from_parts(
        pixels,
        width,
        height,
        PixelMetadata::new(ImageAlphaType::Alpha, true),
    )
}

/// Composite one canvas-sized layer over the current context, consuming its buffer
/// without a full-resolution copy.
fn composite_layer(ctx: &mut RenderContext, frame: Frame) -> Result<(), Error> {
    frame.validate()?;
    let (width, height) = check_size(frame.size)?;
    let pixmap = into_pixmap(frame, width, height);
    ctx.set_paint(Image {
        image: ImageSource::Pixmap(Arc::new(pixmap)),
        sampler: ImageSampler::default(),
    });
    ctx.set_paint_transform(Affine::IDENTITY);
    ctx.fill_rect(&Rect::new(0.0, 0.0, f64::from(width), f64::from(height)));
    ctx.set_paint_transform(Affine::IDENTITY);
    Ok(())
}

/// Draw one owned decoded frame (video and multi-tap mixes): the pixel vector is
/// consumed directly, so the frame is not copied a second time before painting.
fn draw_owned_image(
    ctx: &mut RenderContext,
    frame: Frame,
    clip: &SceneClip,
    size: Size,
) -> Result<(), Error> {
    frame.validate()?;
    let (width, height) = check_size(frame.size)?;
    let pixmap = Arc::new(into_pixmap(frame, width, height));
    draw_pixmap(
        ctx,
        (u32::from(width), u32::from(height)),
        pixmap,
        clip,
        size,
    );
    Ok(())
}

/// Place a premultiplied pixmap in the clip's unit-square fit rectangle.
fn draw_pixmap(
    ctx: &mut RenderContext,
    frame_size: Size,
    pixmap: Arc<Pixmap>,
    clip: &SceneClip,
    size: Size,
) {
    let (width, height) = (frame_size.0, frame_size.1);
    ctx.set_paint(Image {
        image: ImageSource::Pixmap(pixmap),
        sampler: ImageSampler::default(),
    });
    let (x, y, w, h) = media_fit_rect(clip, size, frame_size);
    ctx.set_paint_transform(
        Affine::translate((x, y))
            * Affine::scale_non_uniform(w / f64::from(width), h / f64::from(height)),
    );
    ctx.fill_rect(&Rect::new(
        x.max(0.),
        y.max(0.),
        (x + w).min(1.),
        (y + h).min(1.),
    ));
    ctx.set_paint_transform(Affine::IDENTITY);
}

impl CpuBackend {
    /// Draw a decoded image clip, reusing the cached paint when the resource pool
    /// hands back the same decoded frame (it does for every frame of a still image).
    fn draw_cached_image(
        &mut self,
        ctx: &mut RenderContext,
        pool: &mut ResourcePool,
        id: &AssetId,
        clip: &SceneClip,
        size: Size,
    ) -> Result<(), Error> {
        let frame = pool.image(id)?;
        frame.validate()?;
        let pixmap = self.images.get_or_insert_with(id, &frame, |frame| {
            let (width, height) = check_size(frame.size)?;
            Ok(Arc::new(Pixmap::from_parts(
                frame.pixels.clone(),
                width,
                height,
                PixelMetadata::new(ImageAlphaType::Alpha, true),
            )))
        })?;
        draw_pixmap(ctx, frame.size, pixmap, clip, size);
        Ok(())
    }

    fn draw_clip(
        &mut self,
        ctx: &mut RenderContext,
        size: Size,
        clip: &SceneClip,
        pool: &mut ResourcePool,
        video: &mut dyn FrameSource,
    ) -> Result<(), Error> {
        // Aspect fitting follows the physical render target, including rounded
        // preview sizes; only native pixels need the project's full resolution.
        let fit = if clip.fit == animathio_core::Fit::Original {
            self.canvas
        } else {
            size
        };
        match &clip.kind {
            ClipKind::Image(id) => {
                self.draw_cached_image(ctx, pool, id, clip, fit)?;
            }
            ClipKind::Video(id) => {
                if let Some(frame) = crate::video_frame(video, id, clip) {
                    draw_owned_image(ctx, frame, clip, fit)?;
                } else {
                    self.placeholder(
                        ctx,
                        size,
                        &format!("VIDEO {}\n{} ticks", &id.as_str()[..8], clip.source_time.0),
                    )?;
                }
            }
            ClipKind::Plugin { plugin_id, .. } => {
                self.placeholder(ctx, size, &format!("PLUGIN\n{plugin_id}"))?;
            }
            ClipKind::Raster(raster) => {
                let (width, height) = check_size(raster.size())?;
                // The CPU sampler needs owned premultiplied pixels. Copy directly
                // into that buffer from the plugin's shared straight-alpha pixels.
                let pixmap = Pixmap::from_parts(
                    raster.pixels().to_vec(),
                    width,
                    height,
                    PixelMetadata::new(ImageAlphaType::Alpha, true),
                );
                draw_pixmap(ctx, raster.size(), Arc::new(pixmap), clip, fit);
            }
            ClipKind::Vector(scene) => {
                self.vector_scene(ctx, size, scene)?;
            }
            ClipKind::Error(message) => {
                self.placeholder(ctx, size, &format!("ERROR\n{message}"))?;
            }
            ClipKind::Audio(_) => {}
        }
        Ok(())
    }

    /// Rasterize one clip with its effects and opacity into a canvas-sized layer.
    fn clip_layer(
        &mut self,
        clip: &SceneClip,
        pool: &mut ResourcePool,
        video: &mut dyn FrameSource,
        size: Size,
    ) -> Result<Frame, Error> {
        if matches!(clip.kind, ClipKind::Audio(_))
            || clip.transform.opacity == 0.0
            || clip.transform.scale_x == 0.0
            || clip.transform.scale_y == 0.0
        {
            return Ok(transparent(size));
        }
        let transform = match &clip.kind {
            ClipKind::Vector(scene)
                if scene.coordinate_space == animathio_core::CoordinateSpace::Canvas =>
            {
                pixel_transform(clip.transform, size)?
            }
            _ => unit_transform(clip.transform, size)?,
        };
        let mut layer = self.render_effect_layer(clip, pool, video, size, transform)?;
        crate::effects::apply_chain(&mut layer, clip, pool)?;
        crate::transition::fade(&mut layer, clip.transform.opacity);
        Ok(layer)
    }

    /// Composite a transition: opacity blend for dissolves, a solid black or white
    /// intermediate for dips, and a rectangular clip mask for wipes.
    #[allow(clippy::too_many_arguments)]
    fn draw_transition(
        &mut self,
        ctx: &mut RenderContext,
        state: SceneTransition,
        outgoing: &SceneClip,
        incoming: &SceneClip,
        pool: &mut ResourcePool,
        video: &mut dyn FrameSource,
        size: Size,
    ) -> Result<(), Error> {
        use crate::transition::{mix, solid};
        let from = self.clip_layer(outgoing, pool, video, size)?;
        let to = self.clip_layer(incoming, pool, video, size)?;
        let p = state.progress;
        ctx.set_transform(Affine::IDENTITY);
        match state.kind {
            TransitionKind::CrossDissolve => composite_layer(ctx, mix(&from, &to, p))?,
            TransitionKind::DipToBlack | TransitionKind::DipToWhite => {
                let level = if state.kind == TransitionKind::DipToBlack {
                    0
                } else {
                    255
                };
                let middle = solid(size, level);
                let blended = if p < 0.5 {
                    mix(&from, &middle, p * 2.0)
                } else {
                    mix(&middle, &to, p * 2.0 - 1.0)
                };
                composite_layer(ctx, blended)?;
            }
            TransitionKind::Wipe { direction } => {
                let (w, h) = (f64::from(size.0), f64::from(size.1));
                let mask = match direction {
                    WipeDirection::LeftToRight => Rect::new(0.0, 0.0, p * w, h),
                    WipeDirection::RightToLeft => Rect::new((1.0 - p) * w, 0.0, w, h),
                    WipeDirection::TopToBottom => Rect::new(0.0, 0.0, w, p * h),
                    WipeDirection::BottomToTop => Rect::new(0.0, (1.0 - p) * h, w, h),
                };
                let inverse = match direction {
                    WipeDirection::LeftToRight => Rect::new(p * w, 0.0, w, h),
                    WipeDirection::RightToLeft => Rect::new(0.0, 0.0, (1.0 - p) * w, h),
                    WipeDirection::TopToBottom => Rect::new(0.0, p * h, w, h),
                    WipeDirection::BottomToTop => Rect::new(0.0, 0.0, w, (1.0 - p) * h),
                };
                ctx.push_clip_layer(&inverse.to_path(0.1));
                composite_layer(ctx, from)?;
                ctx.pop_layer();
                ctx.push_clip_layer(&mask.to_path(0.1));
                composite_layer(ctx, to)?;
                ctx.pop_layer();
            }
        }
        Ok(())
    }

    /// Render one clip into its own canvas-sized layer. Shared with the GPU backend
    /// so effect chains rasterize the same clip content on the CPU.
    pub(crate) fn render_effect_layer(
        &mut self,
        clip: &SceneClip,
        pool: &mut ResourcePool,
        video: &mut dyn FrameSource,
        size: Size,
        transform: Affine,
    ) -> Result<Frame, Error> {
        self.images.prune(pool);
        let (width, height) = check_size(size)?;
        let mut ctx = RenderContext::new_with(width, height, render_settings());
        ctx.set_transform(transform);
        self.draw_clip(&mut ctx, size, clip, pool, video)?;
        ctx.flush();
        let mut target = Pixmap::new(width, height);
        ctx.render(&mut target, &mut self.resources);
        Ok(Frame {
            size,
            pixels: target.take_rgba8(ImageAlphaType::Alpha),
        })
    }

    /// The checkerboard placeholder frame the media pool shows for undecodable video.
    pub(crate) fn placeholder_frame(
        &mut self,
        asset: &animathio_core::AssetId,
        time: animathio_core::Time,
    ) -> Result<Frame, Error> {
        let size = (320, 180);
        let mut ctx = RenderContext::new_with(320, 180, render_settings());
        ctx.set_transform(unit_transform(Transform::default(), size)?);
        self.placeholder(
            &mut ctx,
            size,
            &format!("VIDEO {}\n{} ticks", &asset.as_str()[..8], time.0),
        )?;
        ctx.flush();
        let mut target = Pixmap::new(320, 180);
        ctx.render(&mut target, &mut self.resources);
        Ok(Frame {
            size,
            pixels: target.take_rgba8(ImageAlphaType::Alpha),
        })
    }

    /// Shape `text` with the embedded font. Shared by the CPU and GPU backends so both
    /// position identical glyphs.
    #[cfg(feature = "gpu")]
    pub(crate) fn shape(
        &mut self,
        text: &str,
        font_size: f32,
        size: Size,
    ) -> Result<Vec<ShapedRun>, Error> {
        self.shape_aligned(text, font_size, size, animathio_core::TextAlignment::Left)
    }

    /// Shape `text` with the embedded font for the GPU backend's text path.
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    pub(crate) fn shape_aligned(
        &mut self,
        text: &str,
        font_size: f32,
        size: Size,
        align: animathio_core::TextAlignment,
    ) -> Result<Vec<ShapedRun>, Error> {
        let layout = self.layout_text(text, font_size, size, align)?;
        Ok(runs_of(&layout))
    }

    /// The `(glyph id, x, y)` of every glyph this backend draws for a normalized text
    /// run of `text` at `font_size` pixels on a `size` canvas, in layout order and canvas
    /// pixels. The plugin host's ABI 1.3 `text-layout` import must place the same glyphs;
    /// its tests compare against this.
    pub fn text_glyphs(
        &mut self,
        text: &str,
        font_size: f32,
        size: Size,
        align: animathio_core::TextAlignment,
    ) -> Result<Vec<(u32, f32, f32)>, Error> {
        Ok(self
            .shape_centered(text, font_size, size, align)?
            .into_iter()
            .flat_map(|run| run.glyphs)
            .collect())
    }

    /// Shape `text` like [`Self::shape_aligned`], then shift every glyph so the centre of
    /// the laid-out block (widest line by line stack height) sits at the centre of the
    /// canvas-sized clip box. Alignment still decides how lines sit relative to each
    /// other. This makes the clip transform position the middle of the text, like it
    /// does for media, shapes and graphs.
    pub(crate) fn shape_centered(
        &mut self,
        text: &str,
        font_size: f32,
        size: Size,
        align: animathio_core::TextAlignment,
    ) -> Result<Vec<ShapedRun>, Error> {
        let layout = self.layout_text(text, font_size, size, align)?;
        #[allow(clippy::cast_precision_loss)] // Canvas sizes are far below 2^24.
        let (dx, dy) = block_offset(&layout, (size.0 as f32, size.1 as f32));
        let mut runs = runs_of(&layout);
        for glyph in runs.iter_mut().flat_map(|run| run.glyphs.iter_mut()) {
            glyph.1 += dx;
            glyph.2 += dy;
        }
        Ok(runs)
    }

    fn layout_text(
        &mut self,
        value: &str,
        font_size: f32,
        size: Size,
        align: animathio_core::TextAlignment,
    ) -> Result<parley::Layout<()>, Error> {
        let width = f32::from(check_size(size)?.0);
        Ok(self.text.layout(
            value,
            font_size,
            width,
            match align {
                animathio_core::TextAlignment::Left => Align::Left,
                animathio_core::TextAlignment::Center => Align::Center,
                animathio_core::TextAlignment::Right => Align::Right,
            },
        ))
    }

    /// Draw a plain text run (placeholder labels).
    fn text(
        &mut self,
        ctx: &mut RenderContext,
        size: Size,
        value: &str,
        font_size: f64,
        fill: [u8; 4],
    ) -> Result<(), Error> {
        self.normalized_text(
            ctx,
            size,
            &TextElement {
                text: value.into(),
                font_size,
                x: 0.0,
                y: 0.0,
                color: CoreColor::rgba(fill[0], fill[1], fill[2], fill[3]),
                align: animathio_core::TextAlignment::Left,
            },
            false,
        )
    }

    /// Draw normalized-space text: shape with the shared layouter, scale into the clip box.
    #[allow(clippy::cast_possible_truncation)] // Bounded by `relative_text_pixel_size`.
    fn normalized_text(
        &mut self,
        ctx: &mut RenderContext,
        size: Size,
        text: &TextElement,
        centered: bool,
    ) -> Result<(), Error> {
        let font_size = relative_text_pixel_size(text.font_size, size)?;
        let runs = if centered {
            self.shape_centered(&text.text, font_size as f32, size, text.align)?
        } else {
            self.shape_aligned(&text.text, font_size as f32, size, text.align)?
        };
        let unit = *ctx.transform();
        ctx.set_transform(
            unit * Affine::scale_non_uniform(1.0 / f64::from(size.0), 1.0 / f64::from(size.1)),
        );
        ctx.set_paint(color_core(text.color));
        self.fill_runs(ctx, &runs)?;
        ctx.set_transform(unit);
        Ok(())
    }

    fn vector_scene(
        &mut self,
        ctx: &mut RenderContext,
        size: Size,
        scene: &VectorScene,
    ) -> Result<(), Error> {
        for element in &scene.elements {
            match element {
                VectorElement::FillPath { path, color } => {
                    ctx.set_paint(color_core(*color));
                    ctx.fill_path(&vector_path(path));
                }
                VectorElement::StrokePath { path, style } => {
                    ctx.set_paint(color_core(style.color));
                    ctx.set_stroke(vector_stroke(style));
                    ctx.stroke_path(&vector_path(path));
                }
                VectorElement::TextRun(text) => {
                    if scene.coordinate_space == animathio_core::CoordinateSpace::Normalized {
                        let t = *ctx.transform();
                        ctx.set_transform(t * Affine::translate((text.x, text.y)));
                        self.normalized_text(ctx, size, text, true)?;
                        ctx.set_transform(t);
                    } else {
                        self.vector_text(ctx, size, text)?;
                    }
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::cast_possible_truncation)] // Pixel-space font dimensions are bounded below.
    fn vector_text(
        &mut self,
        ctx: &mut RenderContext,
        size: Size,
        text: &TextElement,
    ) -> Result<(), Error> {
        check_vector_font_size(text.font_size)?;
        let runs = self.shape_aligned(&text.text, text.font_size as f32, size, text.align)?;
        let unit = *ctx.transform();
        ctx.set_transform(unit * Affine::translate((text.x, text.y)));
        ctx.set_paint(color_core(text.color));
        self.fill_runs(ctx, &runs)?;
        ctx.set_transform(unit);
        Ok(())
    }

    /// The checkerboard placeholder for media the CPU backend cannot decode.
    fn placeholder(
        &mut self,
        ctx: &mut RenderContext,
        size: Size,
        label: &str,
    ) -> Result<(), Error> {
        for y in 0..6 {
            for x in 0..10 {
                let shade = if (x + y) % 2 == 0 { 70 } else { 110 };
                ctx.set_paint(color([shade, shade, shade, 255]));
                ctx.fill_rect(&Rect::new(
                    f64::from(x) / 10.0,
                    f64::from(y) / 6.0,
                    f64::from(x + 1) / 10.0,
                    f64::from(y + 1) / 6.0,
                ));
            }
        }
        ctx.set_paint(color([0, 0, 0, 200]));
        ctx.fill_rect(&Rect::new(0.0, 0.25, 1.0, 0.75));
        let unit = *ctx.transform();
        ctx.set_transform(unit * Affine::translate((0.04, 0.3)));
        self.text(ctx, size, label, 0.12, [255; 4])?;
        ctx.set_transform(unit);
        Ok(())
    }

    /// Fill shaped glyph runs, keeping rasterized glyphs in the reused `Resources`.
    fn fill_runs(&mut self, ctx: &mut RenderContext, runs: &[ShapedRun]) -> Result<(), Error> {
        for run in runs {
            ctx.glyph_run(&mut self.resources, &run.font)
                .font_size(run.font_size)
                .hint(false)
                .fill_glyphs(run.glyphs.iter().map(|&(id, x, y)| Glyph { id, x, y }))
                .map_err(|e| Error::Glyph(e.to_string()))?;
        }
        Ok(())
    }
}

/// The project resolution defines pixel-sized fit; render size is only a fallback.
pub(crate) fn fit_canvas(canvas: Size, output: Size) -> Size {
    if canvas.0 == 0 || canvas.1 == 0 {
        output
    } else {
        canvas
    }
}

/// Unit-square placement shared by CPU and GPU; both crop to the clip frame.
pub(crate) fn media_fit_rect(clip: &SceneClip, canvas: Size, source: Size) -> (f64, f64, f64, f64) {
    let [x, y, w, h] = clip.fit.rect(source, canvas, clip.transform);
    (x, y, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IMAGE_PAINT_CACHE_ENTRIES;
    use animathio_core::{ClipId, Fit, Project, Time, TrackId};

    fn png_bytes(seed: u8) -> Vec<u8> {
        let frame = Frame {
            size: (8, 8),
            pixels: vec![seed; 8 * 8 * 4],
        };
        let mut bytes = Vec::new();
        frame.write_png(&mut bytes).expect("encode png");
        bytes
    }

    fn image_scene(id: AssetId) -> Scene {
        Scene {
            canvas: (64, 64),
            background: [0, 0, 0, 255],
            clips: vec![SceneClip {
                track: TrackId(0),
                id: ClipId(0),
                kind: ClipKind::Image(id),
                source_time: Time(0),
                source_taps: Vec::new(),
                transform: Transform::default(),
                fit: Fit::Stretch,
                params: BTreeMap::new(),
                effects: Vec::new(),
                transition: None,
            }],
        }
    }

    #[test]
    fn image_cache_evicts_lru_and_prunes_gc_entries() {
        let mut backend = CpuBackend::default();
        let mut pool = ResourcePool::default();
        let mut video = crate::PlaceholderFrameSource::default();
        let ids: Vec<AssetId> = (0..=IMAGE_PAINT_CACHE_ENTRIES)
            .map(|i| pool.add(png_bytes(u8::try_from(i).expect("small"))))
            .collect();
        // Fill the cache in insertion order; `ids[0]` is oldest.
        for id in &ids[..IMAGE_PAINT_CACHE_ENTRIES] {
            backend
                .render(&image_scene(id.clone()), &mut pool, &mut video, (64, 64))
                .expect("render");
        }
        assert_eq!(backend.images.len(), IMAGE_PAINT_CACHE_ENTRIES);
        // Touch `ids[0]` so `ids[1]` becomes the least-recently-used entry,
        // independent of BLAKE3 `AssetId` sort order.
        backend
            .render(
                &image_scene(ids[0].clone()),
                &mut pool,
                &mut video,
                (64, 64),
            )
            .expect("touch oldest");
        backend
            .render(
                &image_scene(ids[IMAGE_PAINT_CACHE_ENTRIES].clone()),
                &mut pool,
                &mut video,
                (64, 64),
            )
            .expect("insert one past cap");
        assert_eq!(backend.images.len(), IMAGE_PAINT_CACHE_ENTRIES);
        assert!(backend.images.entries.contains_key(&ids[0]));
        assert!(!backend.images.entries.contains_key(&ids[1]));

        let weak = Arc::downgrade(&pool.image(&ids[0]).expect("decoded"));
        pool.gc(&Project::default());
        assert_eq!(weak.strong_count(), 0, "backend must not keep Frame alive");
        backend
            .render(&Scene::default(), &mut pool, &mut video, (64, 64))
            .expect("render after gc");
        assert_eq!(backend.images.len(), 0, "gc'd image paints must be pruned");
        assert_eq!(backend.images.bytes(), 0);
    }

    #[test]
    fn image_cache_evicts_by_byte_budget_and_bypasses_oversized_images() {
        const ENTRY_BYTES: usize = 64 * 64 * 4; // 16 KiB per image
        const BYTE_BUDGET: usize = ENTRY_BYTES * 3; // 48 KiB (well below 32 entries)
        let mut backend = CpuBackend {
            images: ImageCache::with_limits(IMAGE_PAINT_CACHE_ENTRIES, BYTE_BUDGET),
            ..CpuBackend::default()
        };
        let mut pool = ResourcePool::default();
        let mut video = crate::PlaceholderFrameSource::default();

        let sized_png = |pool: &mut ResourcePool, seed: u8, width: u32, height: u32| {
            let frame = Frame {
                size: (width, height),
                pixels: vec![seed; width as usize * height as usize * 4],
            };
            let mut bytes = Vec::new();
            frame.write_png(&mut bytes).expect("encode png");
            pool.add(bytes)
        };

        // Render 8 distinct 16 KiB images: count stays under 32, but total decoded
        // bytes (128 KiB) exceed the 48 KiB budget, so older entries must be evicted.
        let ids: Vec<AssetId> = (0..8)
            .map(|i| sized_png(&mut pool, u8::try_from(i).expect("small"), 64, 64))
            .collect();
        for id in &ids {
            backend
                .render(&image_scene(id.clone()), &mut pool, &mut video, (64, 64))
                .expect("render");
            assert!(
                backend.images.bytes() <= BYTE_BUDGET,
                "retained bytes {} exceeded budget {}",
                backend.images.bytes(),
                BYTE_BUDGET
            );
        }
        assert_eq!(backend.images.len(), 3);
        assert_eq!(backend.images.bytes(), BYTE_BUDGET);
        assert!(backend.images.entries.contains_key(&ids[5]));
        assert!(backend.images.entries.contains_key(&ids[6]));
        assert!(backend.images.entries.contains_key(&ids[7]));

        // Touch `ids[5]` (oldest of the 3), then render an oversized 64 KiB image
        // (128x128 > 48 KiB budget): it renders cleanly without entering the cache
        // and without evicting existing entries.
        backend
            .render(
                &image_scene(ids[5].clone()),
                &mut pool,
                &mut video,
                (64, 64),
            )
            .expect("touch oldest");
        let oversized = sized_png(&mut pool, 250, 128, 128);
        backend
            .render(
                &image_scene(oversized.clone()),
                &mut pool,
                &mut video,
                (64, 64),
            )
            .expect("render oversized");
        assert!(
            !backend.images.entries.contains_key(&oversized),
            "oversized image must bypass the cache"
        );
        assert_eq!(backend.images.len(), 3);
        assert_eq!(backend.images.bytes(), BYTE_BUDGET);
        assert!(backend.images.entries.contains_key(&ids[5]));
        assert!(backend.images.entries.contains_key(&ids[6]));
        assert!(backend.images.entries.contains_key(&ids[7]));

        // Rendering another normal-sized image evicts `ids[6]` (now LRU) and keeps
        // `ids[5]`, `ids[7]`, and the new entry within the byte budget.
        let extra = sized_png(&mut pool, 99, 64, 64);
        backend
            .render(&image_scene(extra.clone()), &mut pool, &mut video, (64, 64))
            .expect("render extra");
        assert_eq!(backend.images.len(), 3);
        assert_eq!(backend.images.bytes(), BYTE_BUDGET);
        assert!(backend.images.entries.contains_key(&ids[5]));
        assert!(!backend.images.entries.contains_key(&ids[6]));
        assert!(backend.images.entries.contains_key(&ids[7]));
        assert!(backend.images.entries.contains_key(&extra));
    }
}
