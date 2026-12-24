// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! `mqa-detector-core`: streaming multichannel FLAC decoding, checksums, audio quality detectors,
//! and configurable quality ranking.

pub mod detectors;
pub mod flac;
pub mod hash;
pub mod scoring;
pub mod types;

/// Manual semantic version of the detector suite (bumped on major schema/detector milestones).
pub const DETECTOR_VERSION: u32 = 2;

/// Semantic version of the scoring/ranking algorithm (bumped when default scoring logic changes).
pub const RANKING_VERSION: u32 = 2;

/// Compile-time SHA-256 checksum over all source files in `crates/mqa-detector-core/src` and `Cargo.toml`.
///
/// Stored on every analyzed track row in SQLite so ANY change to detector math or decoding
/// automatically invalidates stale database records and purges them on the next scan or purge.
pub const CURRENT_CODE_CHECKSUM: &str = env!("MQD_CODE_CHECKSUM");
