use std::collections::HashSet;
use std::sync::atomic::AtomicBool;

use super::{
    AllocationError, Reader, RunBuilder, check_cancel, corrupt, read_u16, read_u32, read_u64,
};
use crate::model::ByteRange;

const BITMAP_ENTRY: u8 = 0x81;
const END_OF_DIRECTORY: u8 = 0x00;
const FAT_ENTRY_BAD: u32 = 0xFFFF_FFF7;
const FAT_ENTRY_EOC: u32 = 0xFFFF_FFFF;
const DIRECTORY_ENTRY_SIZE: u64 = 32;
const READ_CHUNK: u64 = 1024 * 1024;

struct Layout {
    cluster_bytes: u64,
    cluster_heap_start: u64,
    cluster_count: u64,
    max_cluster: u64,
    fat_start: u64,
    fat_length_bytes: u64,
    active_fat: u64,
}

impl Layout {
    fn cluster_offset(&self, cluster: u64) -> u64 {
        self.cluster_heap_start + (cluster - 2) * self.cluster_bytes
    }
}

fn fat_entry(
    reader: &mut Reader<'_>,
    base: u64,
    layout: &Layout,
    cluster: u64,
) -> Result<u32, AllocationError> {
    let offset =
        base + layout.fat_start + layout.active_fat * layout.fat_length_bytes + cluster * 4;
    let bytes = reader.read_vec(offset, 4)?;
    Ok(read_u32(&bytes, 0))
}

fn next_cluster(
    reader: &mut Reader<'_>,
    base: u64,
    layout: &Layout,
    cluster: u64,
    label: &str,
) -> Result<Option<u64>, AllocationError> {
    let value = fat_entry(reader, base, layout, cluster)?;
    match value {
        FAT_ENTRY_EOC => Ok(None),
        FAT_ENTRY_BAD => Err(corrupt(
            label,
            "exFAT",
            format!("FAT entry for cluster {cluster} is marked bad"),
        )),
        0 => Err(corrupt(
            label,
            "exFAT",
            format!("cluster chain ends at free entry after cluster {cluster}"),
        )),
        next if next >= 2 && u64::from(next) <= layout.max_cluster => Ok(Some(u64::from(next))),
        other => Err(corrupt(
            label,
            "exFAT",
            format!("invalid FAT entry 0x{other:08X} for cluster {cluster}"),
        )),
    }
}

fn collect_chain(
    reader: &mut Reader<'_>,
    base: u64,
    layout: &Layout,
    start: u64,
    label: &str,
    cancel: &AtomicBool,
) -> Result<Vec<u64>, AllocationError> {
    if !(2..=layout.max_cluster).contains(&start) {
        return Err(corrupt(
            label,
            "exFAT",
            format!("cluster {start} is outside the cluster heap"),
        ));
    }
    let mut seen = HashSet::new();
    let mut clusters = Vec::new();
    let mut current = start;
    loop {
        check_cancel(cancel)?;
        if !seen.insert(current) {
            return Err(corrupt(
                label,
                "exFAT",
                format!("cluster chain loop at cluster {current}"),
            ));
        }
        clusters.push(current);
        match next_cluster(reader, base, layout, current, label)? {
            Some(next) => current = next,
            None => break,
        }
        if clusters.len() as u64 > layout.cluster_count {
            return Err(corrupt(
                label,
                "exFAT",
                "cluster chain is longer than the cluster heap",
            ));
        }
    }
    Ok(clusters)
}

struct BitmapEntry {
    first_cluster: u64,
    data_length: u64,
    identifier: u8,
}

fn find_bitmap_entry(
    reader: &mut Reader<'_>,
    base: u64,
    layout: &Layout,
    root_clusters: &[u64],
    label: &str,
    cancel: &AtomicBool,
) -> Result<BitmapEntry, AllocationError> {
    let wanted_identifier = (layout.active_fat & 1) as u8;
    let mut fallback: Option<BitmapEntry> = None;

    'clusters: for cluster in root_clusters {
        check_cancel(cancel)?;
        let cluster_offset = layout.cluster_offset(*cluster);
        let mut pos = 0_u64;
        while pos + DIRECTORY_ENTRY_SIZE <= layout.cluster_bytes {
            let chunk_len = (layout.cluster_bytes - pos).min(READ_CHUNK);
            let chunk_len = chunk_len - (chunk_len % DIRECTORY_ENTRY_SIZE);
            if chunk_len == 0 {
                break;
            }
            let data = reader.read_vec(base + cluster_offset + pos, chunk_len)?;
            for entry in data.as_chunks::<32>().0 {
                let entry_type = entry[0];
                if entry_type == END_OF_DIRECTORY {
                    break 'clusters;
                }
                if entry_type != BITMAP_ENTRY {
                    continue;
                }
                let entry_data = BitmapEntry {
                    first_cluster: u64::from(read_u32(entry, 20)),
                    data_length: read_u64(entry, 24),
                    identifier: entry[1] & 1,
                };
                if entry_data.data_length == 0 {
                    return Err(corrupt(
                        label,
                        "exFAT",
                        "allocation bitmap entry has zero length",
                    ));
                }
                if entry_data.identifier == wanted_identifier {
                    return Ok(entry_data);
                }
                if fallback.is_none() {
                    fallback = Some(entry_data);
                }
            }
            pos += chunk_len;
        }
    }
    fallback.ok_or_else(|| {
        corrupt(
            label,
            "exFAT",
            "allocation bitmap directory entry was not found",
        )
    })
}
fn process_bitmap_chain(
    reader: &mut Reader<'_>,
    base: u64,
    layout: &Layout,
    bitmap: &BitmapEntry,
    label: &str,
    cancel: &AtomicBool,
) -> Result<Vec<ByteRange>, AllocationError> {
    let required_bytes = layout.cluster_count.div_ceil(8);
    if bitmap.data_length < required_bytes {
        return Err(corrupt(
            label,
            "exFAT",
            format!(
                "allocation bitmap is {} bytes, but {} bytes are needed for {} clusters",
                bitmap.data_length, required_bytes, layout.cluster_count
            ),
        ));
    }
    if !(2..=layout.max_cluster).contains(&bitmap.first_cluster) {
        return Err(corrupt(
            label,
            "exFAT",
            format!(
                "allocation bitmap starts at invalid cluster {}",
                bitmap.first_cluster
            ),
        ));
    }

    let heap_start = layout.cluster_heap_start;
    let cluster_bytes = layout.cluster_bytes;
    let mut builder = RunBuilder::new(move |first, count| ByteRange {
        offset: heap_start + (first - 2) * cluster_bytes,
        len: count * cluster_bytes,
    });
    let mut explicit = Vec::new();
    let mut seen = HashSet::new();
    let mut cluster = bitmap.first_cluster;
    let mut bytes_remaining = bitmap.data_length;
    let mut bit_index = 0_u64;
    let mut next_unit = 2_u64;

    while bytes_remaining > 0 {
        check_cancel(cancel)?;
        if !(2..=layout.max_cluster).contains(&cluster) {
            return Err(corrupt(
                label,
                "exFAT",
                format!("allocation bitmap references invalid cluster {cluster}"),
            ));
        }
        if !seen.insert(cluster) {
            return Err(corrupt(
                label,
                "exFAT",
                format!("allocation bitmap chain loops at cluster {cluster}"),
            ));
        }
        explicit.push(ByteRange {
            offset: layout.cluster_offset(cluster),
            len: cluster_bytes,
        });
        let take = cluster_bytes.min(bytes_remaining);
        let bits_needed_bytes = required_bytes.saturating_sub(bit_index / 8);
        let to_read = take.min(bits_needed_bytes);
        let cluster_offset = layout.cluster_offset(cluster);
        let mut local = 0_u64;
        while local < to_read {
            let chunk_len = (to_read - local).min(READ_CHUNK);
            let data = reader.read_vec(base + cluster_offset + local, chunk_len)?;
            for byte in data {
                for bit in 0..8 {
                    if bit_index >= layout.cluster_count {
                        break;
                    }
                    let allocated = byte & (1 << bit) != 0;
                    builder.push(next_unit, allocated);
                    next_unit += 1;
                    bit_index += 1;
                }
            }
            local += chunk_len;
        }
        // If the bitmap data length includes padding beyond the bits needed,
        // skip the remaining padding bytes but still keep the chain allocated.
        bytes_remaining -= take;
        if bytes_remaining == 0 {
            break;
        }
        match next_cluster(reader, base, layout, cluster, label)? {
            Some(next) => cluster = next,
            None => {
                return Err(corrupt(
                    label,
                    "exFAT",
                    "allocation bitmap chain ended before its data length",
                ));
            }
        }
    }

    if bit_index < layout.cluster_count {
        return Err(corrupt(
            label,
            "exFAT",
            "allocation bitmap does not cover the whole cluster heap",
        ));
    }
    let mut ranges = builder.finish();
    ranges.extend(explicit);
    Ok(ranges)
}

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
        return Err(corrupt(label, "exFAT", "invalid boot sector signature"));
    }
    if &boot[3..11] != b"EXFAT   " {
        return Err(corrupt(label, "exFAT", "missing EXFAT filesystem name"));
    }

    let bps_shift = boot[108];
    let spc_shift = boot[109];
    if !(9..=12).contains(&bps_shift) || spc_shift > 25 {
        return Err(corrupt(
            label,
            "exFAT",
            format!("unsupported BPS shift {bps_shift} or SPC shift {spc_shift}"),
        ));
    }
    let bps = 1_u64 << bps_shift;
    let spc = 1_u64 << spc_shift;
    let cluster_bytes = bps
        .checked_mul(spc)
        .ok_or_else(|| corrupt(label, "exFAT", "cluster size overflow"))?;
    if cluster_bytes > 32 * 1024 * 1024 {
        return Err(corrupt(
            label,
            "exFAT",
            format!("cluster size {cluster_bytes} exceeds 32 MiB"),
        ));
    }

    let volume_length = read_u64(&boot, 72);
    let fat_offset = u64::from(read_u32(&boot, 80));
    let fat_length = u64::from(read_u32(&boot, 84));
    let cluster_heap_offset = u64::from(read_u32(&boot, 88));
    let cluster_count = u64::from(read_u32(&boot, 92));
    let root_cluster = u64::from(read_u32(&boot, 96));
    let volume_flags = read_u16(&boot, 106);
    let num_fats = u64::from(boot[110]);

    if volume_length == 0 || !(1..=2).contains(&num_fats) || fat_length == 0 {
        return Err(corrupt(
            label,
            "exFAT",
            "invalid volume length, FAT count, or FAT length",
        ));
    }
    if volume_length < 24 || fat_offset < 24 {
        return Err(corrupt(
            label,
            "exFAT",
            "boot or FAT regions overlap the boot region",
        ));
    }
    if cluster_count == 0 {
        return Err(corrupt(label, "exFAT", "cluster count is zero"));
    }
    let fs_bytes = volume_length
        .checked_mul(bps)
        .ok_or_else(|| corrupt(label, "exFAT", "filesystem size overflow"))?;
    if fs_bytes > volume_size {
        return Err(corrupt(
            label,
            "exFAT",
            format!("filesystem size {fs_bytes} exceeds volume size {volume_size}"),
        ));
    }
    let fat_length_bytes = fat_length
        .checked_mul(bps)
        .ok_or_else(|| corrupt(label, "exFAT", "FAT length overflow"))?;
    let fat_region_end_sector = fat_offset
        .checked_add(
            fat_length
                .checked_mul(num_fats)
                .ok_or_else(|| corrupt(label, "exFAT", "FAT region overflow"))?,
        )
        .ok_or_else(|| corrupt(label, "exFAT", "FAT region overflow"))?;
    if fat_region_end_sector > cluster_heap_offset || cluster_heap_offset > volume_length {
        return Err(corrupt(
            label,
            "exFAT",
            "FAT region overlaps the cluster heap or exceeds the volume",
        ));
    }
    let heap_end_sector = cluster_heap_offset
        .checked_add(
            cluster_count
                .checked_mul(spc)
                .ok_or_else(|| corrupt(label, "exFAT", "cluster heap size overflow"))?,
        )
        .ok_or_else(|| corrupt(label, "exFAT", "cluster heap end overflow"))?;
    if heap_end_sector > volume_length {
        return Err(corrupt(
            label,
            "exFAT",
            "cluster heap extends past the volume length",
        ));
    }
    let required_fat_bytes = (cluster_count + 2)
        .checked_mul(4)
        .ok_or_else(|| corrupt(label, "exFAT", "FAT entry range overflow"))?;
    if required_fat_bytes > fat_length_bytes {
        return Err(corrupt(
            label,
            "exFAT",
            "FAT is too small for the cluster count",
        ));
    }
    let max_cluster = cluster_count + 1;
    if !(2..=max_cluster).contains(&root_cluster) {
        return Err(corrupt(
            label,
            "exFAT",
            format!("invalid root directory cluster {root_cluster}"),
        ));
    }

    let active_fat = if num_fats == 2 {
        u64::from(volume_flags & 1)
    } else {
        0
    };
    let layout = Layout {
        cluster_bytes,
        cluster_heap_start: cluster_heap_offset * bps,
        cluster_count,
        max_cluster,
        fat_start: fat_offset * bps,
        fat_length_bytes,
        active_fat,
    };

    let mut ranges = vec![
        ByteRange {
            offset: 0,
            len: 24 * bps,
        },
        ByteRange {
            offset: layout.fat_start,
            len: fat_length_bytes * num_fats,
        },
    ];

    let root_clusters = collect_chain(reader, base, &layout, root_cluster, label, cancel)?;
    for cluster in &root_clusters {
        ranges.push(ByteRange {
            offset: layout.cluster_offset(*cluster),
            len: cluster_bytes,
        });
    }

    let bitmap = find_bitmap_entry(reader, base, &layout, &root_clusters, label, cancel)?;
    ranges.extend(process_bitmap_chain(
        reader, base, &layout, &bitmap, label, cancel,
    )?);
    check_cancel(cancel)?;
    Ok(ranges)
}
