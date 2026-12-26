//! Reading exFAT, following the specification published by Microsoft.

use crate::{block::Region, le16, le32, le64, Error, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const END_OF_CHAIN: u32 = 0xFFFF_FFFF;
const MAX_DIR_BYTES: u64 = 256 << 20;
const FAT_CHUNK: u64 = 64 << 10;
const READ_AHEAD: usize = 1 << 20;
/// The directory cache is cleared once it holds this many entries.
const MAX_CACHED_ENTRIES: usize = 400_000;

pub fn is_boot_sector(b: &[u8]) -> bool {
    b.len() >= 512 && &b[3..11] == b"EXFAT   " && b[510..512] == [0x55, 0xAA]
}

fn bad(m: &str) -> Error {
    Error::Format(format!("exFAT: {m}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub attributes: u16,
    pub size: u64,
    /// Modification time in milliseconds since 1970, 0 = unknown.
    pub modified: i64,
    valid: u64,
    first_cluster: u32,
    contiguous: bool,
}

#[derive(Default)]
pub struct Dir {
    pub entries: Vec<Entry>,
    /// Entries with a wrong checksum or an incomplete structure.
    pub damaged: u32,
    index: HashMap<String, usize>,
    label: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct Run {
    at: u64,
    disk: u64,
    len: u64,
}

#[derive(Debug, Clone)]
struct Layout {
    sector_shift: u8,
    cluster_shift: u8,
    fat: u64,
    heap: u64,
    clusters: u32,
    root: u32,
    volume_len: u64,
    dirty: bool,
}

impl Layout {
    /// Validates one of the two boot regions including its checksum.
    fn parse(part: &Region, backup: bool) -> Result<Layout> {
        // The sector size is stored in the boot sector itself, so finding the
        // backup copy means trying each possible size.
        let shifts = if backup { 9..=12 } else { 0..=0 };
        for guess in shifts {
            let base = if backup { 12u64 << guess } else { 0 };
            let mut b = [0u8; 512];
            part.read_at(base, &mut b)?;
            if !is_boot_sector(&b) || (backup && b[108] != guess) {
                continue;
            }
            return Self::parse_at(part, base, &b);
        }
        Err(bad("boot sector is missing"))
    }

    fn parse_at(part: &Region, base: u64, b: &[u8; 512]) -> Result<Layout> {
        let (ss, cs) = (b[108], b[109]);
        if !(9..=12).contains(&ss) || cs > 25 - ss {
            return Err(bad("invalid sector or cluster size"));
        }
        let mut region = vec![0u8; 12 << ss];
        part.read_at(base, &mut region)?;
        let (body, stored) = region.split_at(11 << ss);
        let sum = body
            .iter()
            .enumerate()
            .filter(|(i, _)| !matches!(i, 106 | 107 | 112))
            .fold(0u32, |s, (_, &x)| s.rotate_right(1).wrapping_add(u32::from(x)));
        if stored.chunks_exact(4).any(|c| le32(c, 0) != sum) {
            return Err(bad("boot region checksum does not match"));
        }

        let flags = le16(b, 106);
        let fat_len = u64::from(le32(b, 84)) << ss;
        let second_fat = b[110] == 2 && flags & 1 != 0;
        let l = Layout {
            sector_shift: ss,
            cluster_shift: ss + cs,
            fat: (u64::from(le32(b, 80)) << ss) + if second_fat { fat_len } else { 0 },
            heap: u64::from(le32(b, 88)) << ss,
            clusters: le32(b, 92),
            root: le32(b, 96),
            volume_len: le64(b, 72).checked_mul(1 << ss).ok_or_else(|| bad("invalid size"))?,
            dirty: flags & 2 != 0,
        };
        let heap_end = l.heap + (u64::from(l.clusters) << l.cluster_shift);
        if l.volume_len > part.len()
            || heap_end > l.volume_len
            || l.clusters > 0xFFFF_FFF5
            || (u64::from(l.clusters) + 2) * 4 > fat_len
            || !l.contains(l.root)
        {
            return Err(bad("inconsistent sizes"));
        }
        Ok(l)
    }

    fn contains(&self, cluster: u32) -> bool {
        cluster >= 2 && cluster - 2 < self.clusters
    }

    fn cluster_size(&self) -> u64 {
        1 << self.cluster_shift
    }

    fn offset(&self, cluster: u32) -> u64 {
        self.heap + (u64::from(cluster - 2) << self.cluster_shift)
    }
}

pub struct Volume {
    part: Region,
    layout: Layout,
    fat_cache: Mutex<HashMap<u64, Arc<Vec<u8>>>>,
    dirs: Mutex<HashMap<u32, Arc<Dir>>>,
    label: String,
}

impl Volume {
    pub fn open(part: Region) -> Result<Volume> {
        let layout = match Layout::parse(&part, false) {
            Err(e @ Error::Format(_)) => Layout::parse(&part, true).map_err(|_| e)?,
            other => other?,
        };
        let mut v = Volume {
            part,
            layout,
            fat_cache: Mutex::default(),
            dirs: Mutex::default(),
            label: String::new(),
        };
        v.label = v.list("")?.label.clone().unwrap_or_default();
        Ok(v)
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn size(&self) -> u64 {
        self.layout.volume_len
    }

    pub fn cluster_size(&self) -> u64 {
        self.layout.cluster_size()
    }

    pub fn sector_size(&self) -> u32 {
        1 << self.layout.sector_shift
    }

    /// The drive was not cleanly ejected last time.
    pub fn is_dirty(&self) -> bool {
        self.layout.dirty
    }

    fn fat_entry(&self, cluster: u32) -> Result<u32> {
        let pos = u64::from(cluster) * 4;
        let (chunk, within) = (pos / FAT_CHUNK, (pos % FAT_CHUNK) as usize);
        let mut cache = self.fat_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(data) = cache.get(&chunk) {
            return Ok(le32(data, within));
        }
        let start = chunk * FAT_CHUNK;
        let end = ((u64::from(self.layout.clusters) + 2) * 4).min(start + FAT_CHUNK);
        let mut data = vec![0u8; (end - start) as usize];
        self.part.read_at(self.layout.fat + start, &mut data)?;
        if cache.len() >= 64 {
            cache.clear();
        }
        let value = le32(&data, within);
        cache.insert(chunk, Arc::new(data));
        Ok(value)
    }

    /// Contiguous pieces of a file. `bytes` = `None` follows the chain to its
    /// end (only needed for the root directory).
    fn runs(&self, first: u32, contiguous: bool, bytes: Option<u64>) -> Result<Vec<Run>> {
        let l = &self.layout;
        let size = l.cluster_size();
        let wanted = match bytes {
            Some(0) => return Ok(vec![]),
            Some(b) => b.div_ceil(size),
            None => MAX_DIR_BYTES.div_ceil(size),
        };
        if !l.contains(first) || wanted > u64::from(l.clusters) && bytes.is_some() {
            return Err(bad("file refers to invalid clusters"));
        }
        if contiguous {
            if u64::from(first - 2) + wanted > u64::from(l.clusters) {
                return Err(bad("file extends past the end of the partition"));
            }
            return Ok(vec![Run { at: 0, disk: l.offset(first), len: wanted * size }]);
        }
        let mut runs: Vec<Run> = Vec::new();
        let (mut cluster, mut at) = (first, 0);
        loop {
            let disk = l.offset(cluster);
            match runs.last_mut() {
                Some(r) if r.disk + r.len == disk => r.len += size,
                _ => runs.push(Run { at, disk, len: size }),
            }
            at += size;
            if at / size >= wanted {
                return Ok(runs);
            }
            let next = self.fat_entry(cluster)?;
            if next == END_OF_CHAIN {
                return if bytes.is_none() { Ok(runs) } else { Err(bad("cluster chain ends too early")) };
            }
            if !l.contains(next) {
                return Err(bad("cluster chain is damaged"));
            }
            cluster = next;
        }
    }

    fn read_runs(&self, runs: &[Run], mut off: u64, mut buf: &mut [u8]) -> Result<()> {
        let mut i = runs.partition_point(|r| r.at + r.len <= off);
        while !buf.is_empty() {
            let r = runs.get(i).ok_or_else(|| bad("read past the end of the file"))?;
            let within = off - r.at;
            let n = (r.len - within).min(buf.len() as u64) as usize;
            let (now, rest) = buf.split_at_mut(n);
            self.part.read_at(r.disk + within, now)?;
            buf = rest;
            off += n as u64;
            i += 1;
        }
        Ok(())
    }

    fn read_dir(&self, first: u32, contiguous: bool, bytes: Option<u64>) -> Result<Dir> {
        if bytes.is_some_and(|b| b > MAX_DIR_BYTES) {
            return Err(bad("directory is larger than allowed"));
        }
        let runs = self.runs(first, contiguous, bytes)?;
        let total = runs.last().map_or(0, |r| r.at + r.len);
        let mut dir = Dir::default();
        let mut set: Vec<u8> = Vec::new();
        let mut missing = 0;
        let mut off = 0;
        let mut step = 32u64 << 10;
        let mut buf = Vec::new();
        'read: while off < total {
            buf.resize(step.min(total - off) as usize, 0);
            self.read_runs(&runs, off, &mut buf)?;
            off += buf.len() as u64;
            step = (step * 2).min(512 << 10);
            for e in buf.chunks_exact(32) {
                // The directory is unused from here on. fsck.exfat 1.3 lacks
                // this early stop and reads the rest anyway.
                if e[0] == 0 {
                    break 'read;
                }
                if missing > 0 {
                    if e[0] & 0xC0 == 0xC0 {
                        set.extend_from_slice(e);
                        missing -= 1;
                        if missing == 0 {
                            dir.add(&set);
                        }
                        continue;
                    }
                    dir.damaged += 1;
                    missing = 0;
                }
                match e[0] {
                    0x85 if (2..=18).contains(&e[1]) => {
                        set.clear();
                        set.extend_from_slice(e);
                        missing = e[1];
                    }
                    0x85 => dir.damaged += 1,
                    0x83 => {
                        let n = usize::from(e[1]).min(11);
                        dir.label = Some(utf16(&e[2..2 + n * 2]));
                    }
                    _ => {}
                }
            }
        }
        if missing > 0 {
            dir.damaged += 1;
        }
        dir.index = dir.entries.iter().enumerate().map(|(i, e)| (e.name.clone(), i)).collect();
        Ok(dir)
    }

    fn open_dir(&self, e: &Entry) -> Result<Arc<Dir>> {
        if !e.is_dir {
            return Err(Error::NotFound(e.name.clone()));
        }
        if e.first_cluster == 0 {
            return Ok(Arc::default());
        }
        let lock = || self.dirs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = lock().get(&e.first_cluster) {
            return Ok(d.clone());
        }
        let is_root = e.first_cluster == self.layout.root;
        let dir = Arc::new(self.read_dir(e.first_cluster, e.contiguous, (!is_root).then_some(e.size))?);
        let mut cache = lock();
        let cached: usize = cache.values().map(|d| d.entries.len()).sum();
        if cached + dir.entries.len() > MAX_CACHED_ENTRIES {
            cache.clear();
        }
        cache.insert(e.first_cluster, dir.clone());
        Ok(dir)
    }

    /// Paths are separated by `/`; the root directory is `""`.
    pub fn stat(&self, path: &str) -> Result<Entry> {
        let mut e = Entry {
            name: String::new(),
            is_dir: true,
            attributes: 0x10,
            size: 0,
            modified: 0,
            valid: 0,
            first_cluster: self.layout.root,
            contiguous: false,
        };
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let dir = self.open_dir(&e)?;
            let i = dir.index.get(part).ok_or_else(|| Error::NotFound(path.into()))?;
            e = dir.entries[*i].clone();
        }
        Ok(e)
    }

    pub fn list(&self, path: &str) -> Result<Arc<Dir>> {
        self.open_dir(&self.stat(path)?)
    }

    pub fn open_file(self: &Arc<Self>, path: &str) -> Result<File> {
        let e = self.stat(path)?;
        if e.is_dir {
            return Err(Error::Format(format!("{path} is a directory")));
        }
        Ok(File {
            runs: self.runs(e.first_cluster, e.contiguous, Some(e.size))?,
            size: e.size,
            valid: e.valid.min(e.size),
            vol: self.clone(),
            ahead: Mutex::default(),
        })
    }
}

impl Dir {
    /// `set`: a complete set of file, stream and name entries.
    fn add(&mut self, set: &[u8]) {
        let sum = set
            .iter()
            .enumerate()
            .filter(|(i, _)| !matches!(i, 2 | 3))
            .fold(0u16, |s, (_, &x)| s.rotate_right(1).wrapping_add(u16::from(x)));
        if sum != le16(set, 2) {
            self.damaged += 1;
            return;
        }
        let stream = &set[32..64];
        let units = usize::from(stream[3]);
        let mut name = Vec::with_capacity(units * 2);
        for e in set[64..].chunks_exact(32).filter(|e| e[0] == 0xC1) {
            name.extend_from_slice(&e[2..]);
        }
        if stream[0] != 0xC0 || units == 0 || name.len() < units * 2 {
            self.damaged += 1;
            return;
        }
        let attributes = le16(set, 4);
        let allocated = stream[1] & 1 != 0;
        self.entries.push(Entry {
            name: utf16(&name[..units * 2]),
            is_dir: attributes & 0x10 != 0,
            attributes,
            size: le64(stream, 24),
            modified: unix_millis(le32(set, 12), set[21], set[23]),
            valid: le64(stream, 8),
            first_cluster: if allocated { le32(stream, 20) } else { 0 },
            contiguous: stream[1] & 2 != 0,
        });
    }
}

fn utf16(b: &[u8]) -> String {
    let units: Vec<u16> = b.chunks_exact(2).map(|c| le16(c, 0)).collect();
    // '/' is forbidden in exFAT names and would break up paths here.
    String::from_utf16_lossy(&units).replace(['/', '\0'], "\u{FFFD}")
}

fn unix_millis(t: u32, ten_ms: u8, offset: u8) -> i64 {
    let (month, day) = (i64::from(t >> 21 & 15), i64::from(t >> 16 & 31));
    if !(1..=12).contains(&month) || day == 0 {
        return 0;
    }
    let year = i64::from(t >> 25) + 1980 - i64::from(month <= 2);
    let (era, yoe) = (year / 400, year % 400);
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let secs = i64::from(t >> 11 & 31) * 3600 + i64::from(t >> 5 & 63) * 60 + i64::from(t & 31) * 2;
    // Bit 7 = time zone is valid, below it a signed 7-bit count of quarter hours.
    let quarter_hours = if offset & 0x80 != 0 { i64::from((offset << 1) as i8 >> 1) } else { 0 };
    (days * 86_400 + secs - quarter_hours * 900) * 1000 + i64::from(ten_ms.min(199)) * 10
}

#[derive(Default)]
struct Ahead {
    start: u64,
    data: Vec<u8>,
    next: u64,
}

pub struct File {
    vol: Arc<Volume>,
    runs: Vec<Run>,
    size: u64,
    valid: u64,
    ahead: Mutex<Ahead>,
}

impl File {
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Returns the number of bytes read, 0 at the end of the file.
    pub fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<usize> {
        if off >= self.size {
            return Ok(0);
        }
        let n = (self.size - off).min(buf.len() as u64) as usize;
        let buf = &mut buf[..n];
        // Past `valid` the drive holds stale data; the specification defines
        // that range as zeros.
        let real = self.valid.saturating_sub(off).min(n as u64) as usize;
        let (real, zeros) = buf.split_at_mut(real);
        zeros.fill(0);
        if real.is_empty() {
            return Ok(n);
        }

        let mut a = self.ahead.lock().unwrap_or_else(|e| e.into_inner());
        let end = off + real.len() as u64;
        if off < a.start || end > a.start + a.data.len() as u64 {
            let sequential = off == a.next;
            a.next = end;
            if !sequential || real.len() >= READ_AHEAD {
                drop(a);
                self.vol.read_runs(&self.runs, off, real)?;
                return Ok(n);
            }
            let want = (self.valid - off).min(READ_AHEAD as u64) as usize;
            let mut data = std::mem::take(&mut a.data);
            data.resize(want, 0);
            self.vol.read_runs(&self.runs, off, &mut data)?;
            a.start = off;
            a.data = data;
        }
        a.next = end;
        let from = (off - a.start) as usize;
        real.copy_from_slice(&a.data[from..from + real.len()]);
        Ok(n)
    }
}
