//! Block devices and byte ranges on them.

use crate::{Error, Result};
use std::sync::Arc;

const PAGE: u64 = 4096;

pub trait BlockDev: Send + Sync {
    fn block_size(&self) -> u32;
    fn block_count(&self) -> u64;
    /// `buf` is a multiple of the block size.
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<()>;
    /// Fails until [`BlockDev::allow_writing`] was called.
    fn write_blocks(&self, lba: u64, data: &[u8]) -> Result<()>;
    /// Everything written so far is safe on the drive before anything after it.
    fn flush(&self) -> Result<()>;
    fn allow_writing(&self, allow: bool);
}

/// A byte range of a drive, for example a partition.
#[derive(Clone)]
pub struct Region {
    dev: Arc<dyn BlockDev>,
    start: u64,
    len: u64,
}

impl Region {
    pub fn new(dev: Arc<dyn BlockDev>, first_lba: u64, blocks: u64) -> Result<Self> {
        let end = first_lba.checked_add(blocks);
        if end.is_none_or(|e| e > dev.block_count()) {
            return Err(Error::Format("The partition extends past the end of the drive".into()));
        }
        let bs = u64::from(dev.block_size());
        Ok(Region { start: first_lba * bs, len: blocks * bs, dev })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn device(&self) -> &dyn BlockDev {
        &*self.dev
    }

    pub(crate) fn block_size(&self) -> u64 {
        self.dev.block_size().into()
    }

    /// Whether a range lies in one 4096-byte page of the drive. Current drives
    /// write such a page completely or not at all, even if the plug is pulled.
    pub(crate) fn in_one_page(&self, off: u64, len: u64) -> bool {
        let pos = self.start + off;
        pos / PAGE == (pos + len - 1) / PAGE
    }

    /// Writes to any byte position. Partial blocks are read first and written
    /// back together with the rest, so a small change is a single command.
    pub(crate) fn write_at(&self, off: u64, data: &[u8]) -> Result<()> {
        let len = data.len() as u64;
        if off.checked_add(len).is_none_or(|e| e > self.len) {
            return Err(Error::Format("Write outside the partition".into()));
        }
        if data.is_empty() {
            return Ok(());
        }
        let bs = self.block_size();
        let pos = self.start + off;
        let (first, end) = (pos / bs, (pos + len).div_ceil(bs));
        let head = (pos % bs) as usize;
        if head == 0 && len.is_multiple_of(bs) {
            return self.dev.write_blocks(first, data);
        }
        let one = bs as usize;
        let mut all = vec![0u8; ((end - first) * bs) as usize];
        self.dev.read_blocks(first, &mut all[..one])?;
        if end - first > 1 {
            let last = all.len() - one;
            self.dev.read_blocks(end - 1, &mut all[last..])?;
        }
        all[head..head + data.len()].copy_from_slice(data);
        self.dev.write_blocks(first, &all)
    }

    /// Reads from any byte position, aligned or not.
    pub fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        if off.checked_add(buf.len() as u64).is_none_or(|e| e > self.len) {
            return Err(Error::Format("Read outside the partition".into()));
        }
        let bs = self.dev.block_size() as usize;
        let mut pos = self.start + off;
        let mut done = 0;
        while done < buf.len() {
            let within = (pos % bs as u64) as usize;
            let lba = pos / bs as u64;
            let left = buf.len() - done;
            let n = if within == 0 && left >= bs {
                let n = left - left % bs;
                self.dev.read_blocks(lba, &mut buf[done..done + n])?;
                n
            } else {
                let mut one = vec![0u8; bs];
                self.dev.read_blocks(lba, &mut one)?;
                let n = left.min(bs - within);
                buf[done..done + n].copy_from_slice(&one[within..within + n]);
                n
            };
            done += n;
            pos += n as u64;
        }
        Ok(())
    }
}
