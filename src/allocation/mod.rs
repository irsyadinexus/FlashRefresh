use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use thiserror::Error;

use crate::model::{ByteRange, DeviceInfo, RefreshPhase, RefreshProgress};
use crate::raw::{AlignedBuffer, BlockIo, io_alignment};

pub mod exfat;
pub mod ext;
pub mod fat;
pub mod ntfs;

#[derive(Debug, Error)]
pub enum AllocationError {
    #[error("allocation scan cancelled; no bytes were written")]
    Cancelled,
    #[error("device reports zero bytes")]
    EmptyDevice,
    #[error("unsupported logical sector size: {0}")]
    InvalidSectorSize(u32),
    #[error("invalid device or volume layout: {0}")]
    InvalidLayout(String),
    #[error("read failed while scanning allocation metadata at byte offset {offset}: {source}")]
    Read {
        offset: u64,
        #[source]
        source: io::Error,
    },
    #[error("not enough memory for allocation metadata scan: {0}")]
    Memory(String),
    #[error("no filesystem detected on {volume}; disable occupied-only refresh for this device")]
    NoFilesystem { volume: String },
    #[error(
        "unsupported filesystem on {volume}: {file_system}; occupied-only refresh supports FAT12/16/32, exFAT, NTFS, and ext2/3/4"
    )]
    UnsupportedFilesystem { volume: String, file_system: String },
    #[error("unsupported filesystem feature on {volume}: {detail}")]
    UnsupportedFeature { volume: String, detail: String },
    #[error("corrupt {file_system} filesystem on {volume}: {detail}")]
    Corrupt {
        volume: String,
        file_system: String,
        detail: String,
    },
    #[error("occupied-only scan found no allocated blocks")]
    NoOccupiedBlocks,
}

pub(crate) fn corrupt(
    volume: &str,
    file_system: &str,
    detail: impl Into<String>,
) -> AllocationError {
    AllocationError::Corrupt {
        volume: volume.to_string(),
        file_system: file_system.to_string(),
        detail: detail.into(),
    }
}

pub(crate) fn unsupported(volume: &str, detail: impl Into<String>) -> AllocationError {
    AllocationError::UnsupportedFeature {
        volume: volume.to_string(),
        detail: detail.into(),
    }
}

pub(crate) fn check_cancel(cancel: &AtomicBool) -> Result<(), AllocationError> {
    if cancel.load(Ordering::Relaxed) {
        Err(AllocationError::Cancelled)
    } else {
        Ok(())
    }
}

pub(crate) fn read_u16(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

pub(crate) fn read_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

pub(crate) fn read_u64(buf: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
        buf[offset + 4],
        buf[offset + 5],
        buf[offset + 6],
        buf[offset + 7],
    ])
}

pub(crate) fn read_i8(buf: &[u8], offset: usize) -> i8 {
    buf[offset] as i8
}

/// Aligned metadata reader over the raw device.
pub(crate) struct Reader<'a> {
    io: &'a mut dyn BlockIo,
    device_size: u64,
    sector_size: u64,
    alignment: usize,
}

impl<'a> Reader<'a> {
    fn new(io: &'a mut dyn BlockIo, device_size: u64) -> Result<Self, AllocationError> {
        let sector = io.sector_size();
        if sector == 0 || !sector.is_power_of_two() {
            return Err(AllocationError::InvalidSectorSize(sector));
        }
        if !device_size.is_multiple_of(u64::from(sector)) {
            return Err(AllocationError::InvalidLayout(format!(
                "device size {device_size} is not a multiple of logical sector size {sector}"
            )));
        }
        let alignment =
            io_alignment(sector).map_err(|_| AllocationError::InvalidSectorSize(sector))?;
        Ok(Self {
            io,
            device_size,
            sector_size: u64::from(sector),
            alignment,
        })
    }

    pub(crate) fn sector_size(&self) -> u64 {
        self.sector_size
    }

    /// Read exactly `buf.len()` bytes at an arbitrary offset, using aligned raw I/O.
    pub(crate) fn read_exact(
        &mut self,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<(), AllocationError> {
        if buf.is_empty() {
            return Ok(());
        }
        let len = u64::try_from(buf.len())
            .map_err(|_| AllocationError::InvalidLayout("scan read too large".to_string()))?;
        let end = offset.checked_add(len).ok_or_else(|| {
            AllocationError::InvalidLayout("scan read offset overflow".to_string())
        })?;
        if end > self.device_size {
            return Err(AllocationError::InvalidLayout(format!(
                "scan read [{offset}, {end}) is past device size {}",
                self.device_size
            )));
        }

        let aligned_start = offset - (offset % self.sector_size);
        let aligned_end = end
            .checked_next_multiple_of(self.sector_size)
            .ok_or_else(|| {
                AllocationError::InvalidLayout("aligned scan read offset overflow".to_string())
            })?
            .min(self.device_size);
        let aligned_len = usize::try_from(aligned_end - aligned_start).map_err(|_| {
            AllocationError::InvalidLayout("aligned scan read is too large".to_string())
        })?;
        let mut aligned = AlignedBuffer::new(self.alignment, aligned_len)
            .map_err(|error| AllocationError::Memory(error.to_string()))?;
        self.io
            .read_exact_at(aligned_start, aligned.as_mut_slice())
            .map_err(|source| AllocationError::Read {
                offset: aligned_start,
                source,
            })?;
        let delta = usize::try_from(offset - aligned_start).map_err(|_| {
            AllocationError::InvalidLayout("scan read delta is too large".to_string())
        })?;
        buf.copy_from_slice(&aligned.as_slice()[delta..delta + buf.len()]);
        Ok(())
    }

    pub(crate) fn read_vec(&mut self, offset: u64, len: u64) -> Result<Vec<u8>, AllocationError> {
        let len = usize::try_from(len)
            .map_err(|_| AllocationError::Memory("metadata read is too large".to_string()))?;
        let mut data = vec![0_u8; len];
        self.read_exact(offset, &mut data)?;
        Ok(data)
    }
}

fn looks_like_fat_boot(boot: &[u8]) -> bool {
    if boot.len() < 512 || boot[510] != 0x55 || boot[511] != 0xAA {
        return false;
    }
    let bps = read_u16(boot, 11);
    let spc = boot[13];
    let reserved = read_u16(boot, 14);
    let num_fats = boot[16];
    let total16 = read_u16(boot, 19);
    let total32 = read_u32(boot, 32);
    let fat16 = read_u16(boot, 22);
    let fat32 = read_u32(boot, 36);
    (512..=4096).contains(&bps)
        && bps.is_power_of_two()
        && spc.is_power_of_two()
        && reserved > 0
        && (1..=2).contains(&num_fats)
        && (total16 != 0 || total32 != 0)
        && (fat16 != 0 || fat32 != 0)
}

fn scan_volume(
    reader: &mut Reader<'_>,
    base: u64,
    size: u64,
    label: &str,
    fs_hint: &str,
    cancel: &AtomicBool,
) -> Result<Vec<ByteRange>, AllocationError> {
    check_cancel(cancel)?;
    if size == 0 {
        return Err(AllocationError::InvalidLayout(format!(
            "volume {label} has zero size"
        )));
    }
    let probe_len = size.min(4096);
    let probe = reader.read_vec(base, probe_len)?;
    let local = if probe.len() >= 512 && &probe[3..11] == b"EXFAT   " {
        exfat::scan(reader, base, size, label, cancel)?
    } else if probe.len() >= 512 && &probe[3..11] == b"NTFS    " {
        ntfs::scan(reader, base, size, label, cancel)?
    } else if looks_like_fat_boot(&probe) {
        fat::scan(reader, base, size, label, cancel)?
    } else if probe.len() >= 2048 && read_u16(&probe, 1024 + 56) == 0xEF53 {
        ext::scan(reader, base, size, label, cancel)?
    } else {
        let hint = fs_hint.trim();
        if hint.is_empty() {
            return Err(AllocationError::NoFilesystem {
                volume: label.to_string(),
            });
        }
        return Err(AllocationError::UnsupportedFilesystem {
            volume: label.to_string(),
            file_system: hint.to_string(),
        });
    };
    check_cancel(cancel)?;
    local_to_absolute(local, base, size, label)
}

fn local_to_absolute(
    mut ranges: Vec<ByteRange>,
    base: u64,
    volume_size: u64,
    label: &str,
) -> Result<Vec<ByteRange>, AllocationError> {
    for range in &mut ranges {
        if range.len == 0 {
            return Err(AllocationError::InvalidLayout(format!(
                "filesystem on {label} produced an empty range"
            )));
        }
        let end = range.offset.checked_add(range.len).ok_or_else(|| {
            AllocationError::InvalidLayout(format!("{label}: filesystem range offset overflow"))
        })?;
        if end > volume_size {
            return Err(AllocationError::InvalidLayout(format!(
                "filesystem on {label} produced range [{}, {end}) beyond volume size {volume_size}",
                range.offset
            )));
        }
        range.offset = base.checked_add(range.offset).ok_or_else(|| {
            AllocationError::InvalidLayout(format!("{label}: absolute range offset overflow"))
        })?;
    }
    Ok(ranges)
}

fn disk_metadata_ranges(
    reader: &mut Reader<'_>,
    total: u64,
) -> Result<Vec<ByteRange>, AllocationError> {
    let sector = reader.sector_size();
    if total < sector {
        return Ok(Vec::new());
    }
    let first = reader.read_vec(0, sector)?;
    let mut ranges = vec![ByteRange {
        offset: 0,
        len: sector,
    }];

    // GPT: include primary and backup partition-table metadata, which lives
    // outside the usable partition area.
    let protective_mbr =
        first.len() >= 512 && first[510] == 0x55 && first[511] == 0xAA && first[446 + 4] == 0xEE;
    if protective_mbr && total >= sector + 92 {
        let header = reader.read_vec(sector, 92)?;
        if header.len() >= 92 && &header[0..8] == b"EFI PART" {
            let total_lba = total / sector;
            let first_usable = read_u64(&header, 40);
            let last_usable = read_u64(&header, 48);
            let entry_count = u64::from(read_u32(&header, 80));
            let entry_size = u64::from(read_u32(&header, 84));
            let table_bytes = entry_count.checked_mul(entry_size);
            let table_sectors = table_bytes.map(|bytes| bytes.div_ceil(sector));
            let exact = table_sectors.filter(|entries| {
                entry_size >= 128
                    && *entries > 0
                    && entries.saturating_add(2).saturating_mul(sector) <= total
            });
            if let Some(entries) = exact {
                let primary_end = (entries + 2).saturating_mul(sector);
                let backup_start = total.saturating_sub((entries + 1).saturating_mul(sector));
                if primary_end <= backup_start {
                    ranges.push(ByteRange {
                        offset: 0,
                        len: primary_end,
                    });
                    ranges.push(ByteRange {
                        offset: backup_start,
                        len: total - backup_start,
                    });
                }
            } else if first_usable <= last_usable && last_usable < total_lba {
                let primary_end = first_usable.saturating_mul(sector).min(total);
                if primary_end > 0 {
                    ranges.push(ByteRange {
                        offset: 0,
                        len: primary_end,
                    });
                }
                let backup_start = last_usable.saturating_add(1).saturating_mul(sector);
                if backup_start < total {
                    ranges.push(ByteRange {
                        offset: backup_start,
                        len: total - backup_start,
                    });
                }
            }
        }
    }
    Ok(ranges)
}

pub(crate) fn merge_ranges(mut ranges: Vec<ByteRange>) -> Vec<ByteRange> {
    ranges.retain(|range| range.len > 0);
    ranges.sort_by_key(|range| (range.offset, range.len));
    let mut merged: Vec<ByteRange> = Vec::with_capacity(ranges.len());
    for range in ranges {
        let end = range.end();
        if let Some(last) = merged.last_mut() {
            let last_end = last.end();
            if range.offset <= last_end {
                let new_end = last_end.max(end);
                last.len = new_end - last.offset;
                continue;
            }
        }
        merged.push(range);
    }
    merged
}

fn align_and_merge_ranges(
    ranges: Vec<ByteRange>,
    sector: u64,
    device_size: u64,
) -> Result<Vec<ByteRange>, AllocationError> {
    let mut aligned = Vec::with_capacity(ranges.len());
    for range in ranges {
        if range.len == 0 {
            continue;
        }
        let end = range.offset.checked_add(range.len).ok_or_else(|| {
            AllocationError::InvalidLayout("occupied range offset overflow".to_string())
        })?;
        if end > device_size {
            return Err(AllocationError::InvalidLayout(format!(
                "occupied range [{}, {end}) is beyond device size {device_size}",
                range.offset
            )));
        }
        let start = range.offset - (range.offset % sector);
        let aligned_end = end
            .checked_next_multiple_of(sector)
            .ok_or_else(|| {
                AllocationError::InvalidLayout("occupied range alignment overflow".to_string())
            })?
            .min(device_size);
        if aligned_end > start {
            aligned.push(ByteRange {
                offset: start,
                len: aligned_end - start,
            });
        }
    }
    Ok(merge_ranges(aligned))
}

/// Scan filesystem allocation metadata and return the device ranges that
/// contain allocated filesystem data/metadata. Free clusters/blocks and
/// unpartitioned space are omitted.
pub fn scan_occupied_ranges<F>(
    io: &mut dyn BlockIo,
    device: &DeviceInfo,
    cancel: &AtomicBool,
    mut progress: F,
) -> Result<Vec<ByteRange>, AllocationError>
where
    F: FnMut(RefreshProgress),
{
    let started = Instant::now();
    let phase_elapsed = Instant::now();
    let total = io.size();
    if total == 0 {
        return Err(AllocationError::EmptyDevice);
    }
    let sector = io.sector_size();
    if sector == 0 || !sector.is_power_of_two() {
        return Err(AllocationError::InvalidSectorSize(sector));
    }
    if !total.is_multiple_of(u64::from(sector)) {
        return Err(AllocationError::InvalidLayout(format!(
            "device size {total} is not a multiple of logical sector size {sector}"
        )));
    }

    progress(RefreshProgress {
        phase: RefreshPhase::Scanning,
        bytes_done: 0,
        bytes_total: 0,
        chunks_done: 0,
        chunks_total: 0,
        bytes_refreshed: 0,
        bytes_verified: 0,
        current_offset: 0,
        elapsed: started.elapsed(),
        phase_elapsed: phase_elapsed.elapsed(),
    });
    check_cancel(cancel)?;

    let mut reader = Reader::new(io, total)?;
    let mut raw_ranges = Vec::new();

    if device.volumes.is_empty() {
        raw_ranges.extend(scan_volume(
            &mut reader,
            0,
            total,
            "whole device",
            "",
            cancel,
        )?);
    } else {
        raw_ranges.extend(disk_metadata_ranges(&mut reader, total)?);
        for volume in &device.volumes {
            let offset = volume.offset_bytes;
            if offset >= total {
                return Err(AllocationError::InvalidLayout(format!(
                    "volume {} starts at {offset}, beyond device size {total}",
                    volume.device
                )));
            }
            let size = if volume.size_bytes > 0 {
                volume.size_bytes
            } else {
                total - offset
            };
            let end = offset.checked_add(size).ok_or_else(|| {
                AllocationError::InvalidLayout(format!(
                    "volume {} offset/size overflow",
                    volume.device
                ))
            })?;
            if end > total {
                return Err(AllocationError::InvalidLayout(format!(
                    "volume {} spans [{offset}, {end}), beyond device size {total}",
                    volume.device
                )));
            }
            let label = if volume.device.trim().is_empty() {
                "volume"
            } else {
                volume.device.as_str()
            };
            raw_ranges.extend(scan_volume(
                &mut reader,
                offset,
                size,
                label,
                volume.file_system.as_str(),
                cancel,
            )?);
        }
    }

    let ranges = align_and_merge_ranges(raw_ranges, u64::from(sector), total)?;
    if ranges.is_empty() {
        return Err(AllocationError::NoOccupiedBlocks);
    }
    check_cancel(cancel)?;
    Ok(ranges)
}

/// Track a run of consecutive allocated units and emit ranges when the run ends.
pub(crate) struct RunBuilder {
    current: Option<(u64, u64)>, // (first unit, count)
    out: Vec<ByteRange>,
    to_offset: Box<dyn Fn(u64, u64) -> ByteRange>,
}

impl RunBuilder {
    pub(crate) fn new<F>(to_offset: F) -> Self
    where
        F: Fn(u64, u64) -> ByteRange + 'static,
    {
        Self {
            current: None,
            out: Vec::new(),
            to_offset: Box::new(to_offset),
        }
    }

    fn flush_current(&mut self) {
        if let Some((first, count)) = self.current.take() {
            self.out.push((self.to_offset)(first, count));
        }
    }

    pub(crate) fn push(&mut self, unit: u64, allocated: bool) {
        if allocated {
            let extend = matches!(
                self.current,
                Some((first, count)) if first + count == unit
            );
            if extend {
                if let Some((_, count)) = self.current.as_mut() {
                    *count += 1;
                }
            } else {
                self.flush_current();
                self.current = Some((unit, 1));
            }
        } else {
            self.flush_current();
        }
    }

    pub(crate) fn finish(mut self) -> Vec<ByteRange> {
        self.flush_current();
        self.out
    }
}

/// Iterate bits in chunks, LSB first, calling `f(unit_index, allocated)`.
pub(crate) fn for_each_bit<F>(data: &[u8], start_unit: u64, unit_count: u64, mut f: F) -> u64
where
    F: FnMut(u64, bool),
{
    let mut unit = start_unit;
    let end = start_unit + unit_count;
    for byte in data {
        for bit in 0..8 {
            if unit >= end {
                return unit - start_unit;
            }
            f(unit, byte & (1 << bit) != 0);
            unit += 1;
        }
    }
    unit - start_unit
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;
    use crate::model::VolumeInfo;

    struct MemIo {
        data: Vec<u8>,
        sector: u32,
        reads: usize,
        writes: usize,
        write_offsets: Vec<u64>,
    }

    impl MemIo {
        fn new(size: usize) -> Self {
            Self {
                data: vec![0_u8; size],
                sector: 512,
                reads: 0,
                writes: 0,
                write_offsets: Vec::new(),
            }
        }
    }

    impl BlockIo for MemIo {
        fn size(&self) -> u64 {
            self.data.len() as u64
        }

        fn sector_size(&self) -> u32 {
            self.sector
        }

        fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            let start = usize::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset too large"))?;
            let end = start
                .checked_add(buf.len())
                .filter(|end| *end <= self.data.len())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "read out of range"))?;
            buf.copy_from_slice(&self.data[start..end]);
            self.reads += 1;
            Ok(())
        }

        fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
            let start = usize::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset too large"))?;
            let end = start
                .checked_add(buf.len())
                .filter(|end| *end <= self.data.len())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "write out of range"))?;
            self.data[start..end].copy_from_slice(buf);
            self.writes += 1;
            self.write_offsets.push(offset);
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn put_u16(buf: &mut [u8], offset: usize, value: u16) {
        buf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u32(buf: &mut [u8], offset: usize, value: u32) {
        buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u64(buf: &mut [u8], offset: usize, value: u64) {
        buf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn set_bit(buf: &mut [u8], base: usize, index: u64) {
        let byte = base + usize::try_from(index / 8).unwrap();
        buf[byte] |= 1 << (index % 8);
    }

    fn whole_device(size: u64) -> DeviceInfo {
        DeviceInfo {
            id: "test".into(),
            name: "Test Device".into(),
            bus: "USB".into(),
            size_bytes: size,
            sector_size: 512,
            raw_path: r"\\.\PhysicalDrive99".into(),
            volumes: Vec::new(),
        }
    }

    fn scan_mem(io: &mut MemIo) -> Vec<ByteRange> {
        let device = whole_device(io.size());
        let cancel = AtomicBool::new(false);
        scan_occupied_ranges(io, &device, &cancel, |_| {}).unwrap()
    }

    fn range(offset: u64, len: u64) -> ByteRange {
        ByteRange { offset, len }
    }

    fn build_exfat() -> MemIo {
        let mut io = MemIo::new(64 * 512);
        let data = &mut io.data;
        data[3..11].copy_from_slice(b"EXFAT   ");
        put_u64(data, 72, 64); // volume length in sectors
        put_u32(data, 80, 24); // FAT offset
        put_u32(data, 84, 4); // FAT length
        put_u32(data, 88, 32); // cluster heap offset
        put_u32(data, 92, 32); // cluster count
        put_u32(data, 96, 2); // root directory cluster
        data[108] = 9; // 512-byte sectors
        data[109] = 0; // one sector per cluster
        data[110] = 1; // one FAT
        data[510] = 0x55;
        data[511] = 0xAA;

        let fat = 24 * 512;
        put_u32(data, fat + 2 * 4, 0xFFFF_FFFF);
        put_u32(data, fat + 3 * 4, 0xFFFF_FFFF);

        let heap = 32 * 512;
        let root = heap; // cluster 2
        data[root] = 0x81; // allocation bitmap entry
        data[root + 1] = 0; // first bitmap
        put_u32(data, root + 20, 3); // bitmap at cluster 3
        put_u64(data, root + 24, 4); // 32 clusters -> 4 bitmap bytes

        let bitmap = heap + 512; // cluster 3
        data[bitmap] = 0x1B; // clusters 2, 3, 5, 6 allocated

        // Data in clusters 5 and 6.
        let data5 = heap + 3 * 512;
        let data6 = heap + 4 * 512;
        data[data5..data5 + 512].fill(0x5A);
        data[data6..data6 + 512].fill(0xA5);
        io
    }

    #[test]
    fn scans_exfat_allocation_bitmap_and_skips_free_clusters() {
        let mut io = build_exfat();
        let ranges = scan_mem(&mut io);
        assert_eq!(
            ranges,
            vec![
                range(0, 14_336),     // boot + backup boot + FAT
                range(16_384, 1_024), // root directory + bitmap clusters
                range(17_920, 1_024), // data clusters 5 and 6
            ]
        );
        assert!(
            ranges.iter().all(|r| r.offset != 17_408),
            "cluster 4 is free"
        );
        assert_eq!(io.writes, 0);
    }

    fn build_fat16() -> MemIo {
        let total_sectors = 5073_u64;
        let mut io = MemIo::new(usize::try_from(total_sectors * 512).unwrap());
        let data = &mut io.data;
        put_u16(data, 11, 512); // bytes per sector
        data[13] = 1; // sectors per cluster
        put_u16(data, 14, 1); // reserved sectors
        data[16] = 2; // number of FATs
        put_u16(data, 17, 512); // root entries
        put_u16(data, 19, total_sectors as u16);
        data[21] = 0xF8;
        put_u16(data, 22, 20); // sectors per FAT
        data[510] = 0x55;
        data[511] = 0xAA;

        let fat = 512_usize;
        put_u16(data, fat + 2 * 2, 0xFFFF);
        put_u16(data, fat + 3 * 2, 0xFFFF);
        put_u16(data, fat + 5 * 2, 0xFFFF);
        put_u16(data, fat + 6 * 2, 0xFFF7); // bad cluster: not refreshed
        put_u16(data, fat + 7 * 2, 0xFFFF);
        io
    }

    #[test]
    fn scans_fat16_fat_table_and_skips_free_and_bad_clusters() {
        let mut io = build_fat16();
        let ranges = scan_mem(&mut io);
        assert_eq!(
            ranges,
            vec![
                range(0, 38_400),   // boot, both FATs, root dir, clusters 2-3
                range(38_912, 512), // cluster 5
                range(39_936, 512), // cluster 7; cluster 6 is marked bad
            ]
        );
    }

    #[test]
    fn scans_fat12_nibble_packed_fat() {
        let total_sectors = 104_u64;
        let mut io = MemIo::new(usize::try_from(total_sectors * 512).unwrap());
        let data = &mut io.data;
        put_u16(data, 11, 512);
        data[13] = 1;
        put_u16(data, 14, 1);
        data[16] = 1;
        put_u16(data, 17, 16); // one sector of fixed root directory
        put_u16(data, 19, total_sectors as u16);
        data[21] = 0xF8;
        put_u16(data, 22, 2); // 2 sectors per FAT
        data[510] = 0x55;
        data[511] = 0xAA;

        let fat = 512_usize;
        // Clusters 2 and 3 end-of-chain, 4 free, 5 end-of-chain, 6 free, 7 end-of-chain.
        data[fat + 3] = 0xFF;
        data[fat + 4] = 0xFF;
        data[fat + 5] = 0xFF;
        data[fat + 7] = 0xF0;
        data[fat + 8] = 0xFF;
        data[fat + 10] = 0xF0;
        data[fat + 11] = 0xFF;

        let ranges = scan_mem(&mut io);
        assert_eq!(
            ranges,
            vec![
                range(0, 3_072),   // reserved + FAT + root dir + clusters 2-3
                range(3_584, 512), // cluster 5
                range(4_608, 512), // cluster 7; clusters 4 and 6 are free
            ]
        );
    }

    #[test]
    fn scans_fat32_streamed_fat_entries() {
        let cluster_count = 65_525_u64;
        let reserved = 32_u64;
        let fat_sectors = 512_u64;
        let total_sectors = reserved + fat_sectors + cluster_count;
        let mut io = MemIo::new(usize::try_from(total_sectors * 512).unwrap());
        let data = &mut io.data;
        put_u16(data, 11, 512);
        data[13] = 1;
        put_u16(data, 14, reserved as u16);
        data[16] = 1;
        put_u16(data, 17, 0);
        put_u16(data, 19, 0);
        data[21] = 0xF8;
        put_u16(data, 22, 0);
        put_u32(data, 32, total_sectors as u32);
        put_u32(data, 36, fat_sectors as u32);
        put_u32(data, 44, 2); // root cluster
        data[510] = 0x55;
        data[511] = 0xAA;

        let fat = (reserved * 512) as usize;
        for cluster in [2_u64, 3, 5, 6, 65_526] {
            put_u32(data, fat + (cluster * 4) as usize, 0x0FFF_FFFF);
        }
        let image_size = io.size();

        let ranges = scan_mem(&mut io);
        assert_eq!(
            ranges,
            vec![
                range(0, 279_552),            // reserved + FAT + clusters 2-3
                range(280_064, 1_024),        // clusters 5-6
                range(image_size - 512, 512), // last cluster 65,526
            ]
        );
    }

    fn build_ntfs() -> MemIo {
        let mut io = MemIo::new(128 * 512);
        let data = &mut io.data;
        data[3..11].copy_from_slice(b"NTFS    ");
        put_u16(data, 11, 512);
        data[13] = 1;
        put_u64(data, 40, 128); // total sectors
        put_u64(data, 48, 4); // MFT LCN
        data[64] = 0xF6; // -10 => 1024-byte MFT records
        data[510] = 0x55;
        data[511] = 0xAA;

        let bitmap_data = 20 * 512;
        for cluster in [
            0, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 25, 26, 27, 30,
        ] {
            set_bit(data, bitmap_data, cluster);
        }

        let record_offset = 4 * 512 + 6 * 1024;
        let record = &mut data[record_offset..record_offset + 1024];
        record[0..4].copy_from_slice(b"FILE");
        put_u16(record, 4, 48); // USA offset
        put_u16(record, 6, 3); // 1024-byte record has 2 sectors + sequence word
        put_u16(record, 20, 56); // first attribute offset
        put_u16(record, 22, 1);
        record[48..54].copy_from_slice(&[0xAA, 0xBB, 0x11, 0x22, 0x33, 0x44]);
        record[510..512].copy_from_slice(&[0xAA, 0xBB]);
        record[1022..1024].copy_from_slice(&[0xAA, 0xBB]);

        let attr = 56_usize;
        put_u32(record, attr, 0x80);
        put_u32(record, attr + 4, 72);
        record[attr + 8] = 1; // non-resident
        put_u64(record, attr + 16, 0); // start VCN
        put_u64(record, attr + 24, 0); // last VCN
        put_u16(record, attr + 32, 64); // runlist offset
        put_u64(record, attr + 40, 512); // allocated size
        put_u64(record, attr + 48, 16); // data size (128 clusters / 8)
        put_u64(record, attr + 56, 16); // initialized size
        record[attr + 64..attr + 68].copy_from_slice(&[0x11, 0x01, 0x14, 0x00]);
        put_u32(record, attr + 72, 0xFFFF_FFFF);
        io
    }

    #[test]
    fn scans_ntfs_bitmap_runs_and_fixups() {
        let mut io = build_ntfs();
        let ranges = scan_mem(&mut io);
        assert_eq!(
            ranges,
            vec![
                range(0, 512),
                range(2_048, 8_704),  // MFT clusters 4-19 + bitmap cluster 20
                range(12_800, 1_536), // clusters 25-27
                range(15_360, 512),   // cluster 30
                range(65_024, 512),   // backup boot sector / last cluster
            ]
        );
    }

    #[test]
    fn scans_ext4_block_bitmaps() {
        let mut io = MemIo::new(100 * 1024);
        let data = &mut io.data;
        put_u32(data, 1024 + 4, 100); // block count
        put_u32(data, 1024 + 20, 1); // first data block
        put_u32(data, 1024 + 24, 0); // 1024-byte blocks
        put_u32(data, 1024 + 32, 64); // blocks per group
        put_u16(data, 1024 + 56, 0xEF53);

        let gdt = 2048_usize;
        put_u32(data, gdt, 10); // group 0 block bitmap
        put_u32(data, gdt + 32, 40); // group 1 block bitmap

        for block in [1_u64, 2, 10, 11, 12, 20, 25, 26] {
            set_bit(data, 10 * 1024, block - 1);
        }
        for block in [65_u64, 66, 80, 99] {
            set_bit(data, 40 * 1024, block - 65);
        }

        let ranges = scan_mem(&mut io);
        assert_eq!(
            ranges,
            vec![
                range(0, 3_072),
                range(10_240, 3_072),
                range(20_480, 1_024),
                range(25_600, 2_048),
                range(66_560, 2_048),
                range(81_920, 1_024),
                range(101_376, 1_024),
            ]
        );
    }

    #[test]
    fn occupied_scan_then_refresh_writes_only_occupied_ranges() {
        let mut io = build_exfat();
        let original = io.data.clone();
        let device = whole_device(io.size());
        let cancel = AtomicBool::new(false);
        let ranges = scan_occupied_ranges(&mut io, &device, &cancel, |_| {}).unwrap();
        let result = crate::refresh::run_refresh_ranges(
            &mut io,
            crate::model::RefreshOptions {
                verify: true,
                occupied_only: true,
            },
            Some(&ranges),
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(io.data, original);
        assert_eq!(io.write_offsets, vec![0, 16_384, 17_920]);
        assert!(
            io.write_offsets.iter().all(|offset| *offset != 17_408),
            "free cluster 4 must not be written"
        );
        match result {
            crate::model::RefreshCompletion::Completed(outcome) => {
                assert_eq!(outcome.bytes_refreshed, 14_336 + 1_024 + 1_024);
                assert_eq!(outcome.bytes_verified, 14_336 + 1_024 + 1_024);
                assert_eq!(outcome.chunks_total, 3);
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn scans_partitioned_exfat_volume_and_keeps_mbr_metadata() {
        let image = build_exfat();
        let offset = 1024 * 1024_u64;
        let mut io = MemIo::new((offset as usize) + image.data.len());
        io.data[510] = 0x55;
        io.data[511] = 0xAA;
        io.data[offset as usize..].copy_from_slice(&image.data);
        let device = DeviceInfo {
            id: "test".into(),
            name: "Test Device".into(),
            bus: "USB".into(),
            size_bytes: io.size(),
            sector_size: 512,
            raw_path: r"\\.\PhysicalDrive99".into(),
            volumes: vec![VolumeInfo {
                device: "E:".into(),
                label: "TEST".into(),
                file_system: "exFAT".into(),
                mount_points: vec![],
                lock_paths: vec![],
                offset_bytes: offset,
                size_bytes: image.size(),
            }],
        };
        let cancel = AtomicBool::new(false);
        let ranges = scan_occupied_ranges(&mut io, &device, &cancel, |_| {}).unwrap();
        assert_eq!(
            ranges,
            vec![
                range(0, 512),
                range(offset, 14_336),
                range(offset + 16_384, 1_024),
                range(offset + 17_920, 1_024),
            ]
        );
    }

    #[test]
    fn rejects_unknown_filesystem_before_any_write() {
        let mut io = MemIo::new(4096);
        let mut device = whole_device(4096);
        device.volumes.push(VolumeInfo {
            device: "F:".into(),
            label: "RAW".into(),
            file_system: "RAWFS".into(),
            mount_points: vec![],
            lock_paths: vec![],
            offset_bytes: 0,
            size_bytes: 4096,
        });
        let cancel = AtomicBool::new(false);
        let error = scan_occupied_ranges(&mut io, &device, &cancel, |_| {}).unwrap_err();
        assert!(
            matches!(error, AllocationError::UnsupportedFilesystem { ref file_system, .. } if file_system == "RAWFS"),
            "unexpected error: {error}"
        );
        assert_eq!(io.writes, 0);
    }

    #[test]
    fn merges_adjacent_and_overlapping_ranges() {
        let merged = merge_ranges(vec![
            ByteRange {
                offset: 4096,
                len: 4096,
            },
            ByteRange {
                offset: 0,
                len: 2048,
            },
            ByteRange {
                offset: 1024,
                len: 2048,
            },
            ByteRange {
                offset: 4096,
                len: 4096,
            },
            ByteRange {
                offset: 3072,
                len: 1024,
            },
            ByteRange {
                offset: 8192,
                len: 0,
            },
            ByteRange {
                offset: 12288,
                len: 512,
            },
        ]);
        assert_eq!(
            merged,
            vec![
                ByteRange {
                    offset: 0,
                    len: 8192
                },
                ByteRange {
                    offset: 12288,
                    len: 512
                },
            ]
        );
    }

    #[test]
    fn includes_exact_primary_and_backup_gpt_table_sectors() {
        let total = 1024 * 1024_u64;
        let mut io = MemIo::new(total as usize);
        io.data[510] = 0x55;
        io.data[511] = 0xAA;
        io.data[446 + 4] = 0xEE;
        let header = &mut io.data[512..1024];
        header[0..8].copy_from_slice(b"EFI PART");
        put_u64(header, 40, 34); // first usable LBA
        put_u64(header, 48, total / 512 - 34); // last usable LBA
        put_u32(header, 80, 4); // partition entry count
        put_u32(header, 84, 128); // partition entry size -> one 512-byte sector
        let mut reader = Reader::new(&mut io, total).unwrap();
        let ranges = merge_ranges(disk_metadata_ranges(&mut reader, total).unwrap());
        assert_eq!(ranges, vec![range(0, 1536), range(total - 1024, 1024)]);
    }

    #[test]
    fn aligns_ranges_outward_to_sector_boundaries() {
        let aligned = align_and_merge_ranges(
            vec![
                ByteRange {
                    offset: 100,
                    len: 10,
                },
                ByteRange {
                    offset: 512,
                    len: 1,
                },
            ],
            512,
            4096,
        )
        .unwrap();
        assert_eq!(
            aligned,
            vec![ByteRange {
                offset: 0,
                len: 1024
            }]
        );
    }
}
