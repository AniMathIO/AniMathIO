//! Transient raster frames produced at render time by raster-source plugins.

use std::sync::Arc;

/// Largest raster frame, in pixels (32 Mpx, the renderer's frame limit).
pub const MAX_RASTER_PIXELS: u64 = 32 * 1024 * 1024;

/// Row-major, tightly packed, straight-alpha sRGB RGBA8 pixels.
///
/// The pixels are shared, so cloning a resolved scene never copies them. A frame is
/// only ever created while resolving a scene for rendering; projects never store one
/// (see [`crate::ClipKind::Raster`]).
#[derive(Clone, PartialEq, Eq)]
pub struct RasterFrame {
    width: u32,
    height: u32,
    pixels: Arc<[u8]>,
}

/// Dimensions only: the pixel buffer can be tens of MiB and is useless in logs.
impl std::fmt::Debug for RasterFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RasterFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl RasterFrame {
    /// Wrap `pixels` after checking that both dimensions are positive, the frame holds at
    /// most [`MAX_RASTER_PIXELS`] and the buffer is exactly `width * height * 4` bytes.
    pub fn new(
        width: u32,
        height: u32,
        pixels: impl Into<Arc<[u8]>>,
    ) -> Result<Self, crate::Error> {
        let pixels = pixels.into();
        let count = u64::from(width) * u64::from(height);
        if width == 0 || height == 0 {
            return Err(crate::invalid("raster frame must not be empty"));
        }
        if count > MAX_RASTER_PIXELS {
            return Err(crate::invalid("raster frame exceeds 33554432 pixels"));
        }
        if pixels.len() as u64 != count * 4 {
            return Err(crate::invalid(
                "raster frame buffer is not width * height * 4 bytes",
            ));
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    /// Width in pixels (positive).
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels (positive).
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// `(width, height)` in pixels.
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// The RGBA8 bytes, `width * height * 4` long.
    #[must_use]
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// The shared pixel buffer.
    #[must_use]
    pub fn shared_pixels(&self) -> &Arc<[u8]> {
        &self.pixels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_checks_dimensions_and_length() {
        assert!(RasterFrame::new(2, 1, vec![0; 8]).is_ok());
        assert!(RasterFrame::new(0, 1, Vec::new()).is_err());
        assert!(RasterFrame::new(2, 1, vec![0; 7]).is_err());
        assert!(RasterFrame::new(8192, 8192, Vec::new()).is_err());
    }

    #[test]
    fn projects_never_store_or_serialize_raster_frames() {
        use crate::{Clip, ClipId, ClipKind, Command, Project, Time, TimeRange, Track, TrackId};
        let mut project = Project::default();
        Command::AddTrack {
            track: Track::new(TrackId(0), "A"),
            index: 0,
        }
        .apply(&mut project)
        .unwrap();
        let kind = ClipKind::Raster(RasterFrame::new(1, 1, vec![0; 4]).unwrap());
        assert!(serde_json::to_string(&kind).is_err());
        let added = Command::AddClip {
            track: TrackId(0),
            clip: Clip::new(ClipId(1), kind, TimeRange::new(Time(0), Time(10)).unwrap()),
        }
        .apply(&mut project);
        assert!(added.is_err());
        assert!(serde_json::from_str::<ClipKind>(r#"{"Raster":null}"#).is_err());
    }
}
