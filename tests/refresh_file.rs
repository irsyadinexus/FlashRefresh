use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use flashrefresh::model::{RefreshCompletion, RefreshOptions, RefreshPhase, RefreshProgress};
use flashrefresh::raw::FileBlockIo;
use flashrefresh::refresh::{RefreshError, run_refresh};

fn pattern_byte(index: u64) -> u8 {
    ((index.wrapping_mul(31) ^ (index >> 8)) & 0xFF) as u8
}

fn make_file(name: &str, size: usize) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    let data: Vec<u8> = (0..size as u64).map(pattern_byte).collect();
    fs::write(&path, data).unwrap();
    (dir, path)
}

#[test]
fn verified_refresh_rewrites_file_in_place_and_keeps_every_byte() {
    // Three chunks at the default 4 MiB size; last chunk is 512-byte aligned.
    let size = 9 * 1024 * 1024 + 512;
    let (_dir, path) = make_file("flash.img", size);
    let before = fs::read(&path).unwrap();

    let mut io = FileBlockIo::open(&path, 512).unwrap();
    let cancel = AtomicBool::new(false);
    let mut events: Vec<RefreshProgress> = Vec::new();
    let result = run_refresh(
        &mut io,
        RefreshOptions {
            verify: true,
            occupied_only: false,
        },
        &cancel,
        |event| {
            events.push(event);
        },
    )
    .unwrap();

    match result {
        RefreshCompletion::Completed(outcome) => {
            assert_eq!(outcome.bytes_refreshed, size as u64);
            assert_eq!(outcome.bytes_verified, size as u64);
            assert!(outcome.verified);
            assert_eq!(outcome.chunks_total, 3);
        }
        other => panic!("unexpected completion: {other:?}"),
    }
    assert_eq!(
        fs::read(&path).unwrap(),
        before,
        "refresh must not alter any byte"
    );
    assert_eq!(io.reads(), 6);
    assert_eq!(io.writes(), 3);

    let refreshing: Vec<&RefreshProgress> = events
        .iter()
        .filter(|event| event.phase == RefreshPhase::Refreshing)
        .collect();
    let verifying: Vec<&RefreshProgress> = events
        .iter()
        .filter(|event| event.phase == RefreshPhase::Verifying)
        .collect();
    assert_eq!(refreshing.first().unwrap().bytes_done, 0);
    assert_eq!(refreshing.last().unwrap().bytes_done, size as u64);
    assert_eq!(verifying.first().unwrap().bytes_done, 0);
    assert_eq!(verifying.last().unwrap().bytes_done, size as u64);
    assert_eq!(events.last().unwrap().phase, RefreshPhase::Finishing);
}

#[test]
fn verification_detects_on_disk_mutation_between_passes() {
    let size = 1024 * 1024;
    let (_dir, path) = make_file("mutate.img", size);

    let mut io = FileBlockIo::open(&path, 512).unwrap();
    let cancel = AtomicBool::new(false);
    let mutation_path = path.clone();
    let error = run_refresh(
        &mut io,
        RefreshOptions {
            verify: true,
            occupied_only: false,
        },
        &cancel,
        |event| {
            if event.phase == RefreshPhase::Refreshing && event.bytes_done == size as u64 {
                // Simulate corruption that happens after the rewrite pass but before verification.
                let mut file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&mutation_path)
                    .unwrap();
                file.seek(SeekFrom::Start(0)).unwrap();
                let mut byte = [0_u8; 1];
                file.read_exact(&mut byte).unwrap();
                byte[0] ^= 0xFF;
                file.seek(SeekFrom::Start(0)).unwrap();
                file.write_all(&byte).unwrap();
            }
        },
    )
    .unwrap_err();

    match error {
        RefreshError::VerifyMismatch { offset, chunk } => {
            assert_eq!(offset, 0);
            assert_eq!(chunk, 0);
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn cancellation_stops_between_chunks_and_preserves_file() {
    let size = 12 * 1024 * 1024;
    let (_dir, path) = make_file("cancel.img", size);
    let before = fs::read(&path).unwrap();

    let mut io = FileBlockIo::open(&path, 512).unwrap();
    let cancel = AtomicBool::new(false);
    let mut phases = Vec::new();
    let result = run_refresh(
        &mut io,
        RefreshOptions {
            verify: true,
            occupied_only: false,
        },
        &cancel,
        |event| {
            phases.push(event.phase);
            if event.phase == RefreshPhase::Refreshing && event.bytes_done > 0 {
                cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        },
    )
    .unwrap();

    match result {
        RefreshCompletion::Cancelled {
            bytes_refreshed,
            bytes_verified,
            chunks_done,
            chunks_total,
            phase,
        } => {
            assert_eq!(bytes_refreshed, 4 * 1024 * 1024);
            assert_eq!(bytes_verified, 0);
            assert_eq!(chunks_done, 1);
            assert_eq!(chunks_total, 3);
            assert_eq!(phase, RefreshPhase::Refreshing);
        }
        other => panic!("unexpected completion: {other:?}"),
    }
    assert_eq!(io.writes(), 1);
    assert!(phases.contains(&RefreshPhase::Refreshing));
    assert!(!phases.contains(&RefreshPhase::Verifying));
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn write_failure_on_read_only_file_aborts_before_verification() {
    let size = 4096;
    let (_dir, path) = make_file("readonly.img", size);
    let original = fs::read(&path).unwrap();

    let readonly = File::open(&path).unwrap();
    let mut io = FileBlockIo::new(readonly, 512).unwrap();
    let cancel = AtomicBool::new(false);
    let error = run_refresh(
        &mut io,
        RefreshOptions {
            verify: true,
            occupied_only: false,
        },
        &cancel,
        |_| {},
    )
    .unwrap_err();

    assert!(
        matches!(error, RefreshError::Write { offset: 0, .. }),
        "unexpected error: {error:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), original);
}
