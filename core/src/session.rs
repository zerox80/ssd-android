//! An open drive with its exFAT partition.

use crate::{block::BlockDev, exfat::Volume, partition, scsi::Pipe, scsi::UsbDisk, Result};
use std::sync::Arc;

pub struct Session<P: Pipe + 'static> {
    disk: Arc<UsbDisk<P>>,
    pub volume: Arc<Volume>,
}

impl<P: Pipe + 'static> Session<P> {
    pub fn open(pipe: P, max_transfer: usize) -> Result<Self> {
        let disk = Arc::new(UsbDisk::open(pipe, max_transfer)?);
        let dev: Arc<dyn BlockDev> = disk.clone();
        let volume = Arc::new(Volume::open(partition::find_exfat(&dev)?)?);
        Ok(Session { disk, volume })
    }
}

impl<P: Pipe + 'static> Session<P> {
    /// Ends every access at once, including a check that is still running.
    pub fn close(&self) {
        self.disk.close();
    }
}

impl<P: Pipe + 'static> Drop for Session<P> {
    /// Files that are still open must not keep using the drive.
    fn drop(&mut self) {
        self.disk.close();
    }
}
