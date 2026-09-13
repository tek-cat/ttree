//! ttree-tile's entry point. Everything lives in the library so the engine can
//! be driven directly by the integration tests, which need a real tmux server
//! and a real PTY.

use anyhow::Result;
use std::process::ExitCode;

#[tokio::main]
async fn main() -> Result<ExitCode> {
    ttree_tile::app::run().await
}
