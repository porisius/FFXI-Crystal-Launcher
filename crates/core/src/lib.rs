//! Crystal Launcher's platform-independent core: what builds and runs on Windows and Linux
//! alike. The Windows app (the `xi-launcher` crate at the repository root) uses it, and so will
//! a Linux build.
//!
//! - `manifest`: official patch file lists (patch.cfg) and file signatures.
//! - `polp`: the PlayOnline patch protocol's frames.
//! - `lz`: patch payload decoding (direct files and deltas).
//! - `installer_baseline`: the files the official 2019 installer puts on a PC.

pub mod installer_baseline;
pub mod lz;
pub mod manifest;
pub mod polp;
