use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use thiserror::Error;

use crate::model::{
    ByteRange, RefreshCompletion, RefreshOptions, RefreshOutcome, RefreshPhase, RefreshProgress,
};
use crate::raw::{AlignedBuffer, BlockIo, io_alignment};

/// Default read/rewrite granularity. Also the cancellation granularity.
pub const DEFAULT_CHUNK_SIZE: u64 = 4 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum RefreshError {
    #[error("device reports zero bytes")]
    EmptyDevice,
    #[error("unsupported logical sector size: {0}")]
    InvalidSectorSize(u32),
    #[error("device size {size} is not a multiple of logical sector size {sector}")]
    UnalignedDevice { size: u64, sector: u32 },
    #[error("occupied-only refresh produced no byte ranges")]
    NoRanges,
    #[error("total size of refresh byte ranges overflowed")]
    InvalidRangeSum,
    #[error("byte range at offset {offset} length {len} overflows")]
    RangeOverflow { offset: u64, len: u64 },
    #[error("byte range at offset {offset} length {len} is outside device size {total}")]
    RangeOutOfBounds { offset: u64, len: u64, total: u64 },
    #[error(
        "byte range at offset {offset} length {len} is not aligned to logical sector size {sector}"
    )]
    UnalignedRange { offset: u64, len: u64, sector: u32 },
    #[error("not enough memory to store verification hashes for {chunks} chunks")]
    HashMemory { chunks: u64 },
    #[error("read failed at byte offset {offset}: {source}")]
    Read {
        offset: u64,
        #[source]
        source: io::Error,
    },
    #[error("write failed at byte offset {offset}: {source}")]
    Write {
        offset: u64,
        #[source]
        source: io::Error,
    },
    #[error("flush failed after writing: {source}")]
    Flush {
        #[source]
        source: io::Error,
    },
    #[error("cache invalidation failed before verification: {source}")]
    InvalidateCache {
        #[source]
        source: io::Error,
    },
    #[error("verification read failed at byte offset {offset}: {source}")]
    VerifyRead {
        offset: u64,
        #[source]
        source: io::Error,
    },
    #[error("verification mismatch at byte offset {offset} (chunk {chunk})")]
    VerifyMismatch { offset: u64, chunk: u64 },
}

/// Refresh every logical block of `io` in place.
///
/// Pass 1 reads a chunk, hashes it when verification is enabled, and writes
/// the identical bytes back to the same offset. After flushing and dropping
/// read caches, the optional pass 2 re-reads every chunk and compares hashes.
///
/// Cancellation is observed only between chunks. A chunk that has started is
/// always written and the data written so far is flushed before returning.
pub fn run_refresh<F>(
    io: &mut dyn BlockIo,
    options: RefreshOptions,
    cancel: &AtomicBool,
    progress: F,
) -> Result<RefreshCompletion, RefreshError>
where
    F: FnMut(RefreshProgress),
{
    run_refresh_ranges(io, options, None, cancel, progress)
}

/// Refresh only the supplied byte ranges (for example the occupied blocks of
/// a filesystem). If `ranges` is `None`, the whole device is refreshed.
pub fn run_refresh_ranges<F>(
    io: &mut dyn BlockIo,
    options: RefreshOptions,
    ranges: Option<&[ByteRange]>,
    cancel: &AtomicBool,
    progress: F,
) -> Result<RefreshCompletion, RefreshError>
where
    F: FnMut(RefreshProgress),
{
    run_refresh_ranges_with_chunk_size(io, options, ranges, cancel, progress, DEFAULT_CHUNK_SIZE)
}

#[cfg(test)]
fn run_refresh_with_chunk_size<F>(
    io: &mut dyn BlockIo,
    options: RefreshOptions,
    cancel: &AtomicBool,
    progress: F,
    requested_chunk_size: u64,
) -> Result<RefreshCompletion, RefreshError>
where
    F: FnMut(RefreshProgress),
{
    run_refresh_ranges_with_chunk_size(io, options, None, cancel, progress, requested_chunk_size)
}

fn run_refresh_ranges_with_chunk_size<F>(
    io: &mut dyn BlockIo,
    options: RefreshOptions,
    ranges: Option<&[ByteRange]>,
    cancel: &AtomicBool,
    mut progress: F,
    requested_chunk_size: u64,
) -> Result<RefreshCompletion, RefreshError>
where
    F: FnMut(RefreshProgress),
{
    let started = Instant::now();
    let total = io.size();
    if total == 0 {
        return Err(RefreshError::EmptyDevice);
    }

    let sector = io.sector_size();
    let alignment = io_alignment(sector).map_err(|_| RefreshError::InvalidSectorSize(sector))?;
    if !total.is_multiple_of(u64::from(sector)) {
        return Err(RefreshError::UnalignedDevice {
            size: total,
            sector,
        });
    }

    let mut chunk_size = requested_chunk_size.max(u64::from(sector));
    if chunk_size % u64::from(sector) != 0 {
        chunk_size = chunk_size
            .checked_add(u64::from(sector) - (chunk_size % u64::from(sector)))
            .ok_or(RefreshError::InvalidSectorSize(sector))?;
    }
    let chunk_len =
        usize::try_from(chunk_size).map_err(|_| RefreshError::InvalidSectorSize(sector))?;
    let chunks = build_chunks(ranges, total, sector, chunk_size)?;
    let chunks_total =
        u64::try_from(chunks.len()).map_err(|_| RefreshError::HashMemory { chunks: u64::MAX })?;
    let planned_total = chunks.iter().try_fold(0_u64, |sum, chunk| {
        sum.checked_add(chunk.len)
            .ok_or(RefreshError::InvalidRangeSum)
    })?;

    let mut buffer =
        AlignedBuffer::new(alignment, chunk_len).map_err(|_| RefreshError::HashMemory {
            chunks: chunks_total,
        })?;

    let mut hashes: Vec<[u8; 32]> = Vec::new();
    if options.verify {
        hashes
            .try_reserve_exact(chunks.len())
            .map_err(|_| RefreshError::HashMemory {
                chunks: chunks_total,
            })?;
    }

    let mut bytes_refreshed = 0_u64;
    let mut bytes_verified = 0_u64;

    progress(RefreshProgress {
        phase: RefreshPhase::Refreshing,
        bytes_done: 0,
        bytes_total: planned_total,
        chunks_done: 0,
        chunks_total,
        bytes_refreshed: 0,
        bytes_verified: 0,
        current_offset: 0,
        elapsed: started.elapsed(),
        phase_elapsed: started.elapsed(),
    });

    // Pass 1: read, optionally hash, rewrite identical bytes.
    for (index, chunk_spec) in chunks.iter().enumerate() {
        let index_u64 = index as u64;
        if cancel.load(Ordering::Relaxed) {
            // Never leave a partially written chunk or dirty write cache behind.
            io.flush()
                .map_err(|source| RefreshError::Flush { source })?;
            return Ok(RefreshCompletion::Cancelled {
                bytes_refreshed,
                bytes_verified: 0,
                chunks_done: index_u64,
                chunks_total,
                phase: RefreshPhase::Refreshing,
            });
        }

        let offset = chunk_spec.offset;
        let len = chunk_spec.len as usize;
        let chunk = &mut buffer.as_mut_slice()[..len];

        io.read_exact_at(offset, chunk)
            .map_err(|source| RefreshError::Read { offset, source })?;
        if options.verify {
            hashes.push(*blake3::hash(chunk).as_bytes());
        }
        io.write_all_at(offset, chunk)
            .map_err(|source| RefreshError::Write { offset, source })?;

        bytes_refreshed += len as u64;
        progress(RefreshProgress {
            phase: RefreshPhase::Refreshing,
            bytes_done: bytes_refreshed,
            bytes_total: planned_total,
            chunks_done: index_u64 + 1,
            chunks_total,
            bytes_refreshed,
            bytes_verified: 0,
            current_offset: offset,
            elapsed: started.elapsed(),
            phase_elapsed: started.elapsed(),
        });
    }

    io.flush()
        .map_err(|source| RefreshError::Flush { source })?;
    io.invalidate_cache()
        .map_err(|source| RefreshError::InvalidateCache { source })?;

    // Pass 2: re-read and compare against the hashes from pass 1.
    if options.verify {
        let verify_phase_started = Instant::now();
        progress(RefreshProgress {
            phase: RefreshPhase::Verifying,
            bytes_done: 0,
            bytes_total: planned_total,
            chunks_done: 0,
            chunks_total,
            bytes_refreshed,
            bytes_verified: 0,
            current_offset: 0,
            elapsed: started.elapsed(),
            phase_elapsed: verify_phase_started.elapsed(),
        });

        for (index, chunk_spec) in chunks.iter().enumerate() {
            let index_u64 = index as u64;
            if cancel.load(Ordering::Relaxed) {
                return Ok(RefreshCompletion::Cancelled {
                    bytes_refreshed,
                    bytes_verified,
                    chunks_done: index_u64,
                    chunks_total,
                    phase: RefreshPhase::Verifying,
                });
            }

            let offset = chunk_spec.offset;
            let len = chunk_spec.len as usize;
            let chunk = &mut buffer.as_mut_slice()[..len];

            io.read_exact_at(offset, chunk)
                .map_err(|source| RefreshError::VerifyRead { offset, source })?;
            let actual = *blake3::hash(chunk).as_bytes();
            if actual != hashes[index] {
                return Err(RefreshError::VerifyMismatch {
                    offset,
                    chunk: index_u64,
                });
            }

            bytes_verified += len as u64;
            progress(RefreshProgress {
                phase: RefreshPhase::Verifying,
                bytes_done: bytes_verified,
                bytes_total: planned_total,
                chunks_done: index_u64 + 1,
                chunks_total,
                bytes_refreshed,
                bytes_verified,
                current_offset: offset,
                elapsed: started.elapsed(),
                phase_elapsed: verify_phase_started.elapsed(),
            });
        }
    }

    let elapsed = started.elapsed();
    let final_offset = chunks
        .last()
        .map(|chunk| chunk.offset + chunk.len.saturating_sub(1))
        .unwrap_or(0);
    progress(RefreshProgress {
        phase: RefreshPhase::Finishing,
        bytes_done: planned_total,
        bytes_total: planned_total,
        chunks_done: chunks_total,
        chunks_total,
        bytes_refreshed,
        bytes_verified,
        current_offset: final_offset,
        elapsed,
        phase_elapsed: elapsed,
    });

    Ok(RefreshCompletion::Completed(RefreshOutcome {
        bytes_refreshed,
        bytes_verified,
        verified: options.verify,
        chunks_total,
        elapsed,
    }))
}

fn build_chunks(
    ranges: Option<&[ByteRange]>,
    total: u64,
    sector: u32,
    chunk_size: u64,
) -> Result<Vec<ByteRange>, RefreshError> {
    let sector_u64 = u64::from(sector);
    let merged = match ranges {
        None => vec![ByteRange {
            offset: 0,
            len: total,
        }],
        Some(ranges) => {
            let mut checked = Vec::with_capacity(ranges.len());
            for range in ranges {
                if range.len == 0 {
                    continue;
                }
                let end =
                    range
                        .offset
                        .checked_add(range.len)
                        .ok_or(RefreshError::RangeOverflow {
                            offset: range.offset,
                            len: range.len,
                        })?;
                if end > total {
                    return Err(RefreshError::RangeOutOfBounds {
                        offset: range.offset,
                        len: range.len,
                        total,
                    });
                }
                if !range.offset.is_multiple_of(sector_u64) || !range.len.is_multiple_of(sector_u64)
                {
                    return Err(RefreshError::UnalignedRange {
                        offset: range.offset,
                        len: range.len,
                        sector,
                    });
                }
                checked.push(*range);
            }
            if checked.is_empty() {
                return Err(RefreshError::NoRanges);
            }
            checked.sort_by_key(|range| (range.offset, range.len));
            let mut merged: Vec<ByteRange> = Vec::with_capacity(checked.len());
            for range in checked {
                let end = range.offset + range.len;
                if let Some(last) = merged.last_mut() {
                    let last_end = last.offset + last.len;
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
    };

    let mut chunks = Vec::new();
    for range in merged {
        let end = range.offset + range.len;
        let mut offset = range.offset;
        while offset < end {
            let len = (end - offset).min(chunk_size);
            chunks.push(ByteRange { offset, len });
            offset += len;
        }
    }
    if chunks.is_empty() {
        return Err(RefreshError::NoRanges);
    }
    Ok(chunks)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    /// In-memory block device with fault injection.
    struct TestIo {
        data: Vec<u8>,
        sector: u32,
        read_error_at: Option<u64>,
        write_error_at: Option<u64>,
        flush_error: bool,
        invalidate_error: bool,
        corrupt_verify_at: Option<u64>,
        cache_invalidated: bool,
        flush_count: usize,
        reads: usize,
        writes: usize,
        fail_read_after_first_pass: bool,
        first_pass_reads: usize,
        read_offsets: Vec<u64>,
        write_offsets: Vec<u64>,
    }

    impl TestIo {
        fn new(size: usize, sector: u32) -> Self {
            let mut data = vec![0_u8; size];
            for (index, byte) in data.iter_mut().enumerate() {
                *byte = (index % 251) as u8;
            }
            Self {
                data,
                sector,
                read_error_at: None,
                write_error_at: None,
                flush_error: false,
                invalidate_error: false,
                corrupt_verify_at: None,
                cache_invalidated: false,
                flush_count: 0,
                reads: 0,
                writes: 0,
                fail_read_after_first_pass: false,
                first_pass_reads: 0,
                read_offsets: Vec::new(),
                write_offsets: Vec::new(),
            }
        }
    }

    impl BlockIo for TestIo {
        fn size(&self) -> u64 {
            self.data.len() as u64
        }

        fn sector_size(&self) -> u32 {
            self.sector
        }

        fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            self.reads += 1;
            self.read_offsets.push(offset);
            let is_verify = self.cache_invalidated;
            if self.read_error_at == Some(offset) && !is_verify {
                return Err(io::Error::other("injected read error"));
            }
            if self.fail_read_after_first_pass && is_verify {
                return Err(io::Error::other("injected verify read error"));
            }
            if let Some(corrupt_at) = self.corrupt_verify_at
                && is_verify
                && offset == corrupt_at
            {
                // Flip one byte only after the write pass has supposedly completed.
                self.data[offset as usize] ^= 0x01;
            }
            let end = offset as usize + buf.len();
            buf.copy_from_slice(&self.data[offset as usize..end]);
            if !is_verify {
                self.first_pass_reads += 1;
            }
            Ok(())
        }

        fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
            self.writes += 1;
            self.write_offsets.push(offset);
            if self.write_error_at == Some(offset) {
                return Err(io::Error::other("injected write error"));
            }
            let end = offset as usize + buf.len();
            self.data[offset as usize..end].copy_from_slice(buf);
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flush_count += 1;
            if self.flush_error {
                return Err(io::Error::other("injected flush error"));
            }
            Ok(())
        }

        fn invalidate_cache(&mut self) -> io::Result<()> {
            if self.invalidate_error {
                return Err(io::Error::other("injected cache error"));
            }
            self.cache_invalidated = true;
            Ok(())
        }
    }

    fn no_cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn verified_refresh_roundtrips_all_bytes_and_reports_progress() {
        let mut io = TestIo::new(10_240, 512);
        let original = io.data.clone();
        let mut events = Vec::new();
        let result = run_refresh_with_chunk_size(
            &mut io,
            RefreshOptions {
                verify: true,
                occupied_only: false,
            },
            &no_cancel(),
            |event| events.push(event),
            2048,
        )
        .unwrap();

        assert_eq!(io.data, original);
        assert_eq!(io.reads, 10); // five chunks in each pass
        assert_eq!(io.writes, 5);
        assert_eq!(io.flush_count, 1);
        assert!(io.cache_invalidated);

        match result {
            RefreshCompletion::Completed(outcome) => {
                assert_eq!(outcome.bytes_refreshed, 10_240);
                assert_eq!(outcome.bytes_verified, 10_240);
                assert!(outcome.verified);
                assert_eq!(outcome.chunks_total, 5);
            }
            other => panic!("unexpected result: {other:?}"),
        }

        let phases: Vec<RefreshPhase> = events.iter().map(|event| event.phase).collect();
        assert_eq!(phases[0], RefreshPhase::Refreshing);
        assert!(phases.contains(&RefreshPhase::Verifying));
        assert_eq!(*phases.last().unwrap(), RefreshPhase::Finishing);
        let refresh_events: Vec<_> = events
            .iter()
            .filter(|event| event.phase == RefreshPhase::Refreshing)
            .collect();
        assert_eq!(refresh_events.len(), 6);
        assert!(
            refresh_events
                .windows(2)
                .all(|pair| pair[0].bytes_done <= pair[1].bytes_done)
        );
        assert_eq!(refresh_events.last().unwrap().bytes_done, 10_240);
    }

    #[test]
    fn unverified_refresh_rewrites_once_without_second_pass() {
        let mut io = TestIo::new(4096, 512);
        let original = io.data.clone();
        let mut events = Vec::new();
        let result = run_refresh_with_chunk_size(
            &mut io,
            RefreshOptions {
                verify: false,
                occupied_only: false,
            },
            &no_cancel(),
            |event| events.push(event),
            4096,
        )
        .unwrap();

        assert_eq!(io.data, original);
        assert_eq!(io.reads, 1);
        assert_eq!(io.writes, 1);
        assert!(io.cache_invalidated);
        assert!(
            events
                .iter()
                .all(|event| event.phase != RefreshPhase::Verifying)
        );
        match result {
            RefreshCompletion::Completed(outcome) => {
                assert!(!outcome.verified);
                assert_eq!(outcome.bytes_refreshed, 4096);
                assert_eq!(outcome.bytes_verified, 0);
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn verification_detects_single_byte_mismatch() {
        let mut io = TestIo::new(6144, 512);
        io.corrupt_verify_at = Some(4096);
        let error = run_refresh_with_chunk_size(
            &mut io,
            RefreshOptions {
                verify: true,
                occupied_only: false,
            },
            &no_cancel(),
            |_| {},
            4096,
        )
        .unwrap_err();
        match error {
            RefreshError::VerifyMismatch { offset, chunk } => {
                assert_eq!(offset, 4096);
                assert_eq!(chunk, 1);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn read_error_aborts_before_writing_that_chunk() {
        let mut io = TestIo::new(6144, 512);
        io.read_error_at = Some(4096);
        let error = run_refresh_with_chunk_size(
            &mut io,
            RefreshOptions {
                verify: true,
                occupied_only: false,
            },
            &no_cancel(),
            |_| {},
            4096,
        )
        .unwrap_err();
        assert!(matches!(error, RefreshError::Read { offset: 4096, .. }));
        assert_eq!(
            io.writes, 1,
            "only the chunk before the failing read is written"
        );
        assert_eq!(io.flush_count, 0);
    }

    #[test]
    fn write_error_reports_offset_and_never_verifies() {
        let mut io = TestIo::new(6144, 512);
        io.write_error_at = Some(4096);
        let error = run_refresh_with_chunk_size(
            &mut io,
            RefreshOptions {
                verify: true,
                occupied_only: false,
            },
            &no_cancel(),
            |_| {},
            4096,
        )
        .unwrap_err();
        assert!(matches!(error, RefreshError::Write { offset: 4096, .. }));
        assert!(!io.cache_invalidated);
        assert_eq!(io.flush_count, 0);
    }

    #[test]
    fn flush_and_cache_errors_abort_before_verification() {
        let mut io = TestIo::new(4096, 512);
        io.flush_error = true;
        let error = run_refresh_with_chunk_size(
            &mut io,
            RefreshOptions {
                verify: true,
                occupied_only: false,
            },
            &no_cancel(),
            |_| {},
            4096,
        )
        .unwrap_err();
        assert!(matches!(error, RefreshError::Flush { .. }));

        let mut io = TestIo::new(4096, 512);
        io.invalidate_error = true;
        let error = run_refresh_with_chunk_size(
            &mut io,
            RefreshOptions {
                verify: true,
                occupied_only: false,
            },
            &no_cancel(),
            |_| {},
            4096,
        )
        .unwrap_err();
        assert!(matches!(error, RefreshError::InvalidateCache { .. }));
        assert_eq!(io.reads, 1);
    }

    #[test]
    fn verification_read_error_is_reported() {
        let mut io = TestIo::new(4096, 512);
        io.fail_read_after_first_pass = true;
        let error = run_refresh_with_chunk_size(
            &mut io,
            RefreshOptions {
                verify: true,
                occupied_only: false,
            },
            &no_cancel(),
            |_| {},
            4096,
        )
        .unwrap_err();
        assert!(matches!(error, RefreshError::VerifyRead { offset: 0, .. }));
    }

    #[test]
    fn cancellation_is_observed_between_refresh_chunks() {
        let mut io = TestIo::new(16_384, 512);
        let original = io.data.clone();
        let cancel = AtomicBool::new(false);
        let mut seen = 0;
        let result = run_refresh_with_chunk_size(
            &mut io,
            RefreshOptions {
                verify: true,
                occupied_only: false,
            },
            &cancel,
            |_| {
                seen += 1;
                // Ask to stop after the second chunk completes.
                if seen == 3 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            4096,
        )
        .unwrap();

        assert_eq!(io.data, original);
        assert_eq!(io.writes, 2);
        assert_eq!(io.flush_count, 1, "partial refresh must still flush");
        assert_eq!(io.reads, 2);
        match result {
            RefreshCompletion::Cancelled {
                bytes_refreshed,
                bytes_verified,
                chunks_done,
                chunks_total,
                phase,
            } => {
                assert_eq!(bytes_refreshed, 8192);
                assert_eq!(bytes_verified, 0);
                assert_eq!(chunks_done, 2);
                assert_eq!(chunks_total, 4);
                assert_eq!(phase, RefreshPhase::Refreshing);
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn cancellation_is_observed_during_verification() {
        let mut io = TestIo::new(12_288, 512);
        let cancel = AtomicBool::new(false);
        let mut verify_events = 0;
        let result = run_refresh_with_chunk_size(
            &mut io,
            RefreshOptions {
                verify: true,
                occupied_only: false,
            },
            &cancel,
            |event| {
                if event.phase == RefreshPhase::Verifying {
                    verify_events += 1;
                    if verify_events == 2 {
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
            },
            4096,
        )
        .unwrap();

        assert_eq!(
            io.writes, 3,
            "all data was refreshed before verification stopped"
        );
        match result {
            RefreshCompletion::Cancelled {
                bytes_refreshed,
                bytes_verified,
                chunks_done,
                chunks_total,
                phase,
            } => {
                assert_eq!(bytes_refreshed, 12_288);
                assert_eq!(bytes_verified, 4096);
                assert_eq!(chunks_done, 1);
                assert_eq!(chunks_total, 3);
                assert_eq!(phase, RefreshPhase::Verifying);
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn rejects_empty_or_misaligned_devices() {
        let mut empty = TestIo::new(0, 512);
        assert!(matches!(
            run_refresh_with_chunk_size(
                &mut empty,
                RefreshOptions::default(),
                &no_cancel(),
                |_| {},
                4096
            ),
            Err(RefreshError::EmptyDevice)
        ));

        let mut misaligned = TestIo::new(1000, 512);
        assert!(matches!(
            run_refresh_with_chunk_size(
                &mut misaligned,
                RefreshOptions::default(),
                &no_cancel(),
                |_| {},
                4096
            ),
            Err(RefreshError::UnalignedDevice {
                size: 1000,
                sector: 512
            })
        ));

        let mut bad_sector = TestIo::new(4096, 500);
        assert!(matches!(
            run_refresh_with_chunk_size(
                &mut bad_sector,
                RefreshOptions::default(),
                &no_cancel(),
                |_| {},
                4096
            ),
            Err(RefreshError::InvalidSectorSize(500))
        ));
    }

    #[test]
    fn occupied_ranges_only_read_and_write_selected_chunks() {
        let mut io = TestIo::new(20 * 4096, 512);
        let original = io.data.clone();
        let ranges = [
            ByteRange {
                offset: 4096,
                len: 4096,
            },
            ByteRange {
                offset: 12_288,
                len: 8192,
            },
        ];
        let mut events = Vec::new();
        let result = run_refresh_ranges_with_chunk_size(
            &mut io,
            RefreshOptions {
                verify: true,
                occupied_only: true,
            },
            Some(&ranges),
            &no_cancel(),
            |event| events.push(event),
            4096,
        )
        .unwrap();

        assert_eq!(io.data, original);
        assert_eq!(io.write_offsets, vec![4096, 12_288, 16_384]);
        assert_eq!(
            io.read_offsets,
            vec![4096, 12_288, 16_384, 4096, 12_288, 16_384]
        );
        match result {
            RefreshCompletion::Completed(outcome) => {
                assert_eq!(outcome.bytes_refreshed, 12_288);
                assert_eq!(outcome.bytes_verified, 12_288);
                assert!(outcome.verified);
                assert_eq!(outcome.chunks_total, 3);
            }
            other => panic!("unexpected result: {other:?}"),
        }
        let refresh_events: Vec<_> = events
            .iter()
            .filter(|event| event.phase == RefreshPhase::Refreshing)
            .collect();
        assert_eq!(refresh_events.first().unwrap().bytes_total, 12_288);
        assert_eq!(refresh_events.last().unwrap().bytes_done, 12_288);
        let verify_events: Vec<_> = events
            .iter()
            .filter(|event| event.phase == RefreshPhase::Verifying)
            .collect();
        assert_eq!(verify_events.first().unwrap().bytes_total, 12_288);
        assert_eq!(verify_events.last().unwrap().bytes_done, 12_288);
        assert_eq!(events.last().unwrap().bytes_total, 12_288);
        assert_eq!(events.last().unwrap().current_offset, 20_479);
    }

    #[test]
    fn range_verification_mismatch_reports_planned_chunk_index() {
        let mut io = TestIo::new(20 * 4096, 512);
        io.corrupt_verify_at = Some(12_288);
        let ranges = [
            ByteRange {
                offset: 4096,
                len: 4096,
            },
            ByteRange {
                offset: 12_288,
                len: 8192,
            },
        ];
        let error = run_refresh_ranges_with_chunk_size(
            &mut io,
            RefreshOptions {
                verify: true,
                occupied_only: true,
            },
            Some(&ranges),
            &no_cancel(),
            |_| {},
            4096,
        )
        .unwrap_err();
        match error {
            RefreshError::VerifyMismatch { offset, chunk } => {
                assert_eq!(offset, 12_288);
                assert_eq!(chunk, 1);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn rejects_invalid_or_empty_ranges() {
        let mut io = TestIo::new(8192, 512);
        let cancel = no_cancel();
        let empty: [ByteRange; 0] = [];
        assert!(matches!(
            run_refresh_ranges_with_chunk_size(
                &mut io,
                RefreshOptions::default(),
                Some(&empty),
                &cancel,
                |_| {},
                4096
            ),
            Err(RefreshError::NoRanges)
        ));

        let unaligned = [ByteRange {
            offset: 100,
            len: 1024,
        }];
        assert!(matches!(
            run_refresh_ranges_with_chunk_size(
                &mut io,
                RefreshOptions::default(),
                Some(&unaligned),
                &cancel,
                |_| {},
                4096
            ),
            Err(RefreshError::UnalignedRange {
                offset: 100,
                len: 1024,
                sector: 512
            })
        ));

        let out_of_bounds = [ByteRange {
            offset: 4096,
            len: 8192,
        }];
        assert!(matches!(
            run_refresh_ranges_with_chunk_size(
                &mut io,
                RefreshOptions::default(),
                Some(&out_of_bounds),
                &cancel,
                |_| {},
                4096
            ),
            Err(RefreshError::RangeOutOfBounds {
                offset: 4096,
                len: 8192,
                total: 8192
            })
        ));
        assert_eq!(io.reads, 0);
        assert_eq!(io.writes, 0);
    }

    #[test]
    fn chunk_size_rounds_up_to_sector_multiple() {
        let mut io = TestIo::new(16_384, 4096);
        let result = run_refresh_with_chunk_size(
            &mut io,
            RefreshOptions {
                verify: false,
                occupied_only: false,
            },
            &no_cancel(),
            |_| {},
            5000,
        )
        .unwrap();
        match result {
            RefreshCompletion::Completed(outcome) => {
                assert_eq!(outcome.chunks_total, 2);
                assert_eq!(io.writes, 2);
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }
}
