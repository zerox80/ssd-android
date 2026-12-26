//! USB Mass Storage (Bulk-Only Transport), limited to commands that read.

use crate::{block::BlockRead, Error, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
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

/// USB connection to the drive. Only command blocks go to the drive; this
/// interface offers no way to send payload data.
pub trait Pipe: Send {
    fn send_command(&mut self, cbw: &[u8; 31]) -> Result<(), PipeError>;
    /// Returns less than `buf.len()` only if the drive ends the transfer early.
    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, PipeError>;
    fn clear_halt_in(&mut self) -> Result<(), PipeError>;
    fn reset_recovery(&mut self) -> Result<(), PipeError>;
}

/// Every command this crate knows. None of them modifies the drive.
#[derive(Debug, Clone, Copy)]
enum Command {
    TestUnitReady,
    RequestSense,
    ReadCapacity10,
    ReadCapacity16,
    Read10 { lba: u32, blocks: u16 },
    Read16 { lba: u64, blocks: u32 },
}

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
            Command::Read10 { lba, blocks } => {
                c[0] = 0x28;
                c[2..6].copy_from_slice(&lba.to_be_bytes());
                c[7..9].copy_from_slice(&blocks.to_be_bytes());
                10
            }
            Command::Read16 { lba, blocks } => {
                c[0] = 0x88;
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
}

impl<P: Pipe> Bot<P> {
    /// `Ok(None)` means the drive reports an error; REQUEST SENSE has the details.
    fn exec(&mut self, cmd: Command, data: &mut [u8]) -> Result<Option<usize>, PipeError> {
        self.tag = self.tag.wrapping_add(1);
        let (cdb, cdb_len) = cmd.cdb();
        let mut cbw = [0u8; 31];
        cbw[..4].copy_from_slice(b"USBC");
        cbw[4..8].copy_from_slice(&self.tag.to_le_bytes());
        cbw[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        cbw[12] = 0x80; // data direction: always from the drive to the phone
        cbw[14] = cdb_len;
        cbw[15..].copy_from_slice(&cdb);
        self.pipe.send_command(&cbw)?;

        let mut got = 0;
        if !data.is_empty() {
            match self.pipe.receive(data) {
                Ok(n) => got = n,
                Err(PipeError::Stall) => self.pipe.clear_halt_in()?,
                Err(e) => return Err(e),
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
                Ok(Some(got.min(data.len().saturating_sub(residue))))
            }
            1 => Ok(None),
            _ => Err(PipeError::Protocol),
        }
    }

    fn run(&mut self, cmd: Command, data: &mut [u8]) -> Result<usize> {
        const MAX_TRIES: u32 = 4;
        let start = Instant::now();
        let mut tries = 0;
        loop {
            match self.exec(cmd, data) {
                Ok(Some(n)) => return Ok(n),
                Ok(None) => {
                    let mut s = [0u8; 18];
                    let sense = match self.exec(Command::RequestSense, &mut s) {
                        Ok(Some(n)) if n >= 14 => (s[2] & 0x0F, s[12], s[13]),
                        Ok(_) => (0xFF, 0, 0),
                        // The query itself failed: treat it like "Aborted Command"
                        Err(_) => {
                            let _ = self.pipe.reset_recovery();
                            (0x0B, 0, 0)
                        }
                    };
                    match sense {
                        // The drive is still waking up
                        (0x02, 0x04, _) if start.elapsed() < Duration::from_secs(10) => {
                            std::thread::sleep(Duration::from_millis(200));
                            continue;
                        }
                        // "Unit Attention" and "Aborted Command": just try again
                        (0x06 | 0x0B, ..) if tries < MAX_TRIES => {}
                        (k, a, q) => {
                            return Err(Error::Device(format!(
                                "The drive reports an error ({k:02X}/{a:02X}/{q:02X})"
                            )))
                        }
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
}

impl<P: Pipe> UsbDisk<P> {
    /// `max_transfer`: largest single read command in bytes.
    pub fn open(pipe: P, max_transfer: usize) -> Result<Self> {
        let mut bot = Bot { pipe, tag: 0 };
        bot.run(Command::TestUnitReady, &mut [])?;

        let short = || Error::Device("The drive does not report its size".into());
        let mut c = [0u8; 8];
        if bot.run(Command::ReadCapacity10, &mut c)? < 8 {
            return Err(short());
        }
        let be32 = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        let (last, block_size) = if be32(&c) == u32::MAX {
            let mut c = [0u8; 32];
            if bot.run(Command::ReadCapacity16, &mut c)? < 12 {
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
        Ok(UsbDisk {
            bot: Mutex::new(bot),
            block_size,
            block_count: last.checked_add(1).ok_or_else(short)?,
            max_transfer: (max_transfer - max_transfer % bs).clamp(bs, 0xFFFF * bs),
            closed: AtomicBool::new(false),
        })
    }

    /// Every read after this fails.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

impl<P: Pipe> BlockRead for UsbDisk<P> {
    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn block_count(&self) -> u64 {
        self.block_count
    }

    fn read_blocks(&self, mut lba: u64, buf: &mut [u8]) -> Result<()> {
        let bs = self.block_size as usize;
        let blocks = (buf.len() / bs) as u64;
        if !buf.len().is_multiple_of(bs) || lba.checked_add(blocks).is_none_or(|e| e > self.block_count) {
            return Err(Error::Device("Read outside the drive".into()));
        }
        for part in buf.chunks_mut(self.max_transfer) {
            let n = part.len() / bs;
            // Lock per command so that parallel readers take turns.
            let mut bot = self.bot.lock().unwrap_or_else(|e| e.into_inner());
            if self.closed.load(Ordering::SeqCst) {
                return Err(Error::Device("The drive is no longer open".into()));
            }
            let cmd = match u32::try_from(lba + n as u64 - 1) {
                Ok(_) => Command::Read10 { lba: lba as u32, blocks: n as u16 },
                Err(_) => Command::Read16 { lba, blocks: n as u32 },
            };
            if bot.run(cmd, part)? != part.len() {
                return Err(Error::Device("The drive returned too little data".into()));
            }
            lba += n as u64;
        }
        Ok(())
    }
}
