//! Plain project data, exact timeline arithmetic, reversible edits and pure evaluation.
//! No decoder, filesystem, GPU or UI resources belong in this crate.
mod asset_bytes;
mod command;
mod effects;
mod keyframes;
mod marker;
mod model;
mod params;
mod raster;
mod speed;
mod time;
mod transition;
mod vector;

pub use asset_bytes::*;
pub use command::*;
pub use effects::*;
pub use keyframes::*;
pub use marker::*;
pub use model::*;
pub use params::*;
pub use raster::*;
pub use speed::*;
pub use time::*;
pub use transition::*;
pub use vector::*;

/// Invalid data, an unavailable edit target or arithmetic outside the timeline domain.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Error(pub String);

pub(crate) fn invalid(message: &str) -> Error {
    Error(message.to_owned())
}

pub mod timing;
