//! USB Mass Storage (Bulk-Only Transport).

use crate::{block::BlockDev, Error, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeError {
    Stall,
    Timeout,
    Gone,
    /// The response does not match the protocol.
    Protocol,
    Os(i32),
}

/// USB connection to the drive.
pub trait Pipe: Send {
    fn send_command(&mut self, cbw: &[u8; 31]) -> Result<(), PipeError>;
    /// Returns less than `buf.len()` only if the drive ends the transfer early.
    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, PipeError>;
    /// Returns less than `data.len()` only if the drive ends the transfer early.
    fn send_data(&mut self, data: &[u8]) -> Result<usize, PipeError>;
    fn clear_halt_in(&mut self) -> Result<(), PipeError>;
    fn clear_halt_out(&mut self) -> Result<(), PipeError>;
    fn reset_recovery(&mut self) -> Result<(), PipeError>;
}

/// Every command this crate knows. Only the two writes modify the drive.
#[derive(Debug, Clone, Copy)]
enum Command {
    TestUnitReady,
    RequestSense,
    ReadCapacity10,
    ReadCapacity16,
    Read10 { lba: u32, blocks: u16 },
    Read16 { lba: u64, blocks: u32 },
    Write10 { lba: u32, blocks: u16 },
    Write16 { lba: u64, blocks: u32 },
    SynchronizeCache,
}

enum Data<'a> {
    In(&'a mut [u8]),
    Out(&'a [u8]),
}

type Sense = (u8, u8, u8);

impl Command {
    fn cdb(self) -> ([u8; 16], u8) {
        let mut c = [0u8; 16];
        let len = match self {
            Command::TestUnitReady => 6,
            Command::RequestSense => {
                c[0] = 0x03;
                c[4] = 18;
                6
            }
            Command::ReadCapacity10 => {
                c[0] = 0x25;
                10
            }
            Command::ReadCapacity16 => {
                c[0] = 0x9E;
                c[1] = 0x10;
                c[13] = 32;
                16
            }
            Command::SynchronizeCache => {
                c[0] = 0x35;
                10
            }
            Command::Read10 { lba, blocks } | Command::Write10 { lba, blocks } => {
                c[0] = if matches!(self, Command::Read10 { .. }) { 0x28 } else { 0x2A };
                c[2..6].copy_from_slice(&lba.to_be_bytes());
                c[7..9].copy_from_slice(&blocks.to_be_bytes());
                10
            }
            Command::Read16 { lba, blocks } | Command::Write16 { lba, blocks } => {
                c[0] = if matches!(self, Command::Read16 { .. }) { 0x88 } else { 0x8A };
                c[2..10].copy_from_slice(&lba.to_be_bytes());
                c[10..14].copy_from_slice(&blocks.to_be_bytes());
                16
            }
        };
        (c, len)
    }
}

struct Bot<P> {
    pipe: P,
    tag: u32,
    /// Set once the drive has been opened.
    opened: bool,
    /// The medium may have been swapped since then, so it must not be written to.
    changed: bool,
}

impl<P: Pipe> Bot<P> {
    /// `Ok(None)` means the drive reports an error; REQUEST SENSE has the details.
    fn exec(&mut self, cmd: Command, data: &mut Data<'_>) -> Result<Option<usize>, PipeError> {
        self.tag = self.tag.wrapping_add(1);
        let (cdb, cdb_len) = cmd.cdb();
        let (len, direction) = match data {
            Data::In(b) => (b.len(), 0x80),
            Data::Out(b) => (b.len(), 0x00),
        };
        let mut cbw = [0u8; 31];
        cbw[..4].copy_from_slice(b"USBC");
        cbw[4..8].copy_from_slice(&self.tag.to_le_bytes());
        cbw[8..12].copy_from_slice(&(len as u32).to_le_bytes());
        cbw[12] = direction;
        cbw[14] = cdb_len;
        cbw[15..].copy_from_slice(&cdb);
        self.pipe.send_command(&cbw)?;

        let mut got = 0;
        if len > 0 {
            let moved = match data {
                Data::In(b) => self.pipe.receive(b),
                Data::Out(b) => self.pipe.send_data(b),
            };
            match (moved, &data) {
                (Ok(n), _) => got = n,
                (Err(PipeError::Stall), Data::In(_)) => self.pipe.clear_halt_in()?,
                (Err(PipeError::Stall), Data::Out(_)) => self.pipe.clear_halt_out()?,
                (Err(e), _) => return Err(e),
            }
        }

        let mut csw = [0u8; 13];
        let n = match self.pipe.receive(&mut csw) {
            Err(PipeError::Stall) => {
                self.pipe.clear_halt_in()?;
                self.pipe.receive(&mut csw)?
            }
            Ok(0) => self.pipe.receive(&mut csw)?,
            other => other?,
        };
        if n != 13 || &csw[..4] != b"USBS" || csw[4..8] != self.tag.to_le_bytes() {
            return Err(PipeError::Protocol);
        }
        match csw[12] {
            0 => {
                let residue = crate::le32(&csw, 8) as usize;
                Ok(Some(got.min(len.saturating_sub(residue))))
            }
            1 => Ok(None),
            _ => Err(PipeError::Protocol),
        }
    }

    fn run(&mut self, cmd: Command, data: Data<'_>) -> Result<usize> {
        self.try_run(cmd, data)?.map_err(|(k, a, q)| {
            Error::Device(match k {
                0x07 => "The drive is write-protected".into(),
                _ => format!("The drive reports an error ({k:02X}/{a:02X}/{q:02X})"),
            })
        })
    }

    /// The inner error is what the drive itself reports.
    fn try_run(&mut self, cmd: Command, mut data: Data<'_>) -> Result<Result<usize, Sense>> {
        const MAX_TRIES: u32 = 4;
        let start = Instant::now();
        let mut tries = 0;
        loop {
            if self.changed && matches!(data, Data::Out(_)) {
                return Err(Error::Device("The drive was swapped or reset. Open it again".into()));
            }
            match self.exec(cmd, &mut data) {
                Ok(Some(n)) => return Ok(Ok(n)),
                Ok(None) => {
                    let mut s = [0u8; 18];
                    let sense = match self.exec(Command::RequestSense, &mut Data::In(&mut s)) {
                        Ok(Some(n)) if n >= 14 => (s[2] & 0x0F, s[12], s[13]),
                        Ok(_) => (0xFF, 0, 0),
                        // The query itself failed: treat it like "Aborted Command"
                        Err(_) => {
                            let _ = self.pipe.reset_recovery();
                            (0x0B, 0, 0)
                        }
                    };
                    self.changed |= self.opened && matches!(sense, (0x06, 0x28, _));
                    match sense {
                        // The drive is still waking up
                        (0x02, 0x04, _) if start.elapsed() < Duration::from_secs(10) => {
                            std::thread::sleep(Duration::from_millis(200));
                            continue;
                        }
                        // "Unit Attention" and "Aborted Command": just try again
                        (0x06 | 0x0B, ..) if tries < MAX_TRIES => {}
                        other => return Ok(Err(other)),
                    }
                }
                Err(PipeError::Gone) => {
                    return Err(Error::Device("The drive was unplugged".into()))
                }
                Err(e) if tries >= MAX_TRIES => {
                    return Err(Error::Device(format!("USB error: {e:?}")))
                }
                Err(_) => {
                    if self.pipe.reset_recovery() == Err(PipeError::Gone) {
                        return Err(Error::Device("The drive was unplugged".into()));
                    }
                }
            }
            tries += 1;
        }
    }
}

pub struct UsbDisk<P: Pipe> {
    bot: Mutex<Bot<P>>,
    block_size: u32,
    block_count: u64,
    max_transfer: usize,
    closed: AtomicBool,
    writable: AtomicBool,
}

impl<P: Pipe> UsbDisk<P> {
    /// `max_transfer`: largest single read command in bytes.
    pub fn open(pipe: P, max_transfer: usize) -> Result<Self> {
        let mut bot = Bot { pipe, tag: 0, opened: false, changed: false };
        bot.run(Command::TestUnitReady, Data::In(&mut []))?;

        let short = || Error::Device("The drive does not report its size".into());
        let mut c = [0u8; 8];
        if bot.run(Command::ReadCapacity10, Data::In(&mut c))? < 8 {
            return Err(short());
        }
        let be32 = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        let (last, block_size) = if be32(&c) == u32::MAX {
            let mut c = [0u8; 32];
            if bot.run(Command::ReadCapacity16, Data::In(&mut c))? < 12 {
                return Err(short());
            }
            (u64::from(be32(&c)) << 32 | u64::from(be32(&c[4..])), be32(&c[8..]))
        } else {
            (u64::from(be32(&c)), be32(&c[4..]))
        };
        if !block_size.is_power_of_two() || !(512..=4096).contains(&block_size) {
            return Err(Error::Device(format!("Block size {block_size} is not supported")));
        }
        let bs = block_size as usize;
        bot.opened = true;
        Ok(UsbDisk {
            bot: Mutex::new(bot),
            block_size,
            block_count: last.checked_add(1).ok_or_else(short)?,
            max_transfer: (max_transfer - max_transfer % bs).clamp(bs, 0xFFFF * bs),
            closed: AtomicBool::new(false),
            writable: AtomicBool::new(false),
        })
    }

    /// Number of blocks, if `len` bytes from `lba` on lie within the drive.
    fn check_range(&self, lba: u64, len: usize) -> Result<()> {
        let bs = self.block_size as usize;
        let end = lba.checked_add((len / bs) as u64);
        if !len.is_multiple_of(bs) || end.is_none_or(|e| e > self.block_count) {
            return Err(Error::Device("Access outside the drive".into()));
        }
        Ok(())
    }

    /// Locked per command so that parallel users take turns.
    fn bot(&self) -> Result<MutexGuard<'_, Bot<P>>> {
        let bot = self.bot.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            return Err(Error::Device("The drive is no longer open".into()));
        }
        Ok(bot)
    }

    /// Every access after this fails.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

impl<P: Pipe> BlockDev for UsbDisk<P> {
    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn block_count(&self) -> u64 {
        self.block_count
    }

    fn read_blocks(&self, mut lba: u64, buf: &mut [u8]) -> Result<()> {
        let bs = self.block_size as usize;
        self.check_range(lba, buf.len())?;
        for part in buf.chunks_mut(self.max_transfer) {
            let n = part.len() / bs;
            let cmd = match u32::try_from(lba + n as u64 - 1) {
                Ok(_) => Command::Read10 { lba: lba as u32, blocks: n as u16 },
                Err(_) => Command::Read16 { lba, blocks: n as u32 },
            };
            let len = part.len();
            if self.bot()?.run(cmd, Data::In(part))? != len {
                return Err(Error::Device("The drive returned too little data".into()));
            }
            lba += n as u64;
        }
        Ok(())
    }

    fn write_blocks(&self, mut lba: u64, data: &[u8]) -> Result<()> {
        let bs = self.block_size as usize;
        self.check_range(lba, data.len())?;
        for part in data.chunks(self.max_transfer) {
            let n = part.len() / bs;
            let cmd = match u32::try_from(lba + n as u64 - 1) {
                Ok(_) => Command::Write10 { lba: lba as u32, blocks: n as u16 },
                Err(_) => Command::Write16 { lba, blocks: n as u32 },
            };
            let mut bot = self.bot()?;
            if !self.writable.load(Ordering::SeqCst) {
                return Err(Error::Refused("Writing is turned off".into()));
            }
            if bot.run(cmd, Data::Out(part))? != part.len() {
                return Err(Error::Device("The drive did not accept all data".into()));
            }
            lba += n as u64;
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        match self.bot()?.try_run(Command::SynchronizeCache, Data::In(&mut []))? {
            // Many USB sticks have no cache and do not know this command.
            Ok(_) | Err((0x05, ..)) => Ok(()),
            Err((k, a, q)) => {
                Err(Error::Device(format!("The drive could not save its cache ({k:02X}/{a:02X}/{q:02X})")))
            }
        }
    }

    fn allow_writing(&self, allow: bool) {
        self.writable.store(allow, Ordering::SeqCst);
    }
}
