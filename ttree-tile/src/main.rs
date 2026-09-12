//! ttree-tile's entry point. Everything lives in the library so the engine can
//! be driven directly by the integration tests, which need a real tmux server
//! and a real PTY.

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    ttree_tile::app::run().await
}
