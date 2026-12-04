//! PolyFetch download engine.
//!
//! Planned sub-modules (see docs/ARCHITECTURE.md):
//! - `probe`    : URL / server capability probing (HTTP features, ranges, filenames)
//! - `chunker`  : split a resource into downloadable chunks
//! - `scheduler`: dynamic chunk scheduling / reallocation
//! - `worker`   : concurrent download workers
//! - `persist`  : resumable-download state persistence

/// Engine version, reported to the frontend through the `app_version` IPC command.
pub fn version() -> &'static str {
    "0.1.0"
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_matches_cargo() {
        assert_eq!(super::version(), env!("CARGO_PKG_VERSION"));
    }
}
