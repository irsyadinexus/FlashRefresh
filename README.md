# FlashRefresh

[![CI](https://github.com/irsyadinexus/FlashRefresh/actions/workflows/ci.yml/badge.svg)](https://github.com/irsyadinexus/FlashRefresh/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Terminal app that rewrites removable flash media in place so the memory controller reprograms the stored data. It is intended for USB flash drives, SD cards, and microSD cards that sit unpowered for long periods and can lose data through NAND charge leakage.

FlashRefresh supports **Windows x64** and **Ubuntu Linux x64** (latest and 24.04+). It is a keyboard-driven TUI with a device picker, explicit confirmation, progress/ETA, safe cancellation, optional readback verification, and an optional **occupied-only** mode that skips free space.

> **Not a backup tool and not a repair tool.** Keep independent backups. Refresh rewrites data that is still readable; it cannot recover data that has already been lost.

## What it does

1. Lists only eligible removable flash media (USB flash, SD, microSD).
2. Lets you select a device, review what will happen, and arm the operation by typing `REFRESH`.
3. Unmounts or locks all volumes on the device and opens the raw device exclusively.
4. Rewrites logical blocks in place in 4 MiB chunks, using either:
   - **Full device (default):** every logical block, including free space.
   - **Occupied-only (selectable option):** scans the filesystem allocation metadata first, then rewrites only allocated filesystem blocks/clusters and filesystem metadata; free space is skipped.
   - **Refresh + verify (default):** read chunk -> hash -> write the identical bytes to the same offset; after the full write pass, flush, drop OS caches where applicable, re-read every planned chunk, and compare BLAKE3 hashes.
   - **Refresh only:** read -> write identical bytes -> flush, without the readback pass.
5. Reports progress, throughput, ETA, errors with byte offsets, and whether cancellation happened during allocation scanning, rewrite, or verification.
6. Releases the raw device and remounts/releases volumes according to platform behavior.

No bytes are intentionally changed or erased, and FlashRefresh never formats, partitions, or wipes a device. Full-device mode rewrites free space too; occupied-only mode skips free space using the filesystem's allocation map.

### Occupied-only mode

Select **Only occupied blocks (skip free space)** on the options screen. FlashRefresh then performs a read-only scan of the filesystem allocation metadata after unmounting/locking the device and before any write:

- **Supported filesystems:** FAT12, FAT16, FAT32, exFAT, NTFS, and ext2/3/4.
- **What is refreshed:** allocated clusters/blocks (files, directories, and allocated metadata files) plus filesystem metadata regions such as boot sectors, FAT copies, allocation bitmaps, root directories, NTFS `$Bitmap`/MFT allocated clusters, ext superblock/GDT/block bitmaps, and MBR/GPT partition-table metadata.
- **What is skipped:** free clusters/blocks and unallocated space.
- **Safety:** the scan is read-only. If the filesystem is unsupported, corrupt, or uses an unsupported feature, the refresh aborts before writing anything. Unsupported cases include unknown/raw volumes, ext `meta_bg` or `bigalloc`, and NTFS `$Bitmap` with an attribute list or compressed/encrypted data.
- **No content heuristics:** FlashRefresh does not guess that all-zero or all-`0xFF` blocks are empty. It uses the filesystem's own allocation map, so zero-filled files and filesystem metadata are still treated as occupied.
- **Progress:** the progress bar shows the planned occupied bytes, not the full device capacity. The mode line identifies occupied-only mode.
- **Cancellation:** cancelling during the allocation scan stops before any write. Cancelling during rewrite/verification behaves the same as full-device mode.

If your filesystem is not supported, disable occupied-only mode and use the full-device refresh.

### NAND retention: what refresh can and cannot do

NAND flash stores data as charge in memory cells. Charge leaks away over time, especially when the device is unpowered or hot. The flash controller normally handles error correction and wear leveling, but small removable devices do not reliably scrub data in the background.

Rewriting the logical blocks asks the controller to program those blocks again, typically onto fresh or refreshed physical cells through its flash translation layer. This can extend retention of the data that is present. FlashRefresh cannot:

- address physical NAND cells directly or force the controller's wear-leveling policy;
- guarantee a retention period or detect all latent failures;
- recover blocks that are already uncorrectable or repair bad blocks;
- replace periodic powered-on use recommended by the media vendor.

For long-term storage, refresh at least once a year while powered, follow the vendor's retention guidance, avoid hot storage, and keep backups. Avoid using FlashRefresh on SSDs and hard drives: this tool targets small removable flash media, and the Windows/Linux filters try to exclude non-flash drives.

## Download and run

Release artifacts are published on the [Releases page](https://github.com/irsyadinexus/FlashRefresh/releases):

| Platform | Artifact | What is inside |
|---|---|---|
| Windows x64 | `FlashRefresh-vX.Y.Z-windows-x64-portable.zip` | `FlashRefresh-vX.Y.Z-windows-x64-portable/FlashRefresh.exe`, README, LICENSE |
| Ubuntu Linux x64 (latest) | `FlashRefresh-vX.Y.Z-linux-x64.tar.gz` | `FlashRefresh-vX.Y.Z-linux-x64/flashrefresh`, `flashrefresh.png`, `flashrefresh.desktop`, README, LICENSE |

`SHA256SUMS.txt` is published with every release.

### Windows x64 (portable exe)

- `FlashRefresh.exe` is a single portable executable with a statically linked C runtime; no installer is required. The FlashRefresh icon and version metadata are embedded, so Windows Explorer shows the app icon instead of a blank default.
- Right-click `FlashRefresh.exe` and choose **Run as administrator** to refresh. Without elevation it still lists devices and explains that Administrator is required.
- From an elevated PowerShell:

```powershell
.\FlashRefresh.exe list
.\FlashRefresh.exe list --json
.\FlashRefresh.exe
```

### Ubuntu Linux x64 (latest)

- The binary is built on Ubuntu 24.04 and runs on Ubuntu 24.04 and newer (including the latest release) with glibc 2.39+.
- The archive includes `flashrefresh.png` (256 x 256 icon) and `flashrefresh.desktop` alongside the binary.
- Refreshing needs root privileges; listing works as a normal user:

```bash
./flashrefresh list
./flashrefresh list --json
sudo ./flashrefresh
```

- Optional desktop-menu integration (installs the binary into `~/.local/bin`, which Ubuntu includes in `PATH` by default):

```bash
install -Dm755 flashrefresh ~/.local/bin/flashrefresh
install -Dm644 flashrefresh.png ~/.local/share/icons/hicolor/256x256/apps/flashrefresh.png
install -Dm644 flashrefresh.desktop ~/.local/share/applications/flashrefresh.desktop
update-desktop-database ~/.local/share/applications 2>/dev/null || true
```

## Using the terminal menu

| Screen | Keys |
|---|---|
| Device list | `Up`/`Down` or `J`/`K` select, `Home`/`End` jump, `Enter` review, `R` rescan, `Q` quit |
| Options | `Up`/`Down` or `J`/`K` select an option, `Space` toggle selected, `V` toggle **Verify readback**, `O` toggle **Only occupied blocks**, `Enter` continue, `Esc` back, `Q` quit |
| Confirm | Type `REFRESH` exactly, `Backspace` delete, `Enter` start, `Esc` back, `Ctrl+C` quit |
| Running | `Esc`, `Q`, or `Ctrl+C` requests safe cancellation |
| Result | `Enter` rescan, `Esc` return to list, `Q` quit |

The terminal must be at least 80 x 24 and interactive. If stdin/stdout is not a TTY, `flashrefresh` exits with status 2 and points to `flashrefresh list`.

During a verified refresh, the progress bar tracks the current pass and is bounded by the planned bytes (device capacity in full mode, occupied bytes in occupied-only mode). It resets for the readback pass while the `Refreshed` and `Verified` totals keep accumulating.

### Refresh safety behavior

- **Eligibility checks:** boot/system/internal disks, fixed disks, read-only media, virtual devices, zero-size devices, active swap, and devices carrying critical system mounts are excluded.
- **Re-check before writing:** the device list is queried again; the selected device must still be present, eligible, and have the same capacity and raw path.
- **Unmount/lock:** mounted filesystems are flushed and unmounted synchronously (never lazy or force). Busy devices abort with instructions to close programs using them. The raw device is opened exclusively (`O_EXCL`).
- **Buffered-write avoidance:** Windows uses `FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH` and `FlushFileBuffers`; Linux uses `O_DIRECT`, `fsync`, and `BLKFLSBUF` before verification.
- **Chunk alignment:** 4 MiB chunks, 4096-byte-aligned buffers, sector-aligned offsets/lengths, and a final-chunk check against the logical sector size. Occupied-only ranges are rounded outward to logical-sector boundaries when a filesystem allocation unit is smaller than the device sector.
- **Allocation scan:** occupied-only mode reads filesystem allocation metadata through the same raw device after unmount/lock, validates the filesystem layout, and aborts before any write on unsupported/corrupt metadata. The scan is cancellable and read-only.
- **Cancellation:** checked only between chunks. A started chunk always finishes and writes are flushed before the device is released. Cancelling during verification leaves the rewrite complete but verification incomplete; cancelling during the allocation scan writes nothing. The result screen says which happened.
- **Errors:** allocation-scan, read, write, flush, cache-invalidation, verification-read, and hash-mismatch failures abort with the phase, chunk, and byte offset. No silent retries are performed.

### Platform behavior

| | Windows x64 | Ubuntu x64 |
|---|---|---|
| Detection | `Get-Disk`, `Get-Partition`, `Get-Volume`, `Win32_DiskDrive` | `lsblk --json` + sysfs |
| Accepted media | BusType `USB` with `Removable Media`, or `SD`/`MMC`; boot, system, offline, read-only excluded | Whole disks with `rm=1`, or non-rotational USB transport; `mmcblk` requires `rm=1`; read-only, active swap, critical/live mounts, virtual devices excluded |
| Prepare | Opens volume handles (no trailing backslash, backup semantics), `FSCTL_LOCK_VOLUME`, `FSCTL_DISMOUNT_VOLUME` | `umount2(..., 0)` for every mount point; `O_RDWR \| O_EXCL \| O_DIRECT` on the block device; size verified with `lseek` |
| After refresh | Volume locks released; Windows remounts the volumes automatically. Reconnect the drive if Explorer does not show it. | Device is left safely unmounted; unplug and reconnect it before accessing files. |
| Privilege | Administrator | `sudo` / root |

USB drives that lie about their media type (reporting fixed/external hard-disk media instead of removable media) are intentionally not listed. External USB HDDs/SSDs are excluded where the OS exposes that distinction. Verify the device identity and capacity on the confirmation screen before starting.

### Unsigned binaries

No code-signing certificates are available for this project:

- **Windows:** the exe is not Authenticode-signed, so SmartScreen may warn on first run.
- **Linux:** the binary is unsigned.

## Build from source

Requirements: Rust 1.88 or newer (edition 2024; the codebase uses let chains). Platform tools are `powershell.exe` on Windows and `lsblk` from util-linux on Linux. Windows builds also need the Windows SDK resource compiler (`rc.exe`) for MSVC or MinGW `windres` for GNU to embed the icon and version metadata.

```bash
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

Release builds:

```bash
# Windows (portable exe with statically linked CRT)
set RUSTFLAGS=-C target-feature=+crt-static
cargo build --release --target x86_64-pc-windows-msvc

# Ubuntu x64
cargo build --release --target x86_64-unknown-linux-gnu
```

CI runs formatting, clippy, tests, a release build, and real `list` smoke tests on Windows and Ubuntu. On a `v*` tag, the release workflow builds the portable artifacts, generates `SHA256SUMS.txt`, and publishes a GitHub Release.

### Hardware smoke helper

`examples/hardware_smoke.rs` exercises the production prepare/raw-I/O/flush/invalidate/release path on a small bounded region inside a device (1-64 MiB, at least 16 MiB from both ends). It requires an elevated/root shell and `--write` to actually rewrite bytes. Use it only on test media you can afford to lose:

```bash
cargo run --example hardware_smoke -- --device-id 2 --offset-mib 1024 --size-mib 8
cargo run --example hardware_smoke -- --device-id 2 --offset-mib 1024 --size-mib 8 --write
```

Without `--write`, the helper only reads the region and prints its hash. The full refresh engine is covered by file-backed integration tests in `tests/refresh_file.rs`.

### Verification status

- Windows: full unit/integration suite passes; device enumeration was verified with an attached 64 GB USB flash drive; the bounded production raw-device smoke test passed (8 MiB rewritten, flushed, cache-invalidated, re-read, and hash-verified byte-for-byte; exFAT volume remounted and free space unchanged); the TUI was driven in a real PTY.
- Occupied-only scanning: covered by synthetic FAT12/16/32, exFAT, NTFS, and ext4 images plus end-to-end tests that verify only occupied ranges are written. A read-only scan of the attached 58 GiB exFAT USB volume matched the volume's used-byte count exactly (274,726,912 bytes of allocated cluster data plus boot/FAT metadata). Validate occupied-only mode on spare media before relying on it for critical data.
- Linux: compiled for `x86_64-unknown-linux-gnu`, parser/engine/TUI tests pass, and CI builds and runs `--version`, `--help`, and `list` on Ubuntu. Raw block-device rewrite on real Linux hardware should be validated on spare media before relying on it.

## License

MIT. See [LICENSE](LICENSE).
