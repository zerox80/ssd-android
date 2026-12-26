//! Reading: tests against a simulated USB drive.

mod common;

use common::*;
use ssdcore::scsi::PipeError;
use ssdcore::session::Session;
use ssdcore::Error;
use std::sync::Arc;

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
