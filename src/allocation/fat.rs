use std::sync::atomic::AtomicBool;

use super::{AllocationError, Reader, RunBuilder, check_cancel, corrupt, read_u16, read_u32};
use crate::model::ByteRange;

pub(crate) fn scan(
    reader: &mut Reader<'_>,
    base: u64,
    volume_size: u64,
    label: &str,
    cancel: &AtomicBool,
) -> Result<Vec<ByteRange>, AllocationError> {
    check_cancel(cancel)?;
    let boot = reader.read_vec(base, 512)?;
    if boot.len() < 512 || boot[510] != 0x55 || boot[511] != 0xAA {
        return Err(corrupt(label, "FAT", "invalid boot sector signature"));
    }

    let bps = u64::from(read_u16(&boot, 11));
    let spc = u64::from(boot[13]);
    let reserved = u64::from(read_u16(&boot, 14));
    let num_fats = u64::from(boot[16]);
    let root_entries = u64::from(read_u16(&boot, 17));
    let total_sectors = {
        let total16 = u64::from(read_u16(&boot, 19));
        if total16 != 0 {
            total16
        } else {
            u64::from(read_u32(&boot, 32))
        }
    };
    let fat16 = u64::from(read_u16(&boot, 22));
    let fat32 = u64::from(read_u32(&boot, 36));

    if !(512..=4096).contains(&bps) || !bps.is_power_of_two() {
        return Err(corrupt(
            label,
            "FAT",
            format!("unsupported bytes per sector {bps}"),
        ));
    }
    if !spc.is_power_of_two() || spc == 0 || spc > 128 {
        return Err(corrupt(
            label,
            "FAT",
            format!("invalid sectors per cluster {spc}"),
        ));
    }
    if reserved == 0 || !(1..=2).contains(&num_fats) {
        return Err(corrupt(
            label,
            "FAT",
            "invalid reserved-sector count or number of FATs",
        ));
    }
    if total_sectors == 0 {
        return Err(corrupt(label, "FAT", "volume has no sectors"));
    }
    let fat_sectors = if fat16 != 0 { fat16 } else { fat32 };
    if fat_sectors == 0 {
        return Err(corrupt(label, "FAT", "FAT size is zero"));
    }

    let root_dir_sectors = root_entries
        .checked_mul(32)
        .ok_or_else(|| corrupt(label, "FAT", "root directory size overflow"))?
        .div_ceil(bps);
    let data_start_sector = reserved
        .checked_add(
            num_fats
                .checked_mul(fat_sectors)
                .ok_or_else(|| corrupt(label, "FAT", "FAT area size overflow"))?,
        )
        .and_then(|value| value.checked_add(root_dir_sectors))
        .ok_or_else(|| corrupt(label, "FAT", "filesystem layout overflow"))?;
    if data_start_sector >= total_sectors {
        return Err(corrupt(
            label,
            "FAT",
            "metadata regions exceed the volume size",
        ));
    }
    let data_sectors = total_sectors - data_start_sector;
    let cluster_count = data_sectors / spc;
    if cluster_count == 0 {
        return Err(corrupt(label, "FAT", "no data clusters"));
    }
    let fat_type = if cluster_count < 4085 {
        12
    } else if cluster_count < 65525 {
        16
    } else {
        32
    };
    if fat_type == 32 && fat16 != 0 {
        return Err(corrupt(
            label,
            "FAT",
            "FAT32 BPB contains a 16-bit FAT size",
        ));
    }
    if fat_type != 32 && fat16 == 0 {
        return Err(corrupt(
            label,
            "FAT",
            "FAT12/16 BPB is missing its 16-bit FAT size",
        ));
    }

    let fs_bytes = total_sectors
        .checked_mul(bps)
        .ok_or_else(|| corrupt(label, "FAT", "filesystem size overflow"))?;
    if fs_bytes > volume_size {
        return Err(corrupt(
            label,
            "FAT",
            format!("filesystem size {fs_bytes} exceeds volume size {volume_size}"),
        ));
    }
    let cluster_bytes = spc
        .checked_mul(bps)
        .ok_or_else(|| corrupt(label, "FAT", "cluster size overflow"))?;
    let data_start = data_start_sector * bps;
    let data_end = data_start
        .checked_add(cluster_count * cluster_bytes)
        .ok_or_else(|| corrupt(label, "FAT", "cluster heap overflow"))?;
    if data_end > fs_bytes {
        return Err(corrupt(
            label,
            "FAT",
            "cluster heap extends past the filesystem size",
        ));
    }
    let fat_start = reserved * bps;
    let fat_bytes = fat_sectors
        .checked_mul(bps)
        .ok_or_else(|| corrupt(label, "FAT", "FAT region size overflow"))?;
    let fat_region = fat_bytes
        .checked_mul(num_fats)
        .ok_or_else(|| corrupt(label, "FAT", "FAT copies size overflow"))?;
    if fat_start + fat_region > data_start {
        return Err(corrupt(label, "FAT", "FAT copies overlap data area"));
    }

    let max_cluster = cluster_count + 1;
    let entries_capacity = match fat_type {
        32 => fat_bytes / 4,
        16 => fat_bytes / 2,
        _ => fat_bytes.saturating_mul(2) / 3,
    };
    if max_cluster >= entries_capacity {
        return Err(corrupt(
            label,
            "FAT",
            format!(
                "cluster count {cluster_count} does not fit in the {fat_type}-bit FAT ({entries_capacity} entries)"
            ),
        ));
    }

    let mut ranges = vec![
        ByteRange {
            offset: 0,
            len: reserved * bps,
        },
        ByteRange {
            offset: fat_start,
            len: fat_region,
        },
    ];
    if root_dir_sectors > 0 {
        ranges.push(ByteRange {
            offset: data_start_sector * bps - root_dir_sectors * bps,
            len: root_dir_sectors * bps,
        });
    }

    if fat_type == 32 {
        let root_cluster = u64::from(read_u32(&boot, 44));
        if !(2..=max_cluster).contains(&root_cluster) {
            return Err(corrupt(
                label,
                "FAT",
                format!("invalid FAT32 root cluster {root_cluster}"),
            ));
        }
        // Ensure the root directory cluster is always included even if its FAT
        // entry were damaged.
        ranges.push(ByteRange {
            offset: data_start + (root_cluster - 2) * cluster_bytes,
            len: cluster_bytes,
        });
    }

    let data_start_for_runs = data_start;
    let mut builder = RunBuilder::new(move |first, count| ByteRange {
        offset: data_start_for_runs + (first - 2) * cluster_bytes,
        len: count * cluster_bytes,
    });

    match fat_type {
        12 => {
            let last_byte = max_cluster + max_cluster / 2 + 2;
            let read_len = last_byte.min(fat_bytes);
            let fat = reader.read_vec(base + fat_start, read_len)?;
            for cluster in 2..=max_cluster {
                let entry_offset = cluster + cluster / 2;
                let offset = usize::try_from(entry_offset)
                    .map_err(|_| corrupt(label, "FAT", "FAT12 offset overflow"))?;
                if offset + 1 >= fat.len() {
                    return Err(corrupt(label, "FAT", "FAT12 entry is out of range"));
                }
                let raw = read_u16(&fat, offset);
                let value = if cluster.is_multiple_of(2) {
                    raw & 0x0FFF
                } else {
                    raw >> 4
                };
                builder.push(cluster, value != 0 && value != 0x0FF7);
            }
        }
        16 => {
            let read_len = (max_cluster + 1)
                .checked_mul(2)
                .ok_or_else(|| corrupt(label, "FAT", "FAT16 size overflow"))?
                .min(fat_bytes);
            let fat = reader.read_vec(base + fat_start, read_len)?;
            for cluster in 2..=max_cluster {
                let offset = usize::try_from(cluster * 2)
                    .map_err(|_| corrupt(label, "FAT", "FAT16 offset overflow"))?;
                if offset + 1 >= fat.len() {
                    return Err(corrupt(label, "FAT", "FAT16 entry is out of range"));
                }
                let value = read_u16(&fat, offset);
                builder.push(cluster, value != 0 && value != 0xFFF7);
            }
        }
        _ => {
            const ENTRIES_PER_CHUNK: u64 = 65_536;
            let mut first_cluster = 2_u64;
            while first_cluster <= max_cluster {
                check_cancel(cancel)?;
                let count = ENTRIES_PER_CHUNK.min(max_cluster - first_cluster + 1);
                let bytes = count * 4;
                let offset = first_cluster * 4;
                let fat = reader.read_vec(base + fat_start + offset, bytes)?;
                for index in 0..count {
                    let entry_offset = usize::try_from(index * 4)
                        .map_err(|_| corrupt(label, "FAT", "FAT32 offset overflow"))?;
                    let value = read_u32(&fat, entry_offset) & 0x0FFF_FFFF;
                    builder.push(first_cluster + index, value != 0 && value != 0x0FFF_FFF7);
                }
                first_cluster += count;
            }
        }
    }

    ranges.extend(builder.finish());
    check_cancel(cancel)?;
    Ok(ranges)
}
