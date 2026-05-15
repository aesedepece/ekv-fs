# Changelog

All notable changes to this project will be documented in this file.

## [0.2.0] - 2026-05-15

### Added

- `Error` enum with `NotFound`, `PathTooLong`, `KeyTooLong`, `Database`, `Serialize`
- Path length checks and key buffers sized from `MAX_PATH_LEN`
- Rustdoc on the public API; expanded README
- CI workflow (fmt, clippy, test)
- MIT/Apache-2.0 license files
- MSRV: Rust 1.85, edition 2024

### Changed

- Crate renamed from `kv-fs` to `ekv-fs`
- `KvFs` / `KvFile` renamed to `EkvFs` / `EkvFile`
- `write_file` removes previous chunks when overwriting

### Fixed

- Orphaned chunk keys left after shrinking a file on overwrite

## [0.1.0] - 2026-04-30

Initial prototype.
