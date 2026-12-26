//! Compares the result with `fsck.exfat`. Needs a Linux or Android system and
//! an image made by `mkfs.exfat`:
//! `SSD_IMAGE=x.img SSD_FSCK=/path/fsck.exfat fsck --ignored --nocapture`

#![cfg(unix)]

use ssdcore::block::{BlockDev, Region};
use ssdcore::exfat::Volume;
use ssdcore::Result;
use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::process::Command;
use std::sync::{Arc, Mutex};

const BLOCK: u64 = 512;

enum Op {
    Write(u64, Vec<u8>),
    Flush,
}

struct Image {
    file: File,
    blocks: u64,
    ops: Mutex<Vec<Op>>,
}

impl BlockDev for Image {
    fn block_size(&self) -> u32 {
        BLOCK as u32
    }
    fn block_count(&self) -> u64 {
        self.blocks
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<()> {
        self.file.read_exact_at(buf, lba * BLOCK).unwrap();
        Ok(())
    }
    fn write_blocks(&self, lba: u64, data: &[u8]) -> Result<()> {
        self.file.write_all_at(data, lba * BLOCK).unwrap();
        self.ops.lock().unwrap().push(Op::Write(lba * BLOCK, data.to_vec()));
        Ok(())
    }
    fn flush(&self) -> Result<()> {
        self.ops.lock().unwrap().push(Op::Flush);
        Ok(())
    }
    fn allow_writing(&self, _: bool) {}
}

fn random(seed: &mut u64, n: u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed % n
}

/// Creates folders and files, some of them at the same time.
fn work(v: &Arc<Volume>, round: u64, steps: u64) {
    let mut seed = round + 1000;
    let mut dirs = vec![String::new()];
    for i in 0..steps {
        let dir = dirs[random(&mut seed, dirs.len() as u64) as usize].clone();
        let name = format!("{round}-{i} {}", "Größe 🏔".repeat(random(&mut seed, 25) as usize));
        let name = v.create(&dir, name.trim_end(), i % 3 == 0).unwrap();
        let path = format!("{dir}/{name}");
        if i % 3 == 0 {
            dirs.push(path);
            continue;
        }
        let f = v.open_new(&path).unwrap();
        for part in 0..random(&mut seed, 4) {
            let data = vec![i as u8; random(&mut seed, 90_000) as usize];
            f.write_at(f.size(), &data).unwrap();
            if part == 1 {
                v.create("", &format!("between {round}-{i}"), true).unwrap();
            }
            f.sync().unwrap();
        }
    }
}

fn fsck(image: &str) -> Vec<(i32, String)> {
    let tools = std::env::var("SSD_FSCK").unwrap();
    tools.split(',').map(|t| {
        let o = Command::new(t).args(["-n", image]).output().unwrap();
        let text = String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).into_owned();
        (o.status.code().unwrap_or(-1), text)
    }).collect()
}

#[test]
#[ignore = "needs fsck.exfat"]
fn agrees_with_fsck() {
    let path = std::env::var("SSD_IMAGE").unwrap();
    let share: u64 = std::env::var("SSD_SHARE").map_or(1, |s| s.parse().unwrap());
    let file = File::options().read(true).write(true).open(&path).unwrap();
    let blocks = file.metadata().unwrap().len() / BLOCK;
    let dev = Arc::new(Image { file, blocks, ops: Mutex::default() });
    let open = || Arc::new(Volume::open(Region::new(dev.clone(), 0, blocks).unwrap()).unwrap());
    assert!(fsck(&path).iter().all(|r| r.0 == 0), "image is not clean");

    for round in 0..3 {
        let v = open();
        let start = std::time::Instant::now();
        assert_eq!(v.enable_writing().unwrap(), 0);
        println!("round {round}: checked {} folders in {:?}", v.checked_folders(), start.elapsed());
        work(&v, round, 120);
        v.finish().unwrap();
        for (code, text) in fsck(&path) {
            println!("  exit {code}: {}", text.trim().replace('\n', " | "));
            assert_eq!(code, 0);
        }
    }
    if share == 0 {
        return;
    }

    // Pull the plug at many points and look at each result.
    let mut safe = std::fs::read(&path).unwrap();
    dev.ops.lock().unwrap().clear();
    let v = open();
    v.enable_writing().unwrap();
    work(&v, 9, 60);
    v.finish().unwrap();
    dev.file.write_all_at(&safe, 0).unwrap();
    let ops = std::mem::take(&mut *dev.ops.lock().unwrap());
    let (mut waiting, mut seen, mut seed) = (Vec::<(u64, &[u8])>::new(), BTreeMap::<String, u32>::new(), 5);
    for (step, op) in ops.iter().enumerate() {
        match op {
            Op::Write(at, d) => waiting.push((*at, d)),
            Op::Flush => for (at, d) in waiting.drain(..) {
                dev.file.write_all_at(d, at).unwrap();
                safe[at as usize..at as usize + d.len()].copy_from_slice(d);
            },
        }
        if !(step as u64).is_multiple_of(share) {
            continue;
        }
        let kept: Vec<_> = waiting.iter().filter(|_| random(&mut seed, 3) > 0).collect();
        kept.iter().for_each(|(at, d)| dev.file.write_all_at(d, *at).unwrap());
        for (code, text) in fsck(&path) {
            let text: String = text.chars().filter(|c| !c.is_ascii_digit()).collect();
            let lines: Vec<_> = text.lines().filter(|l| !l.contains("exfatprogs")).collect();
            *seen.entry(format!("exit {code}: {}", lines.join(" | "))).or_default() += 1;
        }
        for (at, d) in kept {
            dev.file.write_all_at(&safe[*at as usize..*at as usize + d.len()], *at).unwrap();
        }
    }
    println!("{} steps", ops.len());
    seen.iter().for_each(|(k, n)| println!("{n:5} x {k}"));
}
