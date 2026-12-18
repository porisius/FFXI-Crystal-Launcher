//! Crystal Launcher's platform-independent core: what builds and runs on Windows and Linux
//! alike. The Windows app (the `xi-launcher` crate at the repository root) uses it, and so will
//! a Linux build.
//!
//! - `manifest`: official patch file lists (patch.cfg) and file signatures.
//! - `polp`: the PlayOnline patch protocol's frames.
//! - `lz`: patch payload decoding (direct files and deltas).
//! - `installer_baseline`: the files the official 2019 installer puts on a PC.
//! - `i18n`: the UI language and its Japanese table (`t`, `tf`), for the app and this crate.
//! - `operation`: progress, cancellation and the whole-update estimate.
//! - `product`: FFXI and the PlayOnline Viewer as the patch service knows them.
//! - `patch_record`: patch.ver (the applied version) and PlayOnline's related codecs.
//! - `net`: patch-server sockets shaped like the stock Viewer's, and IPv4-only lookups.
//! - `paths`: Windows path forms and folder comparison.
//! - `updater`: checking, updating and repairing FFXI and PlayOnline from SE's patch servers and
//!   a server's client mirror.
//! - `sys`: what the updater needs from Windows or Linux (locks, replacing files, offsets).

pub mod i18n;
pub mod installer_baseline;
pub mod lz;
pub mod manifest;
pub mod net;
pub mod operation;
pub mod patch_record;
pub mod paths;
pub mod polp;
pub mod product;
pub mod sys;
pub mod updater;
