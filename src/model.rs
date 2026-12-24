use std::time::Duration;

use serde::Serialize;

/// One filesystem / volume (or partition) on a block device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeInfo {
    /// Platform identifier: `/dev/sdb1` on Linux or a Windows volume path.
    pub device: String,
    pub label: String,
    pub file_system: String,
    /// Mount points currently attached to this volume.
    pub mount_points: Vec<String>,
    /// Windows volume GUID paths that must be opened, locked, and dismounted.
    pub lock_paths: Vec<String>,
    /// Byte offset of this volume or partition from the start of the whole device.
    pub offset_bytes: u64,
    /// Size of this volume or partition in bytes.
    pub size_bytes: u64,
}

impl VolumeInfo {
    pub fn is_mounted(&self) -> bool {
        !self.mount_points.is_empty()
    }

    pub fn primary_mount(&self) -> Option<&str> {
        self.mount_points.first().map(String::as_str)
    }
}

/// A removable block device eligible for a refresh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeviceInfo {
    /// Short platform identifier (Windows disk number or Linux kernel block name).
    pub id: String,
    /// Human-readable product or model name.
    pub name: String,
    /// Transport / media type label shown in the UI.
    pub bus: String,
    pub size_bytes: u64,
    pub sector_size: u32,
    /// Path or identifier used to reopen the whole device.
    pub raw_path: String,
    pub volumes: Vec<VolumeInfo>,
}

impl DeviceInfo {
    pub fn mounted_volume_count(&self) -> usize {
        self.volumes
            .iter()
            .filter(|volume| volume.is_mounted())
            .count()
    }
}

/// A non-empty byte range inside the selected device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ByteRange {
    pub offset: u64,
    pub len: u64,
}

impl ByteRange {
    pub fn end(self) -> u64 {
        self.offset.saturating_add(self.len)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshOptions {
    /// Read every chunk back after the write pass and compare hashes.
    pub verify: bool,
    /// Scan filesystem allocation metadata and refresh only occupied blocks.
    pub occupied_only: bool,
}

impl Default for RefreshOptions {
    fn default() -> Self {
        Self {
            verify: true,
            occupied_only: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshPhase {
    Preparing,
    Scanning,
    Refreshing,
    Verifying,
    Finishing,
}

impl RefreshPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Preparing => "Preparing",
            Self::Scanning => "Scanning",
            Self::Refreshing => "Refreshing",
            Self::Verifying => "Verifying",
            Self::Finishing => "Finishing",
        }
    }
}

/// Progress snapshot emitted by the refresh engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshProgress {
    pub phase: RefreshPhase,
    /// Bytes completed in the current phase.
    pub bytes_done: u64,
    /// Total bytes in the current phase.
    pub bytes_total: u64,
    pub chunks_done: u64,
    pub chunks_total: u64,
    /// Bytes rewritten in the refresh pass so far.
    pub bytes_refreshed: u64,
    /// Bytes read back and verified so far.
    pub bytes_verified: u64,
    pub current_offset: u64,
    /// Time elapsed since the whole refresh started.
    pub elapsed: Duration,
    /// Time elapsed in the current phase.
    pub phase_elapsed: Duration,
}

impl RefreshProgress {
    pub fn fraction(&self) -> f64 {
        if self.bytes_total == 0 {
            0.0
        } else {
            (self.bytes_done as f64 / self.bytes_total as f64).clamp(0.0, 1.0)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshOutcome {
    pub bytes_refreshed: u64,
    pub bytes_verified: u64,
    pub verified: bool,
    pub chunks_total: u64,
    pub elapsed: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshCompletion {
    Completed(RefreshOutcome),
    Cancelled {
        bytes_refreshed: u64,
        bytes_verified: u64,
        chunks_done: u64,
        chunks_total: u64,
        phase: RefreshPhase,
    },
}
