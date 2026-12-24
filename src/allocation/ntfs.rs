use std::sync::atomic::AtomicBool;

use super::{
    AllocationError, Reader, RunBuilder, check_cancel, corrupt, for_each_bit, read_i8, read_u16,
    read_u32, read_u64, unsupported,
};
use crate::model::ByteRange;

const FILE_RECORD_MAGIC: &[u8; 4] = b"FILE";
const ATTRIBUTE_END: u32 = 0xFFFF_FFFF;
const ATTRIBUTE_LIST: u32 = 0x20;
const ATTRIBUTE_DATA: u32 = 0x80;
const ATTR_FLAG_COMPRESSED: u16 = 0x0001;
const ATTR_FLAG_ENCRYPTED: u16 = 0x4000;
const READ_CHUNK: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy)]
struct DataRun {
    vcn: u64,
    lcn: Option<u64>,
    clusters: u64,
}

enum BitmapData {
    Resident(Vec<u8>),
    Runs { runs: Vec<DataRun>, data_size: u64 },
}

fn read_unsigned(bytes: &[u8]) -> u64 {
    let mut value = 0_u64;
    for (index, byte) in bytes.iter().enumerate() {
        value |= u64::from(*byte) << (index * 8);
    }
    value
}

fn read_signed(bytes: &[u8]) -> i64 {
    let mut value = 0_i64;
    for (index, byte) in bytes.iter().enumerate() {
        value |= i64::from(*byte) << (index * 8);
    }
    if bytes.len() < 8 && bytes.last().is_some_and(|byte| byte & 0x80 != 0) {
        value |= !0_i64 << (bytes.len() * 8);
    }
    value
}

fn parse_runlist(
    data: &[u8],
    start_vcn: u64,
    label: &str,
) -> Result<Vec<DataRun>, AllocationError> {
    let mut runs = Vec::new();
    let mut pos = 0_usize;
    let mut vcn = start_vcn;
    let mut current_lcn = 0_i64;
    let mut terminated = false;

    while pos < data.len() {
        let header = data[pos];
        pos += 1;
        if header == 0 {
            terminated = true;
            break;
        }
        let length_size = usize::from(header & 0x0F);
        let offset_size = usize::from(header >> 4);
        if length_size == 0 || length_size > 8 || offset_size > 8 {
            return Err(corrupt(
                label,
                "NTFS",
                format!("invalid data-run field sizes {length_size}/{offset_size}"),
            ));
        }
        if pos + length_size + offset_size > data.len() {
            return Err(corrupt(label, "NTFS", "data-run list is truncated"));
        }
        let clusters = read_unsigned(&data[pos..pos + length_size]);
        pos += length_size;
        if clusters == 0 {
            return Err(corrupt(label, "NTFS", "data run has zero length"));
        }
        let lcn = if offset_size == 0 {
            None
        } else {
            let delta = read_signed(&data[pos..pos + offset_size]);
            pos += offset_size;
            current_lcn = current_lcn
                .checked_add(delta)
                .ok_or_else(|| corrupt(label, "NTFS", "data-run LCN offset overflow"))?;
            if current_lcn < 0 {
                return Err(corrupt(label, "NTFS", "data run has negative LCN"));
            }
            Some(current_lcn as u64)
        };
        if offset_size == 0 {
            // A sparse run has no LCN field, so it does not consume offset bytes.
        }
        vcn = vcn
            .checked_add(clusters)
            .ok_or_else(|| corrupt(label, "NTFS", "data-run VCN overflow"))?;
        runs.push(DataRun {
            vcn: vcn - clusters,
            lcn,
            clusters,
        });
    }
    if !terminated {
        return Err(corrupt(label, "NTFS", "data-run list has no terminator"));
    }
    Ok(runs)
}

fn apply_fixups(record: &mut [u8], stride: usize, label: &str) -> Result<(), AllocationError> {
    if record.len() < 48 {
        return Err(corrupt(label, "NTFS", "MFT record is too short"));
    }
    if &record[0..4] != FILE_RECORD_MAGIC {
        return Err(corrupt(label, "NTFS", "MFT record has no FILE signature"));
    }
    let usa_offset = usize::from(read_u16(record, 4));
    let usa_count = usize::from(read_u16(record, 6));
    if usa_count == 0 || usa_offset + usa_count * 2 > record.len() {
        return Err(corrupt(
            label,
            "NTFS",
            "update sequence array is out of range",
        ));
    }
    if stride == 0 || record.len() < stride || !record.len().is_multiple_of(stride) {
        return Err(corrupt(
            label,
            "NTFS",
            format!(
                "MFT record size {} is not a multiple of sector size {stride}",
                record.len()
            ),
        ));
    }
    let sectors = record.len() / stride;
    if usa_count != sectors + 1 {
        return Err(corrupt(
            label,
            "NTFS",
            format!(
                "update sequence array count {usa_count} does not match {sectors} protected sectors"
            ),
        ));
    }
    let sequence = [record[usa_offset], record[usa_offset + 1]];
    for sector in 0..sectors {
        let sector_end = (sector + 1) * stride;
        if record[sector_end - 2..sector_end] != sequence {
            return Err(corrupt(
                label,
                "NTFS",
                format!("MFT fixup sequence mismatch in sector {sector}"),
            ));
        }
        let replacement = usa_offset + 2 * (sector + 1);
        record[sector_end - 2] = record[replacement];
        record[sector_end - 1] = record[replacement + 1];
    }
    Ok(())
}

fn parse_bitmap_record(record: &[u8], label: &str) -> Result<BitmapData, AllocationError> {
    let first_attr = usize::from(read_u16(record, 20));
    if first_attr < 48 || first_attr >= record.len() {
        return Err(corrupt(
            label,
            "NTFS",
            "MFT record has an invalid first-attribute offset",
        ));
    }
    let mut resident: Option<Vec<u8>> = None;
    let mut runs: Vec<DataRun> = Vec::new();
    let mut data_size: Option<u64> = None;
    let mut pos = first_attr;

    while pos + 4 <= record.len() {
        let attr_type = read_u32(record, pos);
        if attr_type == ATTRIBUTE_END {
            break;
        }
        if pos + 16 > record.len() {
            return Err(corrupt(label, "NTFS", "attribute header is truncated"));
        }
        let attr_len = read_u32(record, pos + 4) as usize;
        if attr_len < 16 || pos + attr_len > record.len() {
            return Err(corrupt(label, "NTFS", "attribute length is out of range"));
        }
        if attr_type == ATTRIBUTE_LIST {
            return Err(unsupported(
                label,
                "NTFS attribute lists on $Bitmap are not supported; disable occupied-only refresh",
            ));
        }
        if attr_type == ATTRIBUTE_DATA && record[pos + 9] == 0 {
            let non_resident = record[pos + 8];
            let flags = read_u16(record, pos + 12);
            if flags & (ATTR_FLAG_COMPRESSED | ATTR_FLAG_ENCRYPTED) != 0 {
                return Err(unsupported(
                    label,
                    "compressed or encrypted NTFS $Bitmap is not supported",
                ));
            }
            match non_resident {
                0 => {
                    if attr_len < 24 {
                        return Err(corrupt(
                            label,
                            "NTFS",
                            "resident $DATA attribute header is too short",
                        ));
                    }
                    let value_len = read_u32(record, pos + 16) as usize;
                    let value_offset = usize::from(read_u16(record, pos + 20));
                    if value_offset + value_len > attr_len {
                        return Err(corrupt(
                            label,
                            "NTFS",
                            "resident $DATA value is out of range",
                        ));
                    }
                    let value = record[pos + value_offset..pos + value_offset + value_len].to_vec();
                    if resident.is_some() || !runs.is_empty() {
                        return Err(corrupt(
                            label,
                            "NTFS",
                            "$Bitmap has multiple data attributes",
                        ));
                    }
                    resident = Some(value);
                }
                1 => {
                    if attr_len < 64 {
                        return Err(corrupt(
                            label,
                            "NTFS",
                            "non-resident $DATA attribute header is too short",
                        ));
                    }
                    let start_vcn = read_u64(record, pos + 16);
                    let last_vcn = read_u64(record, pos + 24);
                    let run_offset = usize::from(read_u16(record, pos + 32));
                    if run_offset < 64 || run_offset >= attr_len {
                        return Err(corrupt(
                            label,
                            "NTFS",
                            "data-run list offset is out of range",
                        ));
                    }
                    let attr_data_size = read_u64(record, pos + 48);
                    let attr_runs =
                        parse_runlist(&record[pos + run_offset..pos + attr_len], start_vcn, label)?;
                    let expected_clusters = last_vcn
                        .checked_sub(start_vcn)
                        .and_then(|value| value.checked_add(1))
                        .ok_or_else(|| corrupt(label, "NTFS", "invalid VCN extent"))?;
                    let actual_clusters = attr_runs
                        .iter()
                        .try_fold(0_u64, |sum, run| sum.checked_add(run.clusters))
                        .ok_or_else(|| corrupt(label, "NTFS", "data-run cluster total overflow"))?;
                    if actual_clusters != expected_clusters {
                        return Err(corrupt(
                            label,
                            "NTFS",
                            "data-run length does not match the attribute VCN extent",
                        ));
                    }
                    if start_vcn == 0 {
                        data_size = Some(attr_data_size);
                    }
                    if resident.is_some() {
                        return Err(corrupt(
                            label,
                            "NTFS",
                            "$Bitmap has both resident and non-resident data",
                        ));
                    }
                    runs.extend(attr_runs);
                }
                _ => {
                    return Err(corrupt(label, "NTFS", "invalid $DATA residency flag"));
                }
            }
        }
        pos += attr_len;
    }

    if let Some(bytes) = resident {
        if !runs.is_empty() {
            return Err(corrupt(
                label,
                "NTFS",
                "$Bitmap has conflicting data attributes",
            ));
        }
        return Ok(BitmapData::Resident(bytes));
    }
    if runs.is_empty() {
        return Err(corrupt(
            label,
            "NTFS",
            "$Bitmap data attribute was not found",
        ));
    }
    runs.sort_by_key(|run| run.vcn);
    let mut expected_vcn = 0_u64;
    for run in &runs {
        if run.vcn != expected_vcn {
            return Err(corrupt(
                label,
                "NTFS",
                "$Bitmap data runs are non-contiguous",
            ));
        }
        expected_vcn = expected_vcn
            .checked_add(run.clusters)
            .ok_or_else(|| corrupt(label, "NTFS", "VCN overflow"))?;
    }
    let data_size =
        data_size.ok_or_else(|| corrupt(label, "NTFS", "$Bitmap data attribute has no size"))?;
    Ok(BitmapData::Runs { runs, data_size })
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
        return Err(corrupt(label, "NTFS", "invalid boot sector signature"));
    }
    if &boot[3..11] != b"NTFS    " {
        return Err(corrupt(label, "NTFS", "missing NTFS filesystem name"));
    }
    let bps = u64::from(read_u16(&boot, 11));
    let spc = u64::from(boot[13]);
    if !(512..=4096).contains(&bps) || !bps.is_power_of_two() {
        return Err(corrupt(
            label,
            "NTFS",
            format!("unsupported bytes per sector {bps}"),
        ));
    }
    if !spc.is_power_of_two() || spc == 0 || spc > 128 {
        return Err(corrupt(
            label,
            "NTFS",
            format!("invalid sectors per cluster {spc}"),
        ));
    }
    let total_sectors = read_u64(&boot, 40);
    if total_sectors == 0 {
        return Err(corrupt(label, "NTFS", "volume has no sectors"));
    }
    let fs_bytes = total_sectors
        .checked_mul(bps)
        .ok_or_else(|| corrupt(label, "NTFS", "filesystem size overflow"))?;
    if fs_bytes > volume_size {
        return Err(corrupt(
            label,
            "NTFS",
            format!("filesystem size {fs_bytes} exceeds volume size {volume_size}"),
        ));
    }
    let cluster_size = bps
        .checked_mul(spc)
        .ok_or_else(|| corrupt(label, "NTFS", "cluster size overflow"))?;
    let total_clusters = total_sectors / spc;
    if total_clusters == 0 {
        return Err(corrupt(label, "NTFS", "volume has no clusters"));
    }
    let mft_lcn = read_u64(&boot, 48);
    if mft_lcn >= total_clusters {
        return Err(corrupt(label, "NTFS", "MFT cluster is outside the volume"));
    }
    let record_size_field = read_i8(&boot, 64);
    let record_size = if record_size_field > 0 {
        u64::from(record_size_field as u8)
            .checked_mul(cluster_size)
            .ok_or_else(|| corrupt(label, "NTFS", "MFT record size overflow"))?
    } else if record_size_field < 0 {
        1_u64
            .checked_shl(u32::from(record_size_field.unsigned_abs()))
            .ok_or_else(|| corrupt(label, "NTFS", "MFT record size shift overflow"))?
    } else {
        return Err(corrupt(label, "NTFS", "MFT record size is zero"));
    };
    if record_size < bps || record_size > 1024 * 1024 || !record_size.is_multiple_of(bps) {
        return Err(corrupt(
            label,
            "NTFS",
            format!("unsupported MFT record size {record_size} for {bps}-byte sectors"),
        ));
    }

    let mft_offset = mft_lcn
        .checked_mul(cluster_size)
        .ok_or_else(|| corrupt(label, "NTFS", "MFT offset overflow"))?;
    let bitmap_record_offset = mft_offset
        .checked_add(
            6_u64
                .checked_mul(record_size)
                .ok_or_else(|| corrupt(label, "NTFS", "MFT record offset overflow"))?,
        )
        .ok_or_else(|| corrupt(label, "NTFS", "MFT record offset overflow"))?;
    let bitmap_record_end = bitmap_record_offset
        .checked_add(record_size)
        .ok_or_else(|| corrupt(label, "NTFS", "MFT record end offset overflow"))?;
    if bitmap_record_end > fs_bytes {
        return Err(corrupt(
            label,
            "NTFS",
            "$Bitmap MFT record is outside the volume",
        ));
    }
    let stride = usize::try_from(bps)
        .map_err(|_| corrupt(label, "NTFS", "sector size does not fit usize"))?;
    let mut record = reader.read_vec(base + bitmap_record_offset, record_size)?;
    apply_fixups(&mut record, stride, label)?;
    let bitmap = parse_bitmap_record(&record, label)?;

    let bits_needed = total_clusters.div_ceil(8);
    let cluster_for_runs = cluster_size;
    let mut builder = RunBuilder::new(move |first, count| ByteRange {
        offset: first * cluster_for_runs,
        len: count * cluster_for_runs,
    });
    let mut ranges = vec![
        ByteRange {
            offset: 0,
            len: bps,
        },
        ByteRange {
            offset: (total_sectors - 1) * bps,
            len: bps,
        },
    ];

    match bitmap {
        BitmapData::Resident(bytes) => {
            if (bytes.len() as u64) < bits_needed {
                return Err(corrupt(
                    label,
                    "NTFS",
                    "resident $Bitmap is too short for the cluster count",
                ));
            }
            let data = &bytes[..bits_needed as usize];
            for_each_bit(data, 0, total_clusters, |unit, allocated| {
                builder.push(unit, allocated);
            });
        }
        BitmapData::Runs { runs, data_size } => {
            if data_size < bits_needed {
                return Err(corrupt(
                    label,
                    "NTFS",
                    "$Bitmap data size is too short for the cluster count",
                ));
            }
            let mut metadata_ranges = Vec::new();
            for run in &runs {
                if let Some(lcn) = run.lcn {
                    let end = lcn
                        .checked_add(run.clusters)
                        .ok_or_else(|| corrupt(label, "NTFS", "data run LCN overflow"))?;
                    if end > total_clusters {
                        return Err(corrupt(
                            label,
                            "NTFS",
                            format!("$Bitmap data run extends past cluster {total_clusters}"),
                        ));
                    }
                    metadata_ranges.push(ByteRange {
                        offset: lcn * cluster_size,
                        len: run.clusters * cluster_size,
                    });
                }
            }
            ranges.extend(metadata_ranges);

            let mut processed_bytes = 0_u64;
            let mut unit_index = 0_u64;
            for run in &runs {
                if processed_bytes >= bits_needed {
                    break;
                }
                check_cancel(cancel)?;
                let run_bytes = run
                    .clusters
                    .checked_mul(cluster_size)
                    .ok_or_else(|| corrupt(label, "NTFS", "data run byte length overflow"))?;
                let take = run_bytes.min(bits_needed - processed_bytes);
                match run.lcn {
                    Some(lcn) => {
                        let run_disk_offset = lcn * cluster_size;
                        let mut local = 0_u64;
                        while local < take {
                            check_cancel(cancel)?;
                            let chunk_len = (take - local).min(READ_CHUNK);
                            let data =
                                reader.read_vec(base + run_disk_offset + local, chunk_len)?;
                            let units =
                                (chunk_len * 8).min(total_clusters.saturating_sub(unit_index));
                            for_each_bit(&data, unit_index, units, |unit, allocated| {
                                builder.push(unit, allocated);
                            });
                            unit_index += chunk_len * 8;
                            local += chunk_len;
                        }
                    }
                    None => {
                        // Sparse $Bitmap bytes read as zero: no allocated bits.
                        let mut remaining = take;
                        while remaining > 0 {
                            let chunk_len = remaining.min(READ_CHUNK);
                            let units =
                                (chunk_len * 8).min(total_clusters.saturating_sub(unit_index));
                            for unit in unit_index..unit_index + units {
                                builder.push(unit, false);
                            }
                            unit_index += chunk_len * 8;
                            remaining -= chunk_len;
                        }
                    }
                }
                processed_bytes += take;
            }
            if processed_bytes < bits_needed {
                return Err(corrupt(
                    label,
                    "NTFS",
                    "$Bitmap data runs do not cover the cluster bitmap",
                ));
            }
        }
    }

    ranges.extend(builder.finish());
    check_cancel(cancel)?;
    Ok(ranges)
}
