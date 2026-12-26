//! Finding partitions: GPT (including its backup), MBR, or a drive without a table.

use crate::{block::BlockRead, block::Region, exfat, le32, le64, Error, Result};
use std::sync::Arc;

pub fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |mut c, &b| {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = c >> 1 ^ (0xEDB8_8320 & (c & 1).wrapping_neg());
        }
        c
    })
}

fn read(dev: &Arc<dyn BlockRead>, lba: u64, bytes: usize) -> Result<Vec<u8>> {
    let bs = dev.block_size() as usize;
    let mut buf = vec![0u8; bytes.div_ceil(bs) * bs];
    dev.read_blocks(lba, &mut buf)?;
    Ok(buf)
}

/// `(first block, number of blocks)` for each used entry.
fn gpt(dev: &Arc<dyn BlockRead>, header_lba: u64) -> Result<Vec<(u64, u64)>> {
    let bad = || Error::Format("The GPT partition table is damaged".into());
    let mut h = read(dev, header_lba, 512)?;
    let size = le32(&h, 12) as usize;
    if &h[..8] != b"EFI PART" || !(92..=512).contains(&size) {
        return Err(bad());
    }
    let crc = le32(&h, 16);
    h[16..20].fill(0);
    if crc32(&h[..size]) != crc {
        return Err(bad());
    }
    let (table, count, step) = (le64(&h, 72), le32(&h, 80) as usize, le32(&h, 84) as usize);
    if count > 1024 || !(128..=4096).contains(&step) {
        return Err(bad());
    }
    let entries = read(dev, table, count * step)?;
    let entries = &entries[..count * step];
    if crc32(entries) != le32(&h, 88) {
        return Err(bad());
    }
    Ok(entries
        .chunks_exact(step)
        .filter(|e| e[..16].iter().any(|&b| b != 0))
        .map(|e| (le64(e, 32), le64(e, 40)))
        .filter(|&(first, last)| first > 0 && last >= first && last < u64::MAX)
        .map(|(first, last)| (first, last - first + 1))
        .collect())
}

fn partitions(dev: &Arc<dyn BlockRead>) -> Result<Vec<(u64, u64)>> {
    let mbr = read(dev, 0, 512)?;
    if exfat::is_boot_sector(&mbr) {
        return Ok(vec![(0, dev.block_count())]);
    }
    if mbr[510..512] != [0x55, 0xAA] {
        return Err(Error::Format("No partition table found".into()));
    }
    let entries: Vec<_> = mbr[446..510].chunks_exact(16).collect();
    if entries.iter().any(|e| e[4] == 0xEE) {
        return match gpt(dev, 1) {
            Err(Error::Format(_)) => gpt(dev, dev.block_count() - 1),
            other => other,
        };
    }
    Ok(entries
        .iter()
        .filter(|e| e[4] != 0)
        .map(|e| (u64::from(le32(e, 8)), u64::from(le32(e, 12))))
        .collect())
}

/// Finds the largest exFAT partition. Only the first block of every other
/// partition is looked at.
pub fn find_exfat(dev: &Arc<dyn BlockRead>) -> Result<Region> {
    partitions(dev)?
        .into_iter()
        .filter(|&(first, blocks)| {
            blocks > 0
                && first < dev.block_count()
                && read(dev, first, 512).is_ok_and(|b| exfat::is_boot_sector(&b))
        })
        .max_by_key(|&(_, blocks)| blocks)
        .ok_or_else(|| Error::Format("No exFAT partition found".into()))
        .and_then(|(first, blocks)| Region::new(dev.clone(), first, blocks))
}
