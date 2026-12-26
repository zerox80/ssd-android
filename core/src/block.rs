//! Block devices that can only be read from.

use crate::{Error, Result};
use std::sync::Arc;

pub trait BlockRead: Send + Sync {
    fn block_size(&self) -> u32;
    fn block_count(&self) -> u64;
    /// `buf` is a multiple of the block size.
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<()>;
}

/// A byte range of a drive, for example a partition.
#[derive(Clone)]
pub struct Region {
    dev: Arc<dyn BlockRead>,
    start: u64,
    len: u64,
}

impl Region {
    pub fn new(dev: Arc<dyn BlockRead>, first_lba: u64, blocks: u64) -> Result<Self> {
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
