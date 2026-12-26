//! Tests against a simulated USB drive with a hand-built exFAT volume.

use ssdcore::partition::crc32;
use ssdcore::scsi::{Pipe, PipeError};
use ssdcore::session::Session;
use ssdcore::Error;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

const SECTOR: usize = 512;
const CLUSTER: usize = 4096;
const CLUSTERS: u32 = 6000;
const HEAP_SECTOR: u32 = 256;
const FAT_SECTOR: u32 = 128;
const VOLUME_SECTORS: u64 = HEAP_SECTOR as u64 + CLUSTERS as u64 * 8;

// ---------- Drive ----------

#[derive(Clone, Default)]
struct Disk {
    count: u64,
    sectors: HashMap<u64, Vec<u8>>,
}

impl Disk {
    fn write(&mut self, byte: u64, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            let at = byte + i as u64;
            let s = self.sectors.entry(at / SECTOR as u64).or_insert_with(|| vec![0; SECTOR]);
            s[(at % SECTOR as u64) as usize] = b;
        }
    }
    fn read(&self, lba: u64) -> Vec<u8> {
        self.sectors.get(&lba).cloned().unwrap_or_else(|| vec![0; SECTOR])
    }
}

#[derive(Default)]
struct Log {
    opcodes: Vec<u8>,
    blocks: u64,
}

struct FakeUsb {
    disk: Arc<Disk>,
    log: Arc<Mutex<Log>>,
    queue: VecDeque<Result<Vec<u8>, PipeError>>,
    sense: Option<(u8, u8)>,
    receives: usize,
    fail_at: HashMap<usize, PipeError>,
    gone: bool,
}

impl FakeUsb {
    fn new(disk: &Arc<Disk>) -> (Self, Arc<Mutex<Log>>) {
        let log = Arc::new(Mutex::new(Log::default()));
        let usb = FakeUsb {
            disk: disk.clone(),
            log: log.clone(),
            queue: VecDeque::new(),
            sense: Some((0x06, 0x28)), // "Unit Attention" right after plugging in
            receives: 0,
            fail_at: HashMap::new(),
            gone: false,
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
        assert_eq!(cbw[12], 0x80, "data direction must be drive to host");
        let want = u32::from_le_bytes(cbw[8..12].try_into().unwrap()) as usize;
        let c = &cbw[15..];
        self.log.lock().unwrap().opcodes.push(c[0]);
        self.queue.clear();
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
                0x28 | 0x88 => {
                    let (lba, n) = if c[0] == 0x28 {
                        (u32::from_be_bytes(c[2..6].try_into().unwrap()).into(),
                         u16::from_be_bytes(c[7..9].try_into().unwrap()).into())
                    } else {
                        (u64::from_be_bytes(c[2..10].try_into().unwrap()),
                         u32::from_be_bytes(c[10..14].try_into().unwrap()))
                    };
                    assert!(lba + u64::from(n) <= self.disk.count);
                    self.log.lock().unwrap().blocks += u64::from(n);
                    (0..u64::from(n)).for_each(|i| data.extend(self.disk.read(lba + i)));
                }
                op => panic!("FORBIDDEN COMMAND {op:#04x}"),
            }
        }
        assert!(data.len() <= want);
        let mut csw = b"USBS".to_vec();
        csw.extend(&cbw[4..8]);
        csw.extend(((want - data.len()) as u32).to_le_bytes());
        csw.push(status);
        if want > 0 {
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
    fn clear_halt_in(&mut self) -> Result<(), PipeError> {
        Ok(())
    }
    fn reset_recovery(&mut self) -> Result<(), PipeError> {
        self.queue.clear();
        Ok(())
    }
}

// ---------- Building exFAT ----------

struct Fs {
    disk: Disk,
    base: u64,
    next: u32,
}

fn checksum32(data: &[u8], skip: &[usize]) -> u32 {
    data.iter().enumerate().filter(|(i, _)| !skip.contains(i))
        .fold(0u32, |s, (_, &b)| s.rotate_right(1).wrapping_add(b.into()))
}

impl Fs {
    fn new(base_lba: u64, disk_sectors: u64) -> Fs {
        let mut fs = Fs {
            disk: Disk { count: disk_sectors, ..Disk::default() },
            base: base_lba * SECTOR as u64,
            next: 5, // 2 = bitmap, 3 = up-case table, 4 = root directory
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
        }
        fs
    }
    fn link(&mut self, cluster: u32, to: u32) {
        let at = self.base + u64::from(FAT_SECTOR) * SECTOR as u64 + u64::from(cluster) * 4;
        self.disk.write(at, &to.to_le_bytes());
    }
    fn put(&mut self, cluster: u32, data: &[u8]) {
        let at = self.base + u64::from(HEAP_SECTOR) * SECTOR as u64 + u64::from(cluster - 2) * CLUSTER as u64;
        self.disk.write(at, data);
    }
    /// Stores data. `scattered`: clusters chained backwards, with gaps.
    fn store(&mut self, data: &[u8], scattered: bool) -> u32 {
        let n = data.len().div_ceil(CLUSTER) as u32;
        let at = self.next;
        self.next += if scattered { n * 2 } else { n };
        assert!(self.next < CLUSTERS);
        let cl = |i: u32| if scattered { at + (n - 1 - i) * 2 } else { at + i };
        for (i, part) in data.chunks(CLUSTER).enumerate() {
            let i = i as u32;
            self.put(cl(i), part);
            // The FAT is not valid for contiguous files, so put garbage there.
            self.link(cl(i), if !scattered { 0xDEAD } else if i + 1 == n { u32::MAX } else { cl(i + 1) });
        }
        cl(0)
    }
    fn file(&mut self, name: &str, data: &[u8], scattered: bool) -> Vec<u8> {
        let first = if data.is_empty() { 0 } else { self.store(data, scattered) };
        entry(name, 0x20, first, !scattered, data.len() as u64, data.len() as u64)
    }
    fn dir(&mut self, name: &str, mut entries: Vec<u8>, bytes: usize, scattered: bool) -> Vec<u8> {
        assert!(entries.len() <= bytes);
        entries.resize(bytes, 0);
        let first = self.store(&entries, scattered);
        entry(name, 0x10, first, !scattered, bytes as u64, bytes as u64)
    }
    fn root(&mut self, entries: &[u8]) {
        assert!(entries.len() <= CLUSTER);
        self.put(4, entries);
    }
}

fn entry(name: &str, attr: u16, first: u32, contiguous: bool, valid: u64, size: u64) -> Vec<u8> {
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

fn label(name: &str) -> Vec<u8> {
    let mut e = vec![0u8; 32];
    e[0] = 0x83;
    e[1] = name.encode_utf16().count() as u8;
    for (i, u) in name.encode_utf16().enumerate() {
        e[2 + i * 2..4 + i * 2].copy_from_slice(&u.to_le_bytes());
    }
    e
}

/// Writes a GPT with one LUKS partition and the exFAT partition.
fn gpt(disk: &mut Disk, exfat_lba: u64, break_primary: bool) {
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

fn noise(len: usize, mut seed: u64) -> Vec<u8> {
    (0..len).map(|_| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed as u8 }).collect()
}

const BASE: u64 = 2048;

struct Sample {
    disk: Disk,
    video: Vec<u8>,
    photo: Vec<u8>,
}

fn sample_at(base: u64, disk_sectors: u64) -> Sample {
    let mut fs = Fs::new(base, disk_sectors);
    let video = noise(3 * 1024 * 1024 + 777, 1);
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
    root.extend(fs.dir("Empty folder", vec![], CLUSTER, false));
    fs.root(&root);
    Sample { disk: fs.disk, video, photo }
}

fn sample() -> Sample {
    let mut s = sample_at(BASE, 200_000);
    gpt(&mut s.disk, BASE, false);
    s
}

fn open(disk: &Disk) -> Result<(Session<FakeUsb>, Arc<Mutex<Log>>), Error> {
    let (usb, log) = FakeUsb::new(&Arc::new(disk.clone()));
    Session::open(usb, 64 << 10).map(|s| (s, log))
}

fn read_all(s: &Session<FakeUsb>, path: &str, step: usize) -> Vec<u8> {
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

const PHOTO: &str = "DCIM/Photo Köln 🏔 – a rather long file name that spans several entries.jpg";

// ---------- Tests ----------

#[test]
fn finds_exfat_next_to_luks_and_lists_everything() {
    let (s, _) = open(&sample().disk).unwrap();
    assert_eq!(s.volume.label(), "MY SSD");
    assert_eq!(s.volume.size(), VOLUME_SECTORS * 512);
    assert!(s.volume.is_dirty());
    let root = s.volume.list("").unwrap();
    let names: Vec<_> = root.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["DCIM", "video.mp4", "empty.txt", "half.bin", "Empty folder"]);
    assert_eq!(root.damaged, 0);
    // 26.12.2026 16:40:13.010 UTC
    assert_eq!(root.entries[1].modified, 1_798_303_213_010);
    let dcim = s.volume.list("DCIM").unwrap();
    assert_eq!((dcim.entries.len(), dcim.damaged), (701, 0));
    assert_eq!(dcim.entries[700].name, "IMG_00699.jpg");
    assert!(s.volume.list("Empty folder").unwrap().entries.is_empty());
    assert!(matches!(s.volume.stat("DCIM/missing"), Err(Error::NotFound(_))));
    assert!(matches!(s.volume.stat("video.mp4/x"), Err(Error::NotFound(_))));
}

#[test]
fn file_contents_match_byte_for_byte() {
    let d = sample();
    let (s, _) = open(&d.disk).unwrap();
    for step in [1000, 4096, 131_072, 5 << 20] {
        assert!(read_all(&s, "video.mp4", step) == d.video, "video, step {step}");
        assert!(read_all(&s, PHOTO, step) == d.photo, "photo, step {step}");
    }
    assert!(read_all(&s, "empty.txt", 10).is_empty());
}

#[test]
fn random_access_like_seeking_in_a_video() {
    let d = sample();
    let (s, _) = open(&d.disk).unwrap();
    let f = s.volume.open_file("video.mp4").unwrap();
    let mut seed = 99u64;
    for _ in 0..400 {
        seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17;
        let off = (seed % (d.video.len() as u64 + 5000)) as usize;
        let mut buf = vec![0; (seed >> 40) as usize % 70_000];
        let n = f.read_at(off as u64, &mut buf).unwrap();
        let want = d.video.get(off..).unwrap_or(&[]);
        assert_eq!(n, want.len().min(buf.len()));
        assert!(buf[..n] == want[..n]);
        // continuing right after it hits the read-ahead buffer
        let m = f.read_at((off + n) as u64, &mut buf).unwrap();
        assert!(buf[..m] == d.video.get(off + n..off + n + m).unwrap_or(&[])[..]);
    }
}

#[test]
fn reads_zeros_past_valid_data_length() {
    let (s, _) = open(&sample().disk).unwrap();
    let got = read_all(&s, "half.bin", 700);
    assert_eq!(got.len(), 9000);
    assert!(got[..5000] == noise(9000, 3)[..5000]);
    assert!(got[5000..].iter().all(|&b| b == 0));
}

#[test]
fn does_not_read_unused_directory_tails() {
    // A directory with 16 MB allocated but only one entry.
    let mut fs = Fs::new(BASE, 200_000);
    let one = entry("a.txt", 0x20, 0, true, 0, 0);
    let big = fs.dir("big", one, 4000 * CLUSTER, false);
    fs.root(&big);
    gpt(&mut fs.disk, BASE, false);
    let (s, log) = open(&fs.disk).unwrap();
    let before = log.lock().unwrap().blocks;
    assert_eq!(s.volume.list("big").unwrap().entries.len(), 1);
    let bytes = (log.lock().unwrap().blocks - before) * 512;
    assert!(bytes <= 64 << 10, "read {bytes} bytes");
}

#[test]
fn sends_only_read_commands() {
    let d = sample();
    let (s, log) = open(&d.disk).unwrap();
    s.volume.list("DCIM").unwrap();
    read_all(&s, "video.mp4", 100_000);
    let mut ops = log.lock().unwrap().opcodes.clone();
    ops.sort();
    ops.dedup();
    assert_eq!(ops, [0x00, 0x03, 0x25, 0x28]);
}

#[test]
fn survives_usb_errors() {
    let d = sample();
    let disk = Arc::new(d.disk);
    for at in 1..60 {
        for e in [PipeError::Stall, PipeError::Timeout, PipeError::Os(71)] {
            let (mut usb, _) = FakeUsb::new(&disk);
            usb.fail_at.insert(at, e);
            let s = Session::open(usb, 64 << 10).unwrap_or_else(|x| panic!("{at} {e:?}: {x}"));
            assert!(read_all(&s, "video.mp4", 1 << 20) == d.video, "{at} {e:?}");
        }
    }
    for at in 1..10 {
        let (mut usb, _) = FakeUsb::new(&disk);
        usb.fail_at.insert(at, PipeError::Gone);
        let e = Session::open(usb, 64 << 10).err().unwrap();
        assert_eq!(e.to_string(), "The drive was unplugged", "{at}");
    }
}

#[test]
fn never_reads_after_close() {
    let (s, log) = open(&sample().disk).unwrap();
    let f = s.volume.open_file("video.mp4").unwrap();
    drop(s);
    let before = log.lock().unwrap().opcodes.len();
    assert!(f.read_at(0, &mut [0; 10]).is_err());
    assert_eq!(log.lock().unwrap().opcodes.len(), before);
}

#[test]
fn falls_back_to_backup_gpt_and_boot_region() {
    let mut s = sample_at(BASE, 200_000);
    gpt(&mut s.disk, BASE, true);
    assert!(open(&s.disk).is_ok(), "backup GPT");
    s.disk.write(BASE * 512 + 300, &[1, 2, 3]);
    assert!(open(&s.disk).is_ok(), "backup boot region");
    s.disk.write((BASE + 12) * 512 + 300, &[1, 2, 3]);
    assert!(open(&s.disk).is_err());
}

#[test]
fn mbr_no_table_and_beyond_2_tib() {
    let mut s = sample_at(BASE, 200_000);
    let mut mbr = [0u8; SECTOR];
    mbr[450] = 7;
    mbr[454..458].copy_from_slice(&(BASE as u32).to_le_bytes());
    mbr[458..462].copy_from_slice(&(VOLUME_SECTORS as u32).to_le_bytes());
    mbr[510..].copy_from_slice(&[0x55, 0xAA]);
    s.disk.write(0, &mbr);
    assert!(read_all(&open(&s.disk).unwrap().0, PHOTO, 9999) == s.photo);

    let s = sample_at(0, 200_000);
    assert!(read_all(&open(&s.disk).unwrap().0, PHOTO, 9999) == s.photo);

    let far = (1u64 << 32) - 3000;
    let mut s = sample_at(far, (1 << 32) + 200_000);
    gpt(&mut s.disk, far, false);
    let (session, log) = open(&s.disk).unwrap();
    assert!(read_all(&session, "video.mp4", 1 << 20) == s.video);
    assert!(log.lock().unwrap().opcodes.contains(&0x88));
}

#[test]
fn corrupt_data_never_crashes() {
    let d = sample();
    let mut seed = 0xBAD_5EEDu64;
    let mut rnd = |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % n };
    let hot = [(0u64, 64u64), (BASE, 24), (BASE + 128, 100), (BASE + 256, 400)];
    let mut opened = 0;
    for _ in 0..600 {
        let mut disk = d.disk.clone();
        for _ in 0..1 + rnd(12) {
            let (at, n) = hot[rnd(4) as usize];
            let pos = at * 512 + rnd(n * 512);
            disk.write(pos, &[rnd(256) as u8]);
        }
        let Ok((s, _)) = open(&disk) else { continue };
        opened += 1;
        let mut todo = vec![String::new()];
        let mut seen = 0;
        while let Some(p) = todo.pop() {
            let Ok(dir) = s.volume.list(&p) else { continue };
            for e in dir.entries.iter().take(20) {
                seen += 1;
                if seen > 100 { break; }
                let path = format!("{p}/{}", e.name);
                if e.is_dir {
                    todo.push(path);
                } else if let Ok(f) = s.volume.open_file(&path) {
                    let _ = f.read_at(rnd(f.size().max(1)), &mut [0; 3000]);
                }
            }
        }
    }
    assert!(opened > 100, "only {opened} opened");
}
