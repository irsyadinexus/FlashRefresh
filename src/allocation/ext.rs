use std::sync::atomic::AtomicBool;

use super::{
    AllocationError, Reader, RunBuilder, check_cancel, corrupt, for_each_bit, read_u16, read_u32,
    unsupported,
};
use crate::model::ByteRange;

const EXT_MAGIC: u16 = 0xEF53;
const INCOMPAT_META_BG: u32 = 0x0010;
const INCOMPAT_64BIT: u32 = 0x0080;
const RO_COMPAT_BIGALLOC: u32 = 0x0200;

pub(crate) fn scan(
    reader: &mut Reader<'_>,
    base: u64,
    volume_size: u64,
    label: &str,
    cancel: &AtomicBool,
) -> Result<Vec<ByteRange>, AllocationError> {
    check_cancel(cancel)?;
    if volume_size < 2048 {
        return Err(corrupt(
            label,
            "ext",
            "volume is too small to contain an ext superblock",
        ));
    }
    let sb = reader.read_vec(base + 1024, 1024)?;
    if read_u16(&sb, 56) != EXT_MAGIC {
        return Err(corrupt(label, "ext", "invalid ext superblock magic"));
    }

    let log_block_size = read_u32(&sb, 24);
    if log_block_size > 6 {
        return Err(corrupt(
            label,
            "ext",
            format!("unsupported block-size shift {log_block_size}"),
        ));
    }
    let block_size = 1024_u64 << log_block_size;
    if !(1024..=65536).contains(&block_size) || !block_size.is_power_of_two() {
        return Err(corrupt(
            label,
            "ext",
            format!("invalid ext block size {block_size}"),
        ));
    }

    let incompat = read_u32(&sb, 96);
    let ro_compat = read_u32(&sb, 100);
    if incompat & INCOMPAT_META_BG != 0 {
        return Err(unsupported(
            label,
            "ext meta_bg group descriptors are not supported; disable occupied-only refresh",
        ));
    }
    if ro_compat & RO_COMPAT_BIGALLOC != 0 {
        return Err(unsupported(
            label,
            "ext bigalloc clusters are not supported; disable occupied-only refresh",
        ));
    }

    let is_64bit = incompat & INCOMPAT_64BIT != 0;
    let descriptor_size = if is_64bit {
        let size = usize::from(read_u16(&sb, 254));
        if size < 64 || !size.is_power_of_two() || size as u64 > block_size {
            return Err(corrupt(
                label,
                "ext",
                format!("invalid 64-bit group descriptor size {size}"),
            ));
        }
        size
    } else {
        32
    };

    let blocks_lo = u64::from(read_u32(&sb, 4));
    let blocks_hi = if is_64bit {
        u64::from(read_u32(&sb, 336))
    } else {
        0
    };
    let blocks_count = blocks_lo | (blocks_hi << 32);
    let first_data_block = u64::from(read_u32(&sb, 20));
    let blocks_per_group = u64::from(read_u32(&sb, 32));
    if blocks_count == 0 || first_data_block >= blocks_count {
        return Err(corrupt(
            label,
            "ext",
            "invalid block count or first data block",
        ));
    }
    if blocks_per_group == 0 || blocks_per_group > block_size * 8 {
        return Err(corrupt(
            label,
            "ext",
            format!("invalid blocks-per-group value {blocks_per_group}"),
        ));
    }

    let fs_bytes = blocks_count
        .checked_mul(block_size)
        .ok_or_else(|| corrupt(label, "ext", "filesystem size overflow"))?;
    if fs_bytes > volume_size {
        return Err(corrupt(
            label,
            "ext",
            format!("filesystem size {fs_bytes} exceeds volume size {volume_size}"),
        ));
    }

    let data_blocks = blocks_count - first_data_block;
    let groups = data_blocks
        .checked_add(blocks_per_group - 1)
        .ok_or_else(|| corrupt(label, "ext", "group count overflow"))?
        / blocks_per_group;
    if groups == 0 {
        return Err(corrupt(label, "ext", "filesystem has no block groups"));
    }

    let gdt_block = first_data_block
        .checked_add(1)
        .ok_or_else(|| corrupt(label, "ext", "group descriptor offset overflow"))?;
    let gdt_offset = gdt_block
        .checked_mul(block_size)
        .ok_or_else(|| corrupt(label, "ext", "group descriptor offset overflow"))?;
    let descriptor_bytes = groups
        .checked_mul(descriptor_size as u64)
        .ok_or_else(|| corrupt(label, "ext", "group descriptor table size overflow"))?;
    let gdt_span = descriptor_bytes
        .checked_next_multiple_of(block_size)
        .ok_or_else(|| corrupt(label, "ext", "group descriptor table size overflow"))?;
    if gdt_offset
        .checked_add(gdt_span)
        .is_none_or(|end| end > fs_bytes)
    {
        return Err(corrupt(
            label,
            "ext",
            "group descriptor table extends past the filesystem",
        ));
    }
    let gdt = reader.read_vec(base + gdt_offset, descriptor_bytes)?;

    let mut ranges = vec![
        ByteRange {
            offset: 0,
            len: 2048_u64.min(fs_bytes),
        },
        ByteRange {
            offset: gdt_offset,
            len: gdt_span,
        },
    ];

    let mut builder = RunBuilder::new(move |first, count| ByteRange {
        offset: first * block_size,
        len: count * block_size,
    });
    let bitmap_len = usize::try_from(block_size)
        .map_err(|_| corrupt(label, "ext", "block bitmap size is too large"))?;

    for group in 0..groups {
        check_cancel(cancel)?;
        let desc_offset = usize::try_from(group * descriptor_size as u64)
            .map_err(|_| corrupt(label, "ext", "group descriptor offset overflow"))?;
        let desc = &gdt[desc_offset..desc_offset + descriptor_size];
        let bitmap_lo = u64::from(read_u32(desc, 0));
        let bitmap_hi = if descriptor_size >= 64 {
            u64::from(read_u32(desc, 32))
        } else {
            0
        };
        let bitmap_block = bitmap_lo | (bitmap_hi << 32);
        if bitmap_block >= blocks_count {
            return Err(corrupt(
                label,
                "ext",
                format!(
                    "block bitmap for group {group} is outside the filesystem (block {bitmap_block})"
                ),
            ));
        }
        let bitmap_offset = bitmap_block
            .checked_mul(block_size)
            .ok_or_else(|| corrupt(label, "ext", "bitmap offset overflow"))?;
        let bitmap = reader.read_vec(base + bitmap_offset, block_size)?;
        debug_assert_eq!(bitmap.len(), bitmap_len);

        let group_first_block = first_data_block
            .checked_add(
                group
                    .checked_mul(blocks_per_group)
                    .ok_or_else(|| corrupt(label, "ext", "group block offset overflow"))?,
            )
            .ok_or_else(|| corrupt(label, "ext", "group block offset overflow"))?;
        if group_first_block >= blocks_count {
            return Err(corrupt(label, "ext", "group starts beyond the filesystem"));
        }
        let group_blocks = (blocks_count - group_first_block).min(blocks_per_group);
        for_each_bit(
            &bitmap,
            group_first_block,
            group_blocks,
            |unit, allocated| {
                builder.push(unit, allocated);
            },
        );
    }

    ranges.extend(builder.finish());
    check_cancel(cancel)?;
    Ok(ranges)
}
