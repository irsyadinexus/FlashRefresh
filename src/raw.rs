use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Block-level I/O used by the refresh engine.
///
/// Implementations perform complete-buffer reads and writes at absolute byte
/// offsets and must not silently shorten a request.
pub trait BlockIo {
    fn size(&self) -> u64;
    fn sector_size(&self) -> u32;
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()>;
    /// Flush writes to the device.
    fn flush(&mut self) -> io::Result<()>;
    /// Drop OS read-ahead/cache so the verification pass reads the device again.
    fn invalidate_cache(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Heap buffer whose data slice starts at a requested power-of-two alignment.
pub struct AlignedBuffer {
    storage: Vec<u8>,
    offset: usize,
    len: usize,
}

impl AlignedBuffer {
    pub fn new(alignment: usize, len: usize) -> io::Result<Self> {
        if alignment == 0 || !alignment.is_power_of_two() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "buffer alignment must be a power of two",
            ));
        }
        let storage_len = len
            .checked_add(alignment)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "buffer size overflow"))?;
        let storage = vec![0_u8; storage_len];
        let offset = storage.as_ptr().align_offset(alignment);
        if offset == usize::MAX || offset + len > storage.len() {
            return Err(io::Error::other("could not align I/O buffer"));
        }
        Ok(Self {
            storage,
            offset,
            len,
        })
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.storage[self.offset..self.offset + self.len]
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.storage[self.offset..self.offset + self.len]
    }
}

/// Alignment required for direct/unbuffered I/O on this device.
pub fn io_alignment(sector_size: u32) -> io::Result<usize> {
    if sector_size == 0 || !sector_size.is_power_of_two() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsupported logical sector size: {sector_size}"),
        ));
    }
    Ok((sector_size as usize).max(4096))
}

/// A prepared device: raw I/O plus platform cleanup to run after I/O closes.
pub struct PreparedDevice {
    io: Option<Box<dyn BlockIo>>,
    cleanup: Option<Box<dyn FnOnce() -> Vec<String>>>,
}

impl PreparedDevice {
    pub fn new(io: Box<dyn BlockIo>, cleanup: Box<dyn FnOnce() -> Vec<String>>) -> Self {
        Self {
            io: Some(io),
            cleanup: Some(cleanup),
        }
    }

    pub fn io(&mut self) -> &mut dyn BlockIo {
        self.io
            .as_mut()
            .expect("prepared device I/O already closed")
            .as_mut()
    }

    /// Close raw I/O first, then release locks / remount. Returns non-fatal warnings.
    pub fn release(mut self) -> Vec<String> {
        drop(self.io.take());
        self.cleanup
            .take()
            .map(|cleanup| cleanup())
            .unwrap_or_default()
    }
}

impl Drop for PreparedDevice {
    fn drop(&mut self) {
        drop(self.io.take());
        if let Some(cleanup) = self.cleanup.take() {
            let _ = cleanup();
        }
    }
}

/// Seek-based file implementation used by tests and local diagnostics.
pub struct FileBlockIo {
    file: File,
    size: u64,
    sector_size: u32,
    reads: u64,
    writes: u64,
}

impl FileBlockIo {
    pub fn open(path: impl AsRef<Path>, sector_size: u32) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Self::new(file, sector_size)
    }

    pub fn new(file: File, sector_size: u32) -> io::Result<Self> {
        let size = file.metadata()?.len();
        Ok(Self {
            file,
            size,
            sector_size,
            reads: 0,
            writes: 0,
        })
    }

    pub fn reads(&self) -> u64 {
        self.reads
    }

    pub fn writes(&self) -> u64 {
        self.writes
    }
}

impl BlockIo for FileBlockIo {
    fn size(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(buf)?;
        self.reads += 1;
        Ok(())
    }

    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(buf)?;
        self.writes += 1;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.sync_data()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_buffer_respects_alignment_and_length() {
        for alignment in [512_usize, 4096, 8192] {
            let mut buffer = AlignedBuffer::new(alignment, 10_000).unwrap();
            assert_eq!(buffer.as_slice().len(), 10_000);
            assert_eq!(buffer.as_mut_slice().len(), 10_000);
            assert_eq!(
                (buffer.as_slice().as_ptr() as usize) % alignment,
                0,
                "buffer start must be aligned to {alignment}"
            );
            buffer.as_mut_slice()[9_999] = 0xAB;
            assert_eq!(buffer.as_slice()[9_999], 0xAB);
        }
    }

    #[test]
    fn aligned_buffer_rejects_bad_alignment_and_overflow() {
        assert!(AlignedBuffer::new(0, 16).is_err());
        assert!(AlignedBuffer::new(3, 16).is_err());
        assert!(AlignedBuffer::new(4096, usize::MAX).is_err());
        assert!(io_alignment(0).is_err());
        assert!(io_alignment(500).is_err());
        assert_eq!(io_alignment(512).unwrap(), 4096);
        assert_eq!(io_alignment(8192).unwrap(), 8192);
    }
}
