//! Library face of erofs-win-driver.
//!
//! Exposes the modules that the binary's `main.rs` consumes so that
//! integration tests under `tests/` can also reach them. The CLI
//! entry point still lives in `main.rs`; this file is purely a
//! re-export shim. No additional logic.
//!
//! License: GPL-3.0-or-later (see Cargo.toml).

mod image_file;
pub mod mount;
pub mod overlay;
pub mod probe;
pub mod read_whole;
mod replace_file;
pub mod scratch_output;

// stack probe 2026-12-31: lower layer, second push, of a temporary two-layer push observation (#128).
