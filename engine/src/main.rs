//! Scaffold entry point. Prints the safe defaults and exits.
//!
//! This is not a long-running daemon yet. The launchd template leaves
//! `RunAtLoad` and `KeepAlive` false until a later phase.

#![forbid(unsafe_code)]

fn main() {
    println!("{}", ballast_engine::run_scaffold());
}
