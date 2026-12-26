//! Writing: tests against a simulated USB drive, including pulled plugs.

mod common;

use common::*;
use ssdcore::scsi::PipeError;
use ssdcore::session::Session;
use ssdcore::Error;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Path to content; folders have none.
type Tree = BTreeMap<String, Option<Vec<u8>>>;

fn tree_of(s: &Session<FakeUsb>) -> Tree {
    let mut out = Tree::new();
    let mut todo = vec![String::new()];
    while let Some(p) = todo.pop() {
        let dir = s.volume.list(&p).unwrap_or_else(|e| panic!("{p}: {e}"));
        assert_eq!(dir.damaged, 0, "damaged entries in '{p}'");
        for e in &dir.entries {
            let path = if p.is_empty() { e.name.clone() } else { format!("{p}/{}", e.name) };
            if e.is_dir {
                todo.push(path.clone());
            }
            let content = (!e.is_dir).then(|| read_all(s, &path, (e.size as usize + 1).min(1 << 20)));
            assert!(out.insert(path, content).is_none(), "duplicate name");
        }
    }
    out
}

fn put(s: &Session<FakeUsb>, dir: &str, name: &str, data: &[u8], step: usize) -> Result<(), Error> {
    let name = s.volume.create(dir, name, false)?;
    let f = s.volume.open_new(&format!("{dir}/{name}"))?;
    for (i, part) in data.chunks(step).enumerate() {
        f.write_at((i * step) as u64, part)?;
    }
    f.sync()
}

fn writable(disk: &Disk) -> (Session<FakeUsb>, Arc<Mutex<Log>>) {
    let (s, log) = open(disk).unwrap();
    s.volume.enable_writing().unwrap();
    (s, log)
}

/// Everything the drive did must be inside the exFAT partition.
fn result(disk: &Disk, log: &Arc<Mutex<Log>>) -> Disk {
    let log = log.lock().unwrap();
    for op in &log.history {
        if let Op::Write(lba, data) = op {
            assert!(*lba >= BASE && lba + (data.len() / SECTOR) as u64 <= BASE + VOLUME_SECTORS, "write to {lba}");
        }
    }
    log.apply(disk)
}

fn clean_sample() -> Disk {
    let mut d = sample().disk;
    d.write(BASE * 512 + 106, &[0, 0]);
    d
}

#[test]
fn new_files_and_folders_survive_reopening() {
    let disk = sample().disk;
    let (s, log) = writable(&disk);
    let mut want = tree_of(&s);
    let free = s.volume.free_space().unwrap();
    s.volume.create("", "Tresor", true).unwrap();
    s.volume.create("Tresor", "Ünter/ordner?", true).unwrap();
    want.insert("Tresor".into(), None);
    want.insert("Tresor/Ünter_ordner_".into(), None);
    let mut used = 2;
    for (i, len) in [0, 1, 511, 512, 4096, 4097, 100_000, 3_000_001].into_iter().enumerate() {
        for dir in ["", "Tresor/Ünter_ordner_", "DCIM", "Empty folder"] {
            let data = noise(len, 50 + i as u64);
            put(&s, dir, &format!("neu {i} 🏔.bin"), &data, 131_072 - i * 1000).unwrap();
            want.insert(format!("{dir}/neu {i} 🏔.bin").trim_start_matches('/').into(), Some(data));
            used += len.div_ceil(CLUSTER) as u64;
        }
    }
    assert!(tree_of(&s) == want, "same session");
    assert_eq!(s.volume.free_space().unwrap(), free - used * CLUSTER as u64);
    s.volume.finish().unwrap();
    assert!(!s.volume.is_writable());
    assert!(matches!(s.volume.create("", "x", true), Err(Error::Refused(_))));

    let after = result(&disk, &log);
    let (s, _) = open(&after).unwrap();
    assert!(s.volume.is_dirty(), "a mark set by others stays");
    assert_eq!(s.volume.enable_writing().unwrap(), 0, "lost clusters");
    assert_eq!(s.volume.free_space().unwrap(), free - used * CLUSTER as u64);
    assert!(tree_of(&s) == want, "after reopening");
    // The boot region was marked already, so nobody touched it.
    assert!((0..24).all(|i| after.read(BASE + i) == disk.read(BASE + i)));
}

#[test]
fn marks_a_clean_drive_only_while_it_is_changed() {
    let disk = clean_sample();
    let dirty = |log: &Arc<Mutex<Log>>| open(&log.lock().unwrap().apply(&disk)).unwrap().0.volume.is_dirty();
    let (s, log) = writable(&disk);
    assert!(log.lock().unwrap().history.is_empty(), "checking alone changes nothing");
    s.volume.finish().unwrap();
    assert!(log.lock().unwrap().history.is_empty(), "nothing to save");
    for round in 0..2 {
        s.volume.enable_writing().unwrap();
        assert!(!dirty(&log));
        s.volume.create("", &format!("a{round}"), true).unwrap();
        assert!(dirty(&log));
        s.volume.finish().unwrap();
        assert!(!dirty(&log));
    }
}

#[test]
fn existing_things_cannot_be_changed() {
    let disk = sample().disk;
    let (s, log) = writable(&disk);
    let v = &s.volume;
    for name in ["dcim", "DCIM", "VIDEO.mp4", "Empty Folder"] {
        assert!(matches!(v.create("", name, false), Err(Error::Exists(_))), "{name}");
    }
    let photo = PHOTO.trim_start_matches("DCIM/").to_uppercase();
    assert!(matches!(v.create("DCIM", &photo, true), Err(Error::Exists(_))));
    for path in ["video.mp4", "half.bin", "DCIM", ""] {
        assert!(matches!(v.open_new(path), Err(Error::Refused(_))), "{path}");
    }
    for name in ["", ".", "..", "dot.", "space ", &"x".repeat(256)] {
        assert!(matches!(v.create("", name, false), Err(Error::Refused(_))), "{name}");
    }
    assert!(matches!(v.create("missing", "x", false), Err(Error::NotFound(_))));
    assert!(matches!(v.create("video.mp4", "x", false), Err(Error::NotFound(_))));
    assert!(log.lock().unwrap().history.is_empty());

    v.create("", &"x".repeat(255), false).unwrap();
    // A file is written by one program at a time and only once.
    v.create("", "one.txt", false).unwrap();
    let f = v.open_new("one.txt").unwrap();
    assert!(matches!(v.open_new("one.txt"), Err(Error::Refused(_))));
    f.write_at(0, b"hello").unwrap();
    assert_eq!(v.stat("one.txt").unwrap().size, 5);
    assert_eq!(v.list("").unwrap().entries.iter().find(|e| e.name == "one.txt").unwrap().size, 5);
    assert_eq!(read_all(&s, "one.txt", 100), b"hello", "reading saves first");
    drop(f);
    assert!(matches!(v.open_new("one.txt"), Err(Error::Refused(_))));
}

#[test]
fn nothing_is_written_without_permission() {
    let (s, log) = open(&sample().disk).unwrap();
    assert!(matches!(s.volume.create("", "x", true), Err(Error::Refused(_))));
    assert!(matches!(s.volume.open_new("empty.txt"), Err(Error::Refused(_))));
    s.volume.finish().unwrap();
    use ssdcore::block::BlockDev;
    let (usb, log2) = FakeUsb::new(&Arc::new(sample().disk));
    let disk = ssdcore::scsi::UsbDisk::open(usb, 4096).unwrap();
    assert!(matches!(disk.write_blocks(0, &[0; 512]), Err(Error::Refused(_))));
    for log in [log, log2] {
        assert!(log.lock().unwrap().opcodes.iter().all(|o| ![0x2A, 0x8A, 0x35].contains(o)));
    }
}

#[test]
fn write_protected_drive() {
    let disk = sample().disk;
    let (mut usb, log) = FakeUsb::new(&Arc::new(disk));
    usb.protected = true;
    let s = Session::open(usb, 64 << 10).unwrap();
    s.volume.enable_writing().unwrap();
    assert_eq!(s.volume.create("", "x", true).unwrap_err().to_string(), "The drive is write-protected");
    assert!(matches!(s.volume.create("", "x", true), Err(Error::Refused(_))), "stays off");
    assert_eq!(s.volume.list("").unwrap().entries.len(), 5, "reading still works");
    assert!(log.lock().unwrap().history.iter().all(|o| !matches!(o, Op::Write(..))));
}

#[test]
fn folders_grow() {
    let disk = sample().disk;
    let (s, log) = writable(&disk);
    let mut want = tree_of(&s);
    s.volume.create("", "many", true).unwrap();
    want.insert("many".into(), None);
    // Files in between make the folders fragmented.
    for i in 0..400 {
        for dir in ["", "many", "Empty folder"] {
            let name = format!("{i:03}{}", " n".repeat(i % 20));
            let data = if i % 7 == 0 { noise(5000, 9 + i as u64) } else { vec![] };
            if i % 3 == 0 {
                s.volume.create(dir, &name, true).unwrap();
            } else {
                put(&s, dir, &name, &data, 4096).unwrap();
            }
            let path = format!("{dir}/{name}");
            want.insert(path.trim_start_matches('/').into(), (i % 3 != 0).then_some(data));
        }
    }
    s.volume.finish().unwrap();
    let (s, _) = open(&result(&disk, &log)).unwrap();
    assert_eq!(s.volume.enable_writing().unwrap(), 0);
    assert!(tree_of(&s) == want);
}

#[test]
fn full_drive() {
    let disk = sample().disk;
    let (s, log) = writable(&disk);
    let mut want = tree_of(&s);
    // The free space of the sample has many gaps of one cluster.
    let free = s.volume.free_space().unwrap() as usize;
    let first = noise(free - 10 * CLUSTER, 4);
    put(&s, "", "big", &first, 100_000).unwrap();
    want.insert("big".into(), Some(first));

    let name = s.volume.create("", "too big", false).unwrap();
    let f = s.volume.open_new(&name).unwrap();
    f.write_at(0, &noise(9 * CLUSTER, 5)).unwrap();
    assert!(matches!(f.write_at(9 * CLUSTER as u64, &[1; CLUSTER + 1]), Err(Error::Full)));
    f.write_at(9 * CLUSTER as u64, &[1; CLUSTER]).unwrap();
    assert!(matches!(s.volume.create("", "folder", true), Err(Error::Full)));
    assert_eq!(s.volume.free_space(), Some(0));
    f.sync().unwrap();
    let mut data = noise(9 * CLUSTER, 5);
    data.extend([1; CLUSTER]);
    want.insert("too big".into(), Some(data));
    s.volume.finish().unwrap();
    drop(f);
    let (s, _) = open(&result(&disk, &log)).unwrap();
    assert_eq!(s.volume.enable_writing().unwrap(), 0);
    assert!(tree_of(&s) == want);
}

#[test]
fn unsaved_files_take_no_space() {
    let disk = sample().disk;
    let (s, log) = writable(&disk);
    let free = s.volume.free_space();
    s.volume.create("", "a", false).unwrap();
    let f = s.volume.open_new("a").unwrap();
    f.write_at(0, &[7; 3 << 20]).unwrap();
    assert!(s.volume.free_space() < free);
    // Its neighbour in the bitmap is saved.
    put(&s, "", "b", &[8; 9999], 9999).unwrap();
    drop(f);
    put(&s, "", "c", &[9; 9999], 9999).unwrap();
    s.volume.finish().unwrap();
    let (s, _) = open(&result(&disk, &log)).unwrap();
    assert_eq!(s.volume.enable_writing().unwrap(), 0, "lost clusters");
    assert!(s.volume.stat("a").unwrap().size == 0 && read_all(&s, "b", 99) == [8; 9999]);
}

#[test]
fn damaged_file_systems_stay_read_only() {
    let at = |cluster: u64| (BASE + 256) * 512 + (cluster - 2) * CLUSTER as u64;
    let refused = |what: &str, change: &dyn Fn(&mut Disk)| {
        let mut d = sample().disk;
        change(&mut d);
        let (s, log) = open(&d).unwrap();
        assert!(s.volume.enable_writing().is_err(), "{what}");
        assert!(matches!(s.volume.create("", "x", true), Err(Error::Refused(_))), "{what}");
        assert!(log.lock().unwrap().history.is_empty(), "{what}");
    };
    refused("used cluster marked free", &|d| d.write(at(2) + 5, &[0]));
    refused("up-case table changed", &|d| d.write(at(3) + 200, &[1]));
    refused("bitmap missing", &|d| d.write(at(4), &[1]));
    refused("defects reported", &|d| d.write(BASE * 512 + 106, &[4]));
    refused("damaged entry", &|d| d.write(at(4) + 64 + 32 + 70, &[1]));
    refused("unknown critical entry", &|d| d.write(at(4) + 64, &[0x87]));
    refused("boot region from the backup", &|d| d.write(BASE * 512 + 300, &[1]));
    refused("two files share space", &|d| {
        let root = d.sectors[&(at(4) / 512)].clone();
        // Add an entry that points to the first cluster of the first file.
        let set = entry("twin", 0x20, 5, true, 10, 10);
        assert_eq!(root[64], 0x83);
        let end = (0..128).find(|i| d.read(at(4) / 512 + i / 16)[(i % 16 * 32) as usize] == 0).unwrap();
        d.write(at(4) + end * 32, &set);
    });
}

/// One drive life: folders grow, files are fragmented, two are open at once.
/// `states[n]` is what has been promised at `Op::Mark(n)`.
fn busy_session(disk: &Disk) -> (Vec<Tree>, Log) {
    let (s, log) = writable(disk);
    let mut now = tree_of(&s);
    let mut states = vec![now.clone()];
    let mut promise = |now: &Tree| {
        log.lock().unwrap().history.push(Op::Mark(states.len()));
        states.push(now.clone());
    };
    let mut seed = 77u64;
    let mut rnd = |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % n };
    let mut dirs = vec!["".to_string(), "DCIM".into(), "Empty folder".into()];
    for i in 0..60 {
        let dir = dirs[rnd(dirs.len() as u64) as usize].clone();
        let name = format!("{i} {}", "ä".repeat(rnd(120) as usize));
        let path = format!("{dir}/{name}").trim_start_matches('/').to_string();
        let is_dir = rnd(4) == 0;
        s.volume.create(&dir, &name, is_dir).unwrap();
        now.insert(path.clone(), (!is_dir).then(Vec::new));
        promise(&now);
        if is_dir {
            dirs.push(path);
            continue;
        }
        let f = s.volume.open_new(&path).unwrap();
        for _ in 0..rnd(3) {
            let old = now[&path].clone().unwrap();
            let more = noise(rnd(60_000) as usize, i + 5);
            f.write_at(old.len() as u64, &more).unwrap();
            if rnd(3) == 0 {
                // Something else in the middle of it
                let other = format!("between {i} {}", more.len());
                if now.contains_key(&other) { continue; }
                s.volume.create("", &other, true).unwrap();
                now.insert(other, None);
                promise(&now);
            }
            f.sync().unwrap();
            now.insert(path.clone(), Some([old, more].concat()));
            promise(&now);
        }
    }
    s.volume.finish().unwrap();
    promise(&now);
    drop(s);
    let log = Arc::into_inner(log).unwrap().into_inner().unwrap();
    (states, log)
}

/// Pulls the plug after every command. Each of `parts` checks its share.
fn pull_the_plug(clean: bool, part: usize, parts: usize) {
        let mut disk = sample_with(BASE, 200_000, 100_777).disk;
        gpt(&mut disk, BASE, false);
        if clean {
            disk.write(BASE * 512 + 106, &[0, 0]);
        }
        let (states, log) = busy_session(&disk);
        assert!(tree_of(&open(&log.apply(&disk)).unwrap().0) == states[states.len() - 1]);
        let mut seed = 4711 + part as u64;
        let mut rnd = |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % n };
        // `safe`: everything up to the last barrier. `waiting`: written after it.
        let mut safe = disk.clone();
        let mut waiting: Vec<(u64, Vec<u8>)> = vec![];
        let mut promised = 0;
        let mut checked = 0;
        for (step, op) in log.history.iter().enumerate() {
            match op {
                Op::Write(lba, data) => {
                    // The drive stores whole pages of 4096 bytes.
                    let mut at = 0;
                    while at < data.len() {
                        let n = ((8 - (lba + at as u64 / 512) % 8) as usize * 512).min(data.len() - at);
                        waiting.push((lba + at as u64 / 512, data[at..at + n].to_vec()));
                        at += n;
                    }
                }
                Op::Flush => waiting.drain(..).for_each(|(lba, d)| safe.write_sectors(lba, &d)),
                Op::Mark(n) => {
                    assert!(waiting.is_empty(), "promised before it was safe");
                    promised = *n;
                    continue;
                }
            }
            for variant in 0..if step % parts == part { 6 } else { 0 } {
                let mut crashed = safe.clone();
                for (i, (lba, d)) in waiting.iter().enumerate() {
                    let keep = match variant {
                        0 => true,
                        1 => i + 1 == waiting.len(), // only the newest
                        _ => rnd(2) == 0,
                    };
                    if keep {
                        crashed.write_sectors(*lba, d);
                    }
                }
                let (s, _) = open_shared(&Arc::new(crashed)).unwrap();
                let got = tree_of(&s);
                let (old, new) = (&states[promised], states.get(promised + 1).unwrap_or(&states[promised]));
                assert!(old.keys().all(|p| got.contains_key(p)), "something is missing");
                for (p, c) in &got {
                    assert!(old.get(p) == Some(c) || new.get(p) == Some(c), "wrong content: {p}");
                }
                s.volume.enable_writing().unwrap_or_else(|e| panic!("not writable afterwards: {e}"));
                checked += 1;
                if waiting.is_empty() { break; }
            }
        }
        assert!(checked * parts > 1000, "only {checked} states");
}

#[test]
fn pulling_the_plug_never_harms_anything() {
    std::thread::scope(|t| {
        for part in 0..8 {
            t.spawn(move || pull_the_plug(part % 2 == 0, part / 2, 4));
        }
    });
}

#[test]
fn survives_usb_errors_while_writing() {
    let disk = Arc::new(sample().disk);
    let data = noise(300_000, 6);
    let run = |prepare: &dyn Fn(&mut FakeUsb)| {
        let (mut usb, log) = FakeUsb::new(&disk);
        prepare(&mut usb);
        let s = Session::open(usb, 64 << 10).unwrap();
        let r = s.volume.enable_writing()
            .and_then(|_| s.volume.create("", "new", true))
            .and_then(|_| put(&s, "new", "file", &data, 70_000))
            .and_then(|_| s.volume.finish());
        (r, log)
    };
    for at in 1..=16 {
        for e in [PipeError::Stall, PipeError::Timeout, PipeError::Os(71)] {
            for sending in [true, false] {
                let (r, log) = run(&|usb| {
                    let list = if sending { &mut usb.fail_send_at } else { &mut usb.fail_at };
                    list.insert(if sending { at } else { at + 60 }, e);
                });
                r.unwrap_or_else(|x| panic!("{at} {e:?}: {x}"));
                let (s, _) = open(&result(&disk, &log)).unwrap();
                assert!(read_all(&s, "new/file", 1 << 20) == data, "{at} {e:?}");
                assert_eq!(s.volume.enable_writing().unwrap(), 0);
            }
        }
        let (r, log) = run(&|usb| { usb.fail_send_at.insert(at, PipeError::Gone); });
        if r.is_ok() {
            assert!(at > 8, "{at}");
            continue;
        }
        let (s, _) = open(&result(&disk, &log)).unwrap();
        s.volume.enable_writing().unwrap();
    }
}

#[test]
fn random_writes_match_a_model() {
    let mut seed = 31u64;
    let mut rnd = |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % n };
    for round in 0..12 {
        let disk = sample().disk;
        let (s, log) = writable(&disk);
        let mut want = tree_of(&s);
        let mut files = vec![];
        for i in 0..4 {
            let name = s.volume.create("Empty folder", &format!("f{i}"), false).unwrap();
            files.push((s.volume.open_new(&format!("Empty folder/{name}")).unwrap(), Vec::<u8>::new()));
        }
        for _ in 0..150 {
            let (f, model) = &mut files[rnd(4) as usize];
            match rnd(10) {
                0 => f.sync().unwrap(),
                1 | 2 => {
                    let off = rnd(model.len() as u64 + 100) as usize;
                    let mut buf = vec![0; rnd(200_000) as usize];
                    let n = f.read_at(off as u64, &mut buf).unwrap();
                    assert!(buf[..n] == *model.get(off..(off + buf.len()).min(model.len())).unwrap_or(&[]));
                }
                kind => {
                    let len = if rnd(8) == 0 { 1_500_000 } else { rnd(90_000) as usize };
                    let off = match kind {
                        3 => rnd(model.len() as u64 + 50_000) as usize,
                        4 => rnd(model.len() as u64 + 1) as usize,
                        _ => model.len(),
                    };
                    let data = noise(len.max(1), 1 + rnd(1 << 30));
                    match f.write_at(off as u64, &data) {
                        Err(Error::Full) => continue,
                        r => r.unwrap(),
                    }
                    model.resize(model.len().max(off + data.len()), 0);
                    model[off..off + data.len()].copy_from_slice(&data);
                    assert_eq!(f.size(), model.len() as u64);
                }
            }
        }
        for (i, (f, model)) in files.into_iter().enumerate() {
            f.sync().unwrap();
            want.insert(format!("Empty folder/f{i}"), Some(model));
        }
        s.volume.finish().unwrap();
        let (s, _) = open(&result(&disk, &log)).unwrap();
        assert_eq!(s.volume.enable_writing().unwrap(), 0);
        assert!(tree_of(&s) == want, "round {round}");
    }
}

#[test]
fn many_threads() {
    let disk = sample().disk;
    let (s, log) = writable(&disk);
    let mut want = tree_of(&s);
    std::thread::scope(|t| {
        for n in 0..6u64 {
            let s = &s;
            t.spawn(move || for i in 0..15u64 {
                put(s, "Empty folder", &format!("{n}-{i}"), &noise(20_000, 1 + n * 100 + i), 7000).unwrap();
                s.volume.list("Empty folder").unwrap();
                assert!(read_all(s, &format!("Empty folder/{n}-{i}"), 9999) == noise(20_000, 1 + n * 100 + i));
            });
        }
    });
    for n in 0..6u64 {
        for i in 0..15u64 {
            want.insert(format!("Empty folder/{n}-{i}"), Some(noise(20_000, 1 + n * 100 + i)));
        }
    }
    s.volume.finish().unwrap();
    let (s, _) = open(&result(&disk, &log)).unwrap();
    assert_eq!(s.volume.enable_writing().unwrap(), 0);
    assert!(tree_of(&s) == want);
}

#[test]
fn corrupt_data_never_crashes_the_check() {
    let d = sample();
    let mut seed = 0xBAD_5EEDu64;
    let mut rnd = |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % n };
    let hot = [(BASE + 12, 12u64), (BASE + 128, 100), (BASE + 256, 24), (BASE + 280, 400)];
    let mut writable = 0;
    for _ in 0..400 {
        let mut disk = d.disk.clone();
        for _ in 0..1 + rnd(3) {
            let (at, n) = hot[rnd(4) as usize];
            disk.write(at * 512 + rnd(n * 512), &[rnd(256) as u8]);
        }
        let Ok((s, log)) = open(&disk) else { continue };
        if s.volume.enable_writing().is_ok() {
            writable += 1;
            let _ = put(&s, "DCIM", "new", &[1; 9000], 9000);
            let _ = s.volume.finish();
        }
        result(&disk, &log);
    }
    assert!(writable > 20, "only {writable}");
}

#[test]
fn entries_do_not_cross_pages() {
    let disk = sample().disk;
    let (s, log) = writable(&disk);
    let mut names: Vec<String> = (0..41).map(|i| i.to_string()).collect();
    names.push("sixteen letters!".into()); // 41 * 3 + 4 entries: one is left in the page
    names.push("last".into());
    s.volume.create("", "new", true).unwrap();
    for n in &names[..42] {
        s.volume.create("new", n, false).unwrap();
    }
    log.lock().unwrap().history.clear();
    put(&s, "new", "last", &[5; 10], 10).unwrap();
    let small = |op: &Op| match op {
        Op::Write(lba, d) if d.len() <= 1024 => lba / 8 != (lba + d.len() as u64 / 512 - 1) / 8,
        _ => false,
    };
    assert!(!log.lock().unwrap().history.iter().any(small));
    let got: Vec<_> = s.volume.list("new").unwrap().entries.iter().map(|e| e.name.clone()).collect();
    assert_eq!(got, names);
}
