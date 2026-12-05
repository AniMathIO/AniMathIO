//! `animathio-bridge`: the Blender/manim render bridge MCP server (stdio).

use std::path::PathBuf;

use animathio_bridge::{Bridge, BridgeConfig};
use clap::Parser;
use rmcp::{ServiceExt, transport::stdio};

/// Render Blender and manim scripts outside the editor and import the frames (MCP over stdio).
#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Import into this project file headlessly (saved after each import) instead of a
    /// running editor's control socket.
    #[arg(long)]
    project: Option<PathBuf>,
    /// Blender executable [env: `ANIMATHIO_BRIDGE_BLENDER`; default: `blender` on PATH].
    #[arg(long)]
    blender: Option<PathBuf>,
    /// manim executable [env: `ANIMATHIO_BRIDGE_MANIM`; default: `manim` on PATH].
    #[arg(long)]
    manim: Option<PathBuf>,
    /// Directory for per-render output folders [env: `ANIMATHIO_BRIDGE_OUTPUT`].
    #[arg(long)]
    output_root: Option<PathBuf>,
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let mut config = BridgeConfig::from_defaults();
    if let Some(blender) = args
        .blender
        .or_else(|| env_path("ANIMATHIO_BRIDGE_BLENDER"))
    {
        config.blender = blender;
    }
    if let Some(manim) = args.manim.or_else(|| env_path("ANIMATHIO_BRIDGE_MANIM")) {
        config.manim = manim;
    }
    if let Some(root) = args
        .output_root
        .or_else(|| env_path("ANIMATHIO_BRIDGE_OUTPUT"))
    {
        if !root.is_absolute() {
            return Err("the output root must be an absolute path".into());
        }
        config.output_root = root;
    }
    let bridge = match args.project {
        Some(path) => Bridge::project(config, &path)?,
        None => Bridge::editor(config),
    };
    let service = bridge
        .serve(stdio())
        .await
        .inspect_err(|error| eprintln!("animathio-bridge: serve error: {error:?}"))?;
    service.waiting().await?;
    Ok(())
}
