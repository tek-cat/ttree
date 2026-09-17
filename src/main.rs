use anyhow::Result;
use clap::Parser;
use std::process::ExitCode;

// ttree tiles live tmux windows i3-style: nested splits, tabs and stacks over
// one tmux session, with tmux still the terminal engine underneath.
//
// Up to 0.2 the binary had a second mode, `ttree browse`: the tmux session
// tree with a live embedded preview, and what every `ttree` before the tiling
// work did with no arguments at all. It is gone. What it did with sessions
// (attaching, switching, new, rename, kill, the filter) is the tiling
// sidebar's sessions view, and the `browse-final` tag is the last commit that
// still had the browser itself.
//
// Not a doc comment: clap would make it the long help, and `ttree --help` is
// no place for the history of a mode that is not there.
#[derive(Parser, Debug)]
#[command(
    name = "ttree",
    version,
    about = "Tile live tmux windows i3-style: nested splits, tabs and stacks over one tmux session."
)]
struct Cli {
    #[command(flatten)]
    tile: ttree_tile::app::Options,
}

#[tokio::main]
async fn main() -> Result<ExitCode> {
    ttree_tile::app::run(Cli::parse().tile).await
}

#[cfg(test)]
mod cli_tests {
    use super::Cli;
    use clap::{CommandFactory, Parser};

    #[test]
    fn the_command_line_is_consistent() {
        // clap's own audit: a flag defined twice, or a short letter claimed
        // twice, would otherwise only show up when someone typed it.
        Cli::command().debug_assert();
    }

    #[test]
    fn every_flag_is_a_tiling_flag() {
        // There is one mode, so there is nothing to dispatch on: the options
        // people type are the tiling options, at the top level.
        assert!(Cli::try_parse_from(["ttree"]).is_ok());
        let cli = Cli::parse_from(["ttree", "--session", "work", "--fresh"]);
        assert!(format!("{:?}", cli.tile).contains("fresh: true"));
    }

    #[test]
    fn the_old_mode_names_are_refused_rather_than_ignored() {
        // `browse` was the session tree and `tile` named this mode explicitly.
        // Neither means anything now, so clap says so instead of tiling as
        // though the word had not been typed.
        assert!(Cli::try_parse_from(["ttree", "browse"]).is_err());
        assert!(Cli::try_parse_from(["ttree", "tile"]).is_err());
    }
}
