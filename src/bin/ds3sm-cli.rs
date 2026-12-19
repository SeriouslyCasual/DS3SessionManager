//! `ds3sm-cli`: the command-line program (`probe`, `monitor`, `export`, ...).
//!
//! Everything lives in the library (`src/lib.rs`); this file only starts it.
//! It must do nothing before the call: `cli_main` sets process environment
//! variables first, which is only sound before any thread exists.

fn main() -> anyhow::Result<()> {
    ds3sm::cli_main()
}
