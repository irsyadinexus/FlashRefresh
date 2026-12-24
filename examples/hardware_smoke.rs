//! Bounded hardware smoke test for the production raw-device path.
//!
//! This developer tool does NOT run a full refresh. It reads a small region
//! well inside the device, writes the identical bytes back, flushes, drops
//! caches, re-reads, and compares BLAKE3 hashes. Use only on test media whose
//! contents you can afford to lose.
//!
//! Example (elevated/root, 8 MiB at the 1 GiB offset):
//! `cargo run --example hardware_smoke -- --device-id 2 --offset-mib 1024 --size-mib 8 --write`

use std::process::ExitCode;

use clap::Parser;
use flashrefresh::devices;
use flashrefresh::raw::{AlignedBuffer, PreparedDevice, io_alignment};

const MIB: u64 = 1024 * 1024;
const SAFETY_MARGIN: u64 = 16 * MIB;
const MAX_REGION: u64 = 64 * MIB;

#[derive(Debug, Parser)]
#[command(about = "Bounded read/rewrite/verify test of the production raw-device path")]
struct Args {
    /// Device id shown by `flashrefresh list`
    #[arg(long)]
    device_id: String,
    /// Offset in MiB from the start of the raw device (must be >= 16 MiB from either end)
    #[arg(long)]
    offset_mib: u64,
    /// Region size in MiB (1..=64, 4096-byte aligned)
    #[arg(long)]
    size_mib: u64,
    /// Actually write the identical bytes back (without this flag the tool only reads)
    #[arg(long)]
    write: bool,
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("hardware_smoke failed: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<(), String> {
    let devices = devices::list_devices().map_err(|error| devices::error_chain(&error))?;
    let device = devices
        .iter()
        .find(|device| device.id == args.device_id)
        .cloned()
        .ok_or_else(|| {
            format!(
                "device id {} not found among eligible removable devices",
                args.device_id
            )
        })?;
    println!(
        "target: id={} name={:?} bus={} size={} bytes sector={} raw={}",
        device.id, device.name, device.bus, device.size_bytes, device.sector_size, device.raw_path
    );

    let offset = args
        .offset_mib
        .checked_mul(MIB)
        .ok_or_else(|| "offset overflow".to_string())?;
    let length = args
        .size_mib
        .checked_mul(MIB)
        .ok_or_else(|| "size overflow".to_string())?;
    if length == 0 || length > MAX_REGION {
        return Err(format!(
            "size must be between 1 and {} MiB",
            MAX_REGION / MIB
        ));
    }
    if offset < SAFETY_MARGIN || offset.saturating_add(length) + SAFETY_MARGIN > device.size_bytes {
        return Err(format!(
            "region [{offset}, {}) is too close to the device ends; keep at least {} MiB margin",
            offset + length,
            SAFETY_MARGIN / MIB
        ));
    }
    if offset % 4096 != 0 || length % 4096 != 0 {
        return Err("offset and size must be multiples of 4096 bytes".to_string());
    }

    println!(
        "region: offset={} bytes ({} MiB), length={} bytes ({} MiB), write={}",
        offset,
        offset / MIB,
        length,
        length / MIB,
        args.write
    );

    let mut prepared =
        devices::prepare_device(&device).map_err(|error| devices::error_chain(&error))?;
    let outcome = exercise(&mut prepared, offset, length, args.write);
    let notes = prepared.release();
    for note in &notes {
        println!("note: {note}");
    }
    outcome
}

fn exercise(
    prepared: &mut PreparedDevice,
    offset: u64,
    length: u64,
    write: bool,
) -> Result<(), String> {
    let io = prepared.io();
    let sector = io.sector_size();
    if !offset.is_multiple_of(u64::from(sector)) || !length.is_multiple_of(u64::from(sector)) {
        return Err(format!(
            "region is not aligned to the raw device logical sector size ({sector} bytes)"
        ));
    }
    let alignment = io_alignment(sector).map_err(|error| error.to_string())?;
    let len = usize::try_from(length).map_err(|_| "region too large for this host".to_string())?;

    let mut original = AlignedBuffer::new(alignment, len).map_err(|error| error.to_string())?;
    io.read_exact_at(offset, original.as_mut_slice())
        .map_err(|error| format!("initial read failed: {error}"))?;
    let original_hash = blake3::hash(original.as_slice());
    println!("read {} bytes, blake3={}", length, original_hash.to_hex());
    if !write {
        println!("read-only mode (--write not given); no bytes were written");
        return Ok(());
    }

    io.write_all_at(offset, original.as_slice())
        .map_err(|error| format!("rewrite failed: {error}"))?;
    io.flush()
        .map_err(|error| format!("flush failed: {error}"))?;
    io.invalidate_cache()
        .map_err(|error| format!("cache invalidation failed: {error}"))?;

    let mut readback = AlignedBuffer::new(alignment, len).map_err(|error| error.to_string())?;
    io.read_exact_at(offset, readback.as_mut_slice())
        .map_err(|error| format!("verification read failed: {error}"))?;
    let readback_hash = blake3::hash(readback.as_slice());
    println!(
        "rewrote identical bytes, flushed, invalidated cache, re-read {} bytes, blake3={}",
        length,
        readback_hash.to_hex()
    );
    if original_hash != readback_hash || original.as_slice() != readback.as_slice() {
        return Err("readback verification mismatch".to_string());
    }
    println!("HARDWARE SMOKE PASS: bounded region rewritten and verified byte-for-byte");
    Ok(())
}
