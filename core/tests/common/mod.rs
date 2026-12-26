//! A simulated USB drive with a hand-built exFAT volume.
#![allow(dead_code)]

use ssdcore::partition::crc32;
use ssdcore::scsi::{Pipe, PipeError};
use ssdcore::session::Session;
use ssdcore::Error;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

pub const SECTOR: usize = 512;
pub const CLUSTER: usize = 4096;
pub const CLUSTERS: u32 = 6000;
pub const HEAP_SECTOR: u32 = 256;
pub const FAT_SECTOR: u32 = 128;
pub const VOLUME_SECTORS: u64 = HEAP_SECTOR as u64 + CLUSTERS as u64 * 8;

// ---------- Drive ----------

#[derive(Clone, Default)]
pub struct Disk {
    pub count: u64,
    /// Shared, so that a copy of the whole drive is cheap.
    pub sectors: HashMap<u64, Arc<Vec<u8>>>,
}

impl Disk {
    pub fn write_sectors(&mut self, lba: u64, data: &[u8]) {
        for (i, s) in data.chunks(SECTOR).enumerate() {
            self.sectors.insert(lba + i as u64, Arc::new(s.to_vec()));
        }
    }
    pub fn write(&mut self, byte: u64, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            let at = byte + i as u64;
            let s = self.sectors.entry(at / SECTOR as u64).or_insert_with(|| Arc::new(vec![0; SECTOR]));
            Arc::make_mut(s)[(at % SECTOR as u64) as usize] = b;
        }
    }
    pub fn read(&self, lba: u64) -> Vec<u8> {
        self.sectors.get(&lba).map_or_else(|| vec![0; SECTOR], |s| s.to_vec())
    }
}

/// What reached the drive, in order.
pub enum Op {
    Write(u64, Vec<u8>),
    Flush,
    /// Set by a test: from here on, state number `n` has been promised.
    Mark(usize),
}

#[derive(Default)]
pub struct Log {
    pub opcodes: Vec<u8>,
    pub blocks: u64,
    pub history: Vec<Op>,
}

impl Log {
    /// The drive as it looks after everything in the history.
    pub fn apply(&self, disk: &Disk) -> Disk {
        let mut d = disk.clone();
        for op in &self.history {
            if let Op::Write(lba, data) = op {
                d.write_sectors(*lba, data);
            }
        }
        d
    }
}

pub struct FakeUsb {
    pub disk: Arc<Disk>,
    pub log: Arc<Mutex<Log>>,
    pub queue: VecDeque<Result<Vec<u8>, PipeError>>,
    pub sense: Option<(u8, u8)>,
    pub receives: usize,
    pub fail_at: HashMap<usize, PipeError>,
    pub sends: usize,
    pub fail_send_at: HashMap<usize, PipeError>,
    pub gone: bool,
    pub protected: bool,
    /// Position of the write command that waits for its data.
    pub writing: Option<u64>,
}

impl FakeUsb {
    pub fn new(disk: &Arc<Disk>) -> (Self, Arc<Mutex<Log>>) {
        let log = Arc::new(Mutex::new(Log::default()));
        let usb = FakeUsb {
            disk: disk.clone(),
            log: log.clone(),
            queue: VecDeque::new(),
            sense: Some((0x06, 0x28)), // "Unit Attention" right after plugging in
            receives: 0,
            fail_at: HashMap::new(),
            sends: 0,
            fail_send_at: HashMap::new(),
            gone: false,
            protected: false,
            writing: None,
        };
        (usb, log)
    }
}

impl Pipe for FakeUsb {
    fn send_command(&mut self, cbw: &[u8; 31]) -> Result<(), PipeError> {
        if self.gone {
            return Err(PipeError::Gone);
        }
        assert_eq!(&cbw[..4], b"USBC");
        let want = u32::from_le_bytes(cbw[8..12].try_into().unwrap()) as usize;
        let c = &cbw[15..];
        let is_write = matches!(c[0], 0x2A | 0x8A);
        assert_eq!(cbw[12], if is_write { 0 } else { 0x80 }, "data direction");
        self.log.lock().unwrap().opcodes.push(c[0]);
        self.queue.clear();
        self.writing = None;
        if is_write && self.protected && self.sense.is_none() {
            self.sense = Some((0x07, 0x27));
        }
        let (mut data, mut status) = (vec![], 0);
        if c[0] != 0x03 && self.sense.is_some() {
            status = 1;
        } else {
            match c[0] {
                0x00 => {}
                0x03 => {
                    let (k, a) = self.sense.take().unwrap_or((0, 0));
                    data = vec![0; 18];
                    (data[0], data[2], data[7], data[12]) = (0x70, k, 10, a);
                }
                0x25 => {
                    let last = u32::try_from(self.disk.count - 1).unwrap_or(u32::MAX);
                    data.extend(last.to_be_bytes());
                    data.extend((SECTOR as u32).to_be_bytes());
                }
                0x9E => {
                    assert_eq!(c[1] & 0x1F, 0x10, "only READ CAPACITY(16)");
                    data.extend((self.disk.count - 1).to_be_bytes());
                    data.extend((SECTOR as u32).to_be_bytes());
                    data.resize(32, 0);
                }
                0x35 => self.log.lock().unwrap().history.push(Op::Flush),
                0x28 | 0x88 | 0x2A | 0x8A => {
                    let (lba, n) = if c[0] < 0x80 {
                        (u32::from_be_bytes(c[2..6].try_into().unwrap()).into(),
                         u16::from_be_bytes(c[7..9].try_into().unwrap()).into())
                    } else {
                        (u64::from_be_bytes(c[2..10].try_into().unwrap()),
                         u32::from_be_bytes(c[10..14].try_into().unwrap()))
                    };
                    assert!(lba + u64::from(n) <= self.disk.count);
                    if is_write {
                        assert_eq!(want, n as usize * SECTOR);
                        self.writing = Some(lba);
                    } else {
                        self.log.lock().unwrap().blocks += u64::from(n);
                        (0..u64::from(n)).for_each(|i| data.extend(self.disk.read(lba + i)));
                    }
                }
                op => panic!("FORBIDDEN COMMAND {op:#04x}"),
            }
        }
        assert!(data.len() <= want);
        let mut csw = b"USBS".to_vec();
        csw.extend(&cbw[4..8]);
        let residue = if is_write && status == 0 { 0 } else { want - data.len() };
        csw.extend((residue as u32).to_le_bytes());
        csw.push(status);
        if want > 0 && !is_write {
            self.queue.push_back(if status == 0 { Ok(data) } else { Err(PipeError::Stall) });
        }
        self.queue.push_back(Ok(csw));
        Ok(())
    }
    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, PipeError> {
        self.receives += 1;
        if let Some(e) = self.fail_at.remove(&self.receives) {
            self.gone |= e == PipeError::Gone;
            return Err(e);
        }
        let d = self.queue.pop_front().unwrap_or(Err(PipeError::Timeout))?;
        if d.len() > buf.len() {
            return Err(PipeError::Os(75)); // EOVERFLOW, like the real USB driver
        }
        buf[..d.len()].copy_from_slice(&d);
        Ok(d.len())
    }
    fn send_data(&mut self, data: &[u8]) -> Result<usize, PipeError> {
        self.sends += 1;
        let Some(lba) = self.writing.take() else { return Err(PipeError::Stall) };
        let failure = self.fail_send_at.remove(&self.sends);
        // An interrupted transfer still leaves its first half on the drive.
        let n = if failure.is_some() { (data.len() / 2).next_multiple_of(SECTOR) } else { data.len() };
        Arc::make_mut(&mut self.disk).write_sectors(lba, &data[..n]);
        self.log.lock().unwrap().history.push(Op::Write(lba, data[..n].to_vec()));
        match failure {
            None => Ok(n),
            Some(e) => {
                self.gone |= e == PipeError::Gone;
                // The drive reports the failed command as failed.
                if e == PipeError::Stall {
                    self.sense = Some((0x0B, 0));
                    self.queue.back_mut().unwrap().as_mut().unwrap()[12] = 1;
                }
                Err(e)
            }
        }
    }
    fn clear_halt_in(&mut self) -> Result<(), PipeError> {
        Ok(())
    }
    fn clear_halt_out(&mut self) -> Result<(), PipeError> {
        Ok(())
    }
    fn reset_recovery(&mut self) -> Result<(), PipeError> {
        self.queue.clear();
        self.writing = None;
        Ok(())
    }
}

// ---------- Building exFAT ----------

pub struct Fs {
    pub disk: Disk,
    pub base: u64,
    pub next: u32,
    pub bitmap: Vec<u8>,
}

pub fn checksum32(data: &[u8], skip: &[usize]) -> u32 {
    data.iter().enumerate().filter(|(i, _)| !skip.contains(i))
        .fold(0u32, |s, (_, &b)| s.rotate_right(1).wrapping_add(b.into()))
}

impl Fs {
    pub fn new(base_lba: u64, disk_sectors: u64) -> Fs {
        let mut fs = Fs {
            disk: Disk { count: disk_sectors, ..Disk::default() },
            base: base_lba * SECTOR as u64,
            next: 5, // 2 = bitmap, 3 = up-case table, 4 = root directory
            bitmap: vec![0; CLUSTERS.div_ceil(8) as usize],
        };
        let mut boot = vec![0u8; 11 * SECTOR];
        boot[..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        boot[3..11].copy_from_slice(b"EXFAT   ");
        boot[72..80].copy_from_slice(&VOLUME_SECTORS.to_le_bytes());
        boot[80..84].copy_from_slice(&FAT_SECTOR.to_le_bytes());
        boot[84..88].copy_from_slice(&(HEAP_SECTOR - FAT_SECTOR).to_le_bytes());
        boot[88..92].copy_from_slice(&HEAP_SECTOR.to_le_bytes());
        boot[92..96].copy_from_slice(&CLUSTERS.to_le_bytes());
        boot[96..100].copy_from_slice(&4u32.to_le_bytes());
        boot[105] = 1;
        boot[106] = 2; // VolumeDirty, as left behind when Android aborts its check
        (boot[108], boot[109], boot[110], boot[112]) = (9, 3, 1, 42);
        for s in 0..9 {
            boot[s * SECTOR + 510..s * SECTOR + 512].copy_from_slice(&[0x55, 0xAA]);
        }
        let sum = checksum32(&boot, &[106, 107, 112]).to_le_bytes();
        boot.extend(sum.iter().cycle().take(SECTOR));
        fs.disk.write(fs.base, &boot);
        fs.disk.write(fs.base + 12 * SECTOR as u64, &boot);
        for c in 2..5 {
            fs.link(c, u32::MAX);
            fs.mark(c);
        }
        fs.put(3, &upcase_table());
        fs
    }
    pub fn mark(&mut self, cluster: u32) {
        let i = cluster as usize - 2;
        self.bitmap[i / 8] |= 1 << (i % 8);
    }
    pub fn link(&mut self, cluster: u32, to: u32) {
        let at = self.base + u64::from(FAT_SECTOR) * SECTOR as u64 + u64::from(cluster) * 4;
        self.disk.write(at, &to.to_le_bytes());
    }
    pub fn put(&mut self, cluster: u32, data: &[u8]) {
        let at = self.base + u64::from(HEAP_SECTOR) * SECTOR as u64 + u64::from(cluster - 2) * CLUSTER as u64;
        self.disk.write(at, data);
    }
    /// Stores data. `scattered`: clusters chained backwards, with gaps.
    pub fn store(&mut self, data: &[u8], scattered: bool) -> u32 {
        let n = data.len().div_ceil(CLUSTER) as u32;
        let at = self.next;
        self.next += if scattered { n * 2 } else { n };
        assert!(self.next < CLUSTERS);
        let cl = |i: u32| if scattered { at + (n - 1 - i) * 2 } else { at + i };
        for (i, part) in data.chunks(CLUSTER).enumerate() {
            let i = i as u32;
            self.put(cl(i), part);
            self.mark(cl(i));
            // The FAT is not valid for contiguous files, so put garbage there.
            self.link(cl(i), if !scattered { 0xDEAD } else if i + 1 == n { u32::MAX } else { cl(i + 1) });
        }
        cl(0)
    }
    pub fn file(&mut self, name: &str, data: &[u8], scattered: bool) -> Vec<u8> {
        let first = if data.is_empty() { 0 } else { self.store(data, scattered) };
        entry(name, 0x20, first, !scattered, data.len() as u64, data.len() as u64)
    }
    pub fn dir(&mut self, name: &str, mut entries: Vec<u8>, bytes: usize, scattered: bool) -> Vec<u8> {
        assert!(entries.len() <= bytes);
        entries.resize(bytes, 0);
        let first = self.store(&entries, scattered);
        entry(name, 0x10, first, !scattered, bytes as u64, bytes as u64)
    }
    /// Finishes the volume: bitmap, up-case table and root directory.
    pub fn root(&mut self, entries: &[u8]) {
        let table = upcase_table();
        let mut all = vec![0u8; 64];
        all[0] = 0x81;
        all[20] = 2;
        all[24..32].copy_from_slice(&(self.bitmap.len() as u64).to_le_bytes());
        all[32] = 0x82;
        all[36..40].copy_from_slice(&checksum32(&table, &[]).to_le_bytes());
        all[52] = 3;
        all[56..64].copy_from_slice(&(table.len() as u64).to_le_bytes());
        all.extend(entries);
        assert!(all.len() <= CLUSTER);
        self.put(4, &all);
        // Free space is not empty on real drives: remains of an old folder.
        let free = |c: &usize| self.bitmap[(c - 2) / 8] >> ((c - 2) % 8) & 1 == 0;
        for c in (5..2000).filter(free).collect::<Vec<_>>() {
            self.put(c as u32, &remains());
        }
        self.put(2, &self.bitmap.clone());
    }
}

/// One cluster of a deleted folder, with entries that look valid.
pub fn remains() -> Vec<u8> {
    let mut all: Vec<u8> = (0..42).flat_map(|i| entry(&format!("ghost {i}"), 0x20, 5, true, 9, 9)).collect();
    all.resize(CLUSTER, 0);
    all
}

/// Latin, Greek and Cyrillic letters; 0xFFFF n = the next n stay the same.
pub fn upcase_table() -> Vec<u8> {
    let mut t: Vec<u16> = vec![];
    for u in 0..0x460u16 {
        let c = char::from_u32(u.into()).unwrap();
        let mut up = c.to_uppercase();
        t.push(match (up.next(), up.next()) {
            (Some(x), None) => x as u32 as u16,
            _ => u,
        });
    }
    t.extend([0xFFFF, 0xFFFF - 0x460 + 1]);
    t.iter().flat_map(|u| u.to_le_bytes()).collect()
}

pub fn entry(name: &str, attr: u16, first: u32, contiguous: bool, valid: u64, size: u64) -> Vec<u8> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let names = units.len().div_ceil(15);
    let mut s = vec![0u8; 64 + names * 32];
    s[0] = 0x85;
    s[1] = 1 + names as u8;
    s[4..6].copy_from_slice(&attr.to_le_bytes());
    // 2026-12-26 17:40:12 at UTC+1
    let t: u32 = 46 << 25 | 12 << 21 | 26 << 16 | 17 << 11 | 40 << 5 | 6;
    s[12..16].copy_from_slice(&t.to_le_bytes());
    s[21] = 101;
    s[23] = 0x84;
    s[32] = 0xC0;
    s[33] = if first == 0 { 0 } else { 1 | u8::from(contiguous) << 1 };
    s[35] = units.len() as u8;
    s[40..48].copy_from_slice(&valid.to_le_bytes());
    s[52..56].copy_from_slice(&first.to_le_bytes());
    s[56..64].copy_from_slice(&size.to_le_bytes());
    for (i, part) in units.chunks(15).enumerate() {
        let at = 64 + i * 32;
        s[at] = 0xC1;
        for (j, u) in part.iter().enumerate() {
            s[at + 2 + j * 2..at + 4 + j * 2].copy_from_slice(&u.to_le_bytes());
        }
    }
    let sum = s.iter().enumerate().filter(|(i, _)| *i != 2 && *i != 3)
        .fold(0u16, |c, (_, &b)| c.rotate_right(1).wrapping_add(b.into()));
    s[2..4].copy_from_slice(&sum.to_le_bytes());
    s
}

pub fn label(name: &str) -> Vec<u8> {
    let mut e = vec![0u8; 32];
    e[0] = 0x83;
    e[1] = name.encode_utf16().count() as u8;
    for (i, u) in name.encode_utf16().enumerate() {
        e[2 + i * 2..4 + i * 2].copy_from_slice(&u.to_le_bytes());
    }
    e
}

/// Writes a GPT with one LUKS partition and the exFAT partition.
pub fn gpt(disk: &mut Disk, exfat_lba: u64, break_primary: bool) {
    let last = disk.count - 1;
    let mut mbr = [0u8; SECTOR];
    mbr[450] = 0xEE;
    mbr[510..].copy_from_slice(&[0x55, 0xAA]);
    disk.write(0, &mbr);
    let mut table = vec![0u8; 128 * 128];
    for (i, (first, end)) in [(40u64, 99u64), (exfat_lba, exfat_lba + VOLUME_SECTORS - 1)].into_iter().enumerate() {
        table[i * 128..i * 128 + 16].fill(0xA0 + i as u8);
        table[i * 128 + 32..i * 128 + 40].copy_from_slice(&first.to_le_bytes());
        table[i * 128 + 40..i * 128 + 48].copy_from_slice(&end.to_le_bytes());
    }
    for (at, table_at) in [(1, 2), (last, last - 32)] {
        let mut h = [0u8; 92];
        h[..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x10000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[72..80].copy_from_slice(&u64::to_le_bytes(table_at));
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&crc32(&table).to_le_bytes());
        let crc = crc32(&h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        disk.write(at * SECTOR as u64, &h);
        disk.write(table_at * SECTOR as u64, &table);
    }
    disk.write(40 * SECTOR as u64, b"LUKS\xBA\xBE\0\x02");
    if break_primary {
        disk.write(SECTOR as u64 + 30, &[0xFF; 8]);
    }
}

pub fn noise(len: usize, mut seed: u64) -> Vec<u8> {
    (0..len).map(|_| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed as u8 }).collect()
}

pub const BASE: u64 = 2048;

pub struct Sample {
    pub disk: Disk,
    pub video: Vec<u8>,
    pub photo: Vec<u8>,
}

pub fn sample_at(base: u64, disk_sectors: u64) -> Sample {
    sample_with(base, disk_sectors, 3 * 1024 * 1024 + 777)
}

pub fn sample_with(base: u64, disk_sectors: u64, video_len: usize) -> Sample {
    let mut fs = Fs::new(base, disk_sectors);
    let video = noise(video_len, 1);
    let photo = noise(50_001, 2);
    let mut dcim = fs.file("Photo Köln 🏔 – a rather long file name that spans several entries.jpg", &photo, true);
    for i in 0..700 {
        dcim.extend(entry(&format!("IMG_{i:05}.jpg"), 0x20, 0, true, 0, 0));
    }
    let mut root = label("MY SSD");
    root.extend(fs.dir("DCIM", dcim, 40 * CLUSTER, true));
    root.extend(fs.file("video.mp4", &video, false));
    root.extend(entry("deleted.txt", 0x20, 9, true, 5, 5).iter().enumerate()
        .map(|(i, &b)| if i % 32 == 0 { b & 0x7F } else { b }));
    root.extend(fs.file("empty.txt", b"", false));
    let old = fs.store(&noise(9000, 3), true);
    root.extend(entry("half.bin", 0x20, old, false, 5000, 9000));
    // Remains behind the end marker, as some systems leave them there.
    let mut unused = vec![0; 32];
    unused.extend(&remains()[..3000]);
    root.extend(fs.dir("Empty folder", unused, CLUSTER, false));
    fs.root(&root);
    Sample { disk: fs.disk, video, photo }
}

pub fn sample() -> Sample {
    let mut s = sample_at(BASE, 200_000);
    gpt(&mut s.disk, BASE, false);
    s
}

pub fn open(disk: &Disk) -> Result<(Session<FakeUsb>, Arc<Mutex<Log>>), Error> {
    open_shared(&Arc::new(disk.clone()))
}

pub fn open_shared(disk: &Arc<Disk>) -> Result<(Session<FakeUsb>, Arc<Mutex<Log>>), Error> {
    let (usb, log) = FakeUsb::new(disk);
    Session::open(usb, 64 << 10).map(|s| (s, log))
}

pub fn read_all(s: &Session<FakeUsb>, path: &str, step: usize) -> Vec<u8> {
    let f = s.volume.open_file(path).unwrap();
    let mut out = vec![];
    let mut buf = vec![0xEE; step];
    loop {
        let n = f.read_at(out.len() as u64, &mut buf).unwrap();
        if n == 0 {
            return out;
        }
        out.extend(&buf[..n]);
    }
}

pub const PHOTO: &str = "DCIM/Photo Köln 🏔 – a rather long file name that spans several entries.jpg";
