//! Creating files and folders on exFAT.
//!
//! Nothing that already exists is deleted, renamed or overwritten. New data only
//! goes to clusters that are free according to the allocation bitmap *and* that
//! no file uses according to a full check of the file system.
//!
//! Changes are ordered so that an interruption at any point leaves a valid file
//! system: first the data, then bitmap and FAT, and the directory entry that
//! makes it all visible last. The worst case is unused space marked as used.

use crate::exfat::{bad, set_checksum, Dir, Entry, Place, Run, Tree, Volume, END_OF_CHAIN, FAT_CHUNK, MAX_DIR_BYTES};
use crate::{le16, le32, le64, Error, Result};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

/// File data is collected and written in pieces of this size.
const CHUNK: usize = 1 << 20;
/// A new file starts at a free area of at least this many clusters, if any.
const ROOMY: u32 = 256;

const DIRTY: u16 = 2;
const MEDIA_FAILURE: u16 = 4;
const CLEAR_TO_ZERO: u16 = 8;
/// Type of an entry that is not in use, like a deleted file.
const UNUSED: u8 = 0x05;

pub(crate) struct Pending {
    pub size: u64,
    pub file: Weak<NewFile>,
}

/// `(first cluster, number of clusters)`
type Piece = (u32, u32);

pub(crate) struct Alloc {
    /// One bit per cluster, as on the drive.
    saved: Vec<u8>,
    /// The same including clusters of files that are not finished yet.
    taken: Vec<u8>,
    bitmap_runs: Vec<Run>,
    upcase: Vec<u16>,
    clusters: u32,
    free: u32,
    next: u32,
    /// `Some(true)`: this session set the dirty flag, so it may clear it.
    marked: Option<bool>,
}

fn bit(map: &[u8], i: u32) -> bool {
    map[(i / 8) as usize] >> (i % 8) & 1 != 0
}

fn set(map: &mut [u8], i: u32) {
    map[(i / 8) as usize] |= 1 << (i % 8);
}

impl Alloc {
    /// Length of the free area at `from`, at most `max`. Counts from 0.
    fn free_run(&self, from: u32, max: u32) -> u32 {
        let end = from.saturating_add(max).min(self.clusters);
        (from..end).take_while(|&i| !bit(&self.taken, i)).count() as u32
    }

    /// Start of a free area with at least `min` clusters, searching from `from` on.
    fn search(&self, from: u32, min: u32) -> Option<u32> {
        let scan = |mut i: u32, end: u32| {
            while i < end {
                if i.is_multiple_of(8) && self.taken[(i / 8) as usize] == 0xFF {
                    i += 8;
                    continue;
                }
                let n = self.free_run(i, min);
                if n >= min {
                    return Some(i);
                }
                i += n + 1;
            }
            None
        };
        scan(from, self.clusters).or_else(|| scan(0, from))
    }

    /// Reserves `count` clusters, starting with cluster `wish` if it is free.
    fn take(&mut self, count: u32, wish: Option<u32>) -> Result<Vec<Piece>> {
        if count > self.free {
            return Err(Error::Full);
        }
        let mut pieces = Vec::new();
        let mut left = count;
        let mut at = wish.map(|c| c - 2).filter(|&i| i < self.clusters && !bit(&self.taken, i));
        while left > 0 {
            let start = match at.take() {
                Some(i) => i,
                None => self.search(self.next, ROOMY.max(left)).or_else(|| self.search(self.next, 1)).ok_or(Error::Full)?,
            };
            let n = self.free_run(start, left);
            (start..start + n).for_each(|i| set(&mut self.taken, i));
            self.free -= n;
            self.next = if start + n < self.clusters { start + n } else { 0 };
            left -= n;
            pieces.push((start + 2, n));
        }
        Ok(pieces)
    }

    /// Returns clusters that never became part of a file on the drive.
    fn give_back(&mut self, pieces: &[Piece]) {
        for i in pieces.iter().flat_map(|&(c, n)| c - 2..c - 2 + n).filter(|&i| !bit(&self.saved, i)) {
            self.taken[(i / 8) as usize] &= !(1 << (i % 8));
            self.free += 1;
        }
    }

    fn upcased(&self, name: &str) -> Vec<u16> {
        name.encode_utf16().map(|u| self.upcase[usize::from(u)]).collect()
    }
}

/// Replaces characters that exFAT forbids, like Android itself does.
fn clean_name(name: &str) -> Result<String> {
    let name: String = name
        .chars()
        .map(|c| if c < ' ' || "\"*/:<>?\\|\u{7F}".contains(c) { '_' } else { c })
        .collect();
    let units = name.encode_utf16().count();
    // Windows cannot open names that end with a dot or a space.
    if units == 0 || units > 255 || name.ends_with(['.', ' ']) {
        return Err(Error::Refused("This name is not allowed on the drive".into()));
    }
    Ok(name)
}

/// Time stamp in UTC: date and time, 10 ms steps, UTC offset.
fn now() -> (u32, u8, u8) {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let (days, secs) = ((t.as_secs() / 86_400) as i64, (t.as_secs() % 86_400) as u32);
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    let years = (year - 1980).clamp(0, 127) as u32;
    let stamp = years << 25 | month << 21 | day << 16 | secs / 3600 << 11 | secs / 60 % 60 << 5 | secs % 60 / 2;
    (stamp, (secs % 2 * 100 + t.subsec_millis() / 10) as u8, 0x80)
}

/// A complete entry set: file, stream extension and name entries.
fn entry_set(name: &str, upcased: &[u16], is_dir: bool, cluster: u32, size: u64) -> Vec<u8> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let names = units.len().div_ceil(15);
    let mut s = vec![0u8; 64 + names * 32];
    let (stamp, ten_ms, offset) = now();
    s[0] = 0x85;
    s[1] = 1 + names as u8;
    s[4] = if is_dir { 0x10 } else { 0x20 };
    for at in [8, 12, 16] {
        s[at..at + 4].copy_from_slice(&stamp.to_le_bytes());
    }
    (s[20], s[21]) = (ten_ms, ten_ms);
    s[22..25].fill(offset);
    s[32] = 0xC0;
    s[35] = units.len() as u8;
    let hash = upcased
        .iter()
        .flat_map(|u| u.to_le_bytes())
        .fold(0u16, |h, b| h.rotate_right(1).wrapping_add(b.into()));
    s[36..38].copy_from_slice(&hash.to_le_bytes());
    for (i, part) in units.chunks(15).enumerate() {
        let e = &mut s[64 + i * 32..96 + i * 32];
        e[0] = 0xC1;
        for (j, u) in part.iter().enumerate() {
            e[2 + j * 2..4 + j * 2].copy_from_slice(&u.to_le_bytes());
        }
    }
    set_stream(&mut s, cluster, cluster != 0, size);
    s
}

/// Stores location and size in an entry set and renews its checksum.
fn set_stream(set: &mut [u8], cluster: u32, contiguous: bool, size: u64) {
    set[33] = 1 | u8::from(contiguous) << 1;
    set[40..48].copy_from_slice(&size.to_le_bytes());
    set[52..56].copy_from_slice(&cluster.to_le_bytes());
    set[56..64].copy_from_slice(&size.to_le_bytes());
    let sum = set_checksum(set);
    set[2..4].copy_from_slice(&sum.to_le_bytes());
}

fn extend(runs: &mut Vec<Run>, disk: u64, len: u64) {
    match runs.last_mut() {
        Some(r) if r.disk + r.len == disk => r.len += len,
        _ => runs.push(Run { at: capacity(runs), disk, len }),
    }
}

fn capacity(runs: &[Run]) -> u64 {
    runs.last().map_or(0, |r| r.at + r.len)
}

fn lies_in_one_run(runs: &[Run], at: u64, len: u64) -> bool {
    runs.iter().any(|r| r.at <= at && at + len <= r.at + r.len)
}

impl Tree {
    pub(crate) fn alloc(&mut self) -> Result<&mut Alloc> {
        match (&mut self.alloc, &self.broken) {
            (Some(a), _) => Ok(a),
            (None, Some(why)) => Err(Error::Refused(format!("Writing was stopped: {why}"))),
            (None, None) => Err(Error::Refused("Writing is turned off".into())),
        }
    }
}

impl Volume {
    // ---- Checking the file system ----

    /// Checks the whole file system and allows writing only if every cluster in
    /// use is marked as used and belongs to exactly one file. Returns how many
    /// clusters are marked as used although nothing uses them.
    pub fn enable_writing(&self) -> Result<u32> {
        let _one_at_a_time = self.checking.lock().unwrap_or_else(|e| e.into_inner());
        if self.tree().alloc.is_some() {
            return Ok(0);
        }
        // Unfinished files from before might still hold clusters of their own.
        if self.open_writers() > 0 {
            return Err(Error::Refused("Files are still open".into()));
        }
        let l = &self.layout;
        if l.flags & MEDIA_FAILURE != 0 {
            return Err(Error::Refused("The drive has reported defects, so it can only be read".into()));
        }
        if l.from_backup || l.fats != 1 || l.flags & 1 != 0 {
            return Err(Error::Refused("This drive can only be read".into()));
        }
        let root = self.read_dir(l.root, false, None)?;
        let (Some(b), Some(u)) = (root.bitmap, root.upcase) else {
            return Err(bad("allocation bitmap or up-case table is missing"));
        };
        let map_len = l.clusters.div_ceil(8) as usize;
        if le64(&b, 24) < map_len as u64 {
            return Err(bad("allocation bitmap is too short"));
        }
        let bitmap_runs = self.runs(le32(&b, 20), false, Some(le64(&b, 24)))?;
        let mut bitmap = vec![0u8; map_len];
        self.read_runs(&bitmap_runs, 0, &mut bitmap)?;
        let (upcase, upcase_runs) = self.read_upcase(&u)?;

        let mut seen = vec![0u8; map_len];
        self.mark(&bitmap, &mut seen, &bitmap_runs)?;
        self.mark(&bitmap, &mut seen, &upcase_runs)?;
        self.checked.store(0, Ordering::Relaxed);
        let mut todo = vec![(l.root, false, None)];
        while let Some((first, contiguous, size)) = todo.pop() {
            let dir = self.read_dir(first, contiguous, size)?;
            if dir.damaged > 0 || dir.unknown > 0 {
                return Err(bad("a folder contains damaged or unknown entries"));
            }
            self.mark(&bitmap, &mut seen, &dir.runs)?;
            for e in &dir.entries {
                if e.first_cluster == 0 {
                    if e.size > 0 {
                        return Err(bad("a file has a size but no data"));
                    }
                } else if e.is_dir {
                    todo.push((e.first_cluster, e.contiguous, Some(e.size)));
                } else {
                    self.mark(&bitmap, &mut seen, &self.runs(e.first_cluster, e.contiguous, Some(e.size))?)?;
                }
            }
            self.checked.fetch_add(1, Ordering::Relaxed);
        }

        let count = |map: &[u8]| (0..l.clusters).filter(|&i| bit(map, i)).count() as u32;
        let used = count(&bitmap);
        let lost = used - count(&seen);
        let mut tree = self.tree();
        tree.broken = None;
        tree.alloc = Some(Alloc {
            taken: bitmap.clone(),
            saved: bitmap,
            bitmap_runs,
            upcase,
            clusters: l.clusters,
            free: l.clusters - used,
            next: 0,
            marked: None,
        });
        self.part.device().allow_writing(true);
        Ok(lost)
    }

    /// Number of folders [`Volume::enable_writing`] has checked so far.
    pub fn checked_folders(&self) -> u32 {
        self.checked.load(Ordering::Relaxed)
    }

    pub fn is_writable(&self) -> bool {
        self.tree().alloc.is_some()
    }

    /// Free space in bytes, known once writing is enabled.
    pub fn free_space(&self) -> Option<u64> {
        self.tree().alloc.as_ref().map(|a| u64::from(a.free) << self.layout.cluster_shift)
    }

    fn mark(&self, bitmap: &[u8], seen: &mut [u8], runs: &[Run]) -> Result<()> {
        for r in runs {
            let first = self.layout.cluster_at(r.disk) - 2;
            for i in first..first + (r.len >> self.layout.cluster_shift) as u32 {
                if !bit(bitmap, i) {
                    return Err(bad("used space is marked as free"));
                }
                if bit(seen, i) {
                    return Err(bad("two files share the same space"));
                }
                set(seen, i);
            }
        }
        Ok(())
    }

    fn read_upcase(&self, e: &[u8; 32]) -> Result<(Vec<u16>, Vec<Run>)> {
        let len = le64(e, 24);
        if len == 0 || len > 128 << 10 || len % 2 != 0 {
            return Err(bad("up-case table has an invalid size"));
        }
        let runs = self.runs(le32(e, 20), false, Some(len))?;
        let mut raw = vec![0u8; len as usize];
        self.read_runs(&runs, 0, &mut raw)?;
        let sum = raw.iter().fold(0u32, |s, &b| s.rotate_right(1).wrapping_add(b.into()));
        if sum != le32(e, 4) {
            return Err(bad("up-case table checksum does not match"));
        }
        let mut table: Vec<u16> = (0..=u16::MAX).collect();
        let mut at = 0;
        let mut words = raw.chunks(2).map(|c| le16(c, 0)).peekable();
        while let Some(w) = words.next() {
            // 0xFFFF is followed by the number of characters that stay the same.
            if w == 0xFFFF && words.peek().is_some() {
                at += usize::from(words.next().unwrap_or(0));
                continue;
            }
            if let Some(t) = table.get_mut(at) {
                *t = w;
            }
            at += 1;
        }
        Ok((table, runs))
    }

    // ---- Writing structures ----

    fn write_runs(&self, runs: &[Run], mut off: u64, mut data: &[u8]) -> Result<()> {
        let mut i = runs.partition_point(|r| r.at + r.len <= off);
        while !data.is_empty() {
            let r = runs.get(i).ok_or_else(|| bad("write past the end of the file"))?;
            let within = off - r.at;
            let n = (r.len - within).min(data.len() as u64) as usize;
            self.part.write_at(r.disk + within, &data[..n])?;
            data = &data[n..];
            off += n as u64;
            i += 1;
        }
        Ok(())
    }

    /// After a failed change nobody knows what reached the drive, so stop.
    fn stop_on_failure<T>(&self, tree: &mut Tree, r: Result<T>) -> Result<T> {
        if let Err(e @ (Error::Device(_) | Error::Format(_))) = &r {
            tree.broken = Some(e.to_string());
            tree.alloc = None;
            tree.dirs.clear();
            self.part.device().allow_writing(false);
        }
        r
    }

    fn flush(&self) -> Result<()> {
        self.part.device().flush()
    }

    fn write_flags(&self, flags: u16) -> Result<()> {
        self.part.write_at(106, &flags.to_le_bytes())?;
        self.flush()
    }

    /// Marks the drive as in use before the first change.
    fn mark_dirty(&self, a: &mut Alloc) -> Result<()> {
        if a.marked.is_none() {
            let flags = self.layout.flags;
            let wanted = (flags | DIRTY) & !CLEAR_TO_ZERO;
            if wanted != flags {
                self.write_flags(wanted)?;
            }
            a.marked = Some(flags & DIRTY == 0);
        }
        Ok(())
    }

    fn write_bitmap(&self, a: &mut Alloc, pieces: &[Piece]) -> Result<()> {
        let bs = self.part.block_size() as usize;
        for &(cluster, n) in pieces {
            let first = (cluster - 2) as usize / 8;
            let last = (cluster - 2 + n - 1) as usize / 8;
            let start = first - first % bs;
            let end = (last + 1).next_multiple_of(bs).min(a.saved.len());
            (cluster - 2..cluster - 2 + n).for_each(|i| set(&mut a.saved, i));
            self.write_runs(&a.bitmap_runs, start as u64, &a.saved[start..end])?;
        }
        Ok(())
    }

    /// Links all clusters of `runs` from position `from` on into one chain.
    fn write_chain(&self, runs: &[Run], from: u64) -> Result<()> {
        let l = &self.layout;
        for (i, r) in runs.iter().enumerate().filter(|(_, r)| r.at + r.len > from) {
            let skip = from.saturating_sub(r.at) >> l.cluster_shift;
            let first = l.cluster_at(r.disk) + skip as u32;
            let n = (r.len >> l.cluster_shift) as u32 - skip as u32;
            let after = runs.get(i + 1).map_or(END_OF_CHAIN, |next| l.cluster_at(next.disk));
            let mut links: Vec<u8> = Vec::with_capacity(n as usize * 4);
            for c in first + 1..first + n {
                links.extend(c.to_le_bytes());
            }
            links.extend(after.to_le_bytes());
            let at = u64::from(first) * 4;
            for (k, part) in links.chunks(CHUNK).enumerate() {
                self.part.write_at(l.fat + at + (k * CHUNK) as u64, part)?;
            }
            let mut cache = self.fat_cache.lock().unwrap_or_else(|e| e.into_inner());
            for chunk in at / FAT_CHUNK..=(at + links.len() as u64 - 1) / FAT_CHUNK {
                cache.remove(&chunk);
            }
        }
        Ok(())
    }

    /// Changes location and size of an existing entry.
    fn update_entry(&self, runs: &[Run], at: u64, cluster: u32, contiguous: bool, size: u64, touch: bool) -> Result<()> {
        let mut set = vec![0u8; 32];
        self.read_runs(runs, at, &mut set)?;
        if set[0] != 0x85 || !(2..=18).contains(&set[1]) {
            return Err(bad("directory entry is not where it should be"));
        }
        set.resize(32 * (usize::from(set[1]) + 1), 0);
        self.read_runs(runs, at, &mut set)?;
        if set_checksum(&set) != le16(&set, 2) || set[32] != 0xC0 {
            return Err(bad("directory entry is damaged"));
        }
        if touch {
            let (stamp, ten_ms, offset) = now();
            set[12..16].copy_from_slice(&stamp.to_le_bytes());
            (set[21], set[23]) = (ten_ms, offset);
        }
        set_stream(&mut set, cluster, contiguous, size);
        // Checksum and location are in the first two entries: one command.
        self.write_runs(runs, at, &set[..64])?;
        self.flush()
    }

    fn zero(&self, pieces: &[Piece]) -> Result<()> {
        let size = self.layout.cluster_size();
        for &(cluster, n) in pieces {
            let (mut at, mut left) = (self.layout.offset(cluster), u64::from(n) * size);
            let zeros = vec![0u8; left.min(CHUNK as u64) as usize];
            while left > 0 {
                let n = left.min(zeros.len() as u64);
                self.part.write_at(at, &zeros[..n as usize])?;
                at += n;
                left -= n;
            }
        }
        Ok(())
    }

    // ---- Creating ----

    /// Creates an empty file or folder and returns the name it got.
    pub fn create(&self, parent: &str, name: &str, is_dir: bool) -> Result<String> {
        let name = clean_name(name)?;
        let mut guard = self.tree();
        let tree = &mut *guard;
        tree.alloc()?;
        let (e, above) = self.find(tree, parent)?;
        let dir = self.open_dir(tree, &e)?;
        if dir.runs.is_empty() || dir.damaged > 0 {
            return Err(Error::Refused("This folder cannot be changed".into()));
        }
        let upcased = {
            let a = tree.alloc()?;
            let upcased = a.upcased(&name);
            if dir.entries.iter().any(|x| a.upcased(&x.name) == upcased) {
                return Err(Error::Exists(name));
            }
            upcased
        };
        let r = self.insert(tree, &e, above.as_ref(), &dir, &name, &upcased, is_dir);
        self.stop_on_failure(tree, r)?;
        Ok(name)
    }

    #[allow(clippy::too_many_arguments)]
    fn insert(
        &self, tree: &mut Tree, e: &Entry, above: Option<&Entry>, dir: &Dir, name: &str, upcased: &[u16], is_dir: bool,
    ) -> Result<()> {
        // The first two entries are replaced together later on. If they would
        // not be in one page, an unused entry in front moves them there.
        let pad = match self.disk_position(&dir.runs, dir.end) {
            Some(at) => usize::from(!self.part.in_one_page(at, 64)),
            None => 0, // starts in a new cluster
        };
        let need = 32 * (pad + 2 + name.encode_utf16().count().div_ceil(15)) as u64;
        let more = (dir.end + need).saturating_sub(dir.total()).div_ceil(self.layout.cluster_size()) as u32;
        if tree.alloc()?.free < more + u32::from(is_dir) {
            return Err(Error::Full);
        }
        let mut runs = dir.runs.clone();
        if more > 0 {
            runs = self.grow_dir(tree, e, above, dir, more)?;
        }

        let a = tree.alloc()?;
        self.mark_dirty(a)?;
        let entries = if is_dir {
            let pieces = a.take(1, None)?;
            self.zero(&pieces)?;
            self.write_bitmap(a, &pieces)?;
            let cluster = pieces[0].0;
            self.write_chain(&[Run { at: 0, disk: self.layout.offset(cluster), len: self.layout.cluster_size() }], 0)?;
            self.flush()?;
            entry_set(name, upcased, true, cluster, self.layout.cluster_size())
        } else {
            entry_set(name, upcased, false, 0, 0)
        };
        let mut set = vec![0u8; pad * 32];
        set.iter_mut().step_by(32).for_each(|t| *t = UNUSED);
        set.extend(entries);
        if dir.end + need < capacity(&runs) {
            // Whatever follows must stay invisible.
            set.extend([0; 32]);
        }
        // The first block makes the entry visible, so it comes last.
        let bs = self.part.block_size();
        let start = self.disk_position(&runs, dir.end).ok_or_else(|| bad("folder ends unexpectedly"))?;
        let head = ((bs - start % bs) as usize).min(set.len());
        if head < set.len() {
            self.write_runs(&runs, dir.end + head as u64, &set[head..])?;
            self.flush()?;
        }
        self.write_runs(&runs, dir.end, &set[..head])?;
        self.flush()?;
        tree.dirs.remove(&e.first_cluster);
        Ok(())
    }

    /// Clusters and the partition start at a block boundary, so this tells
    /// the position within a block as well.
    fn disk_position(&self, runs: &[Run], at: u64) -> Option<u64> {
        runs.iter().find(|r| r.at <= at && at < r.at + r.len).map(|r| r.disk + at - r.at)
    }

    /// Adds `more` empty clusters to a directory.
    fn grow_dir(&self, tree: &mut Tree, e: &Entry, above: Option<&Entry>, dir: &Dir, more: u32) -> Result<Vec<Run>> {
        let l = &self.layout;
        let old = dir.total();
        let total = old + u64::from(more) * l.cluster_size();
        let parent = above.map(|p| self.open_dir(tree, p)).transpose()?;
        // The entry must be replaced in one step. If its two halves lie in
        // different places, an interruption would make the folder unreadable.
        let one_step = |p: &Arc<Dir>| {
            self.disk_position(&p.runs, e.at).is_some_and(|at| self.part.in_one_page(at, 64))
                && lies_in_one_run(&p.runs, e.at, 64)
        };
        if total > MAX_DIR_BYTES || !parent.as_ref().is_none_or(one_step) {
            return Err(Error::Refused("This folder is full".into()));
        }
        let last = dir.runs.last().map(|r| l.cluster_at(r.disk + r.len - 1));
        let a = tree.alloc()?;
        self.mark_dirty(a)?;
        let pieces = a.take(more, last.map(|c| c + 1))?;
        self.zero(&pieces)?;
        self.write_bitmap(a, &pieces)?;
        let mut runs = dir.runs.clone();
        for &(c, n) in &pieces {
            extend(&mut runs, l.offset(c), u64::from(n) * l.cluster_size());
        }
        match parent {
            None => {
                // The link from the old last cluster makes the new ones visible.
                self.write_chain(&runs, old)?;
                self.flush()?;
                self.write_chain(&runs, old - l.cluster_size())?;
                self.flush()?;
            }
            Some(parent) => {
                let contiguous = e.contiguous && runs.len() == 1;
                if !contiguous {
                    self.write_chain(&runs, 0)?;
                }
                self.flush()?;
                self.update_entry(&parent.runs, e.at, e.first_cluster, contiguous, total, false)?;
            }
        }
        if let Some(p) = above {
            tree.dirs.remove(&p.first_cluster);
        }
        tree.dirs.remove(&e.first_cluster);
        Ok(runs)
    }

    /// Opens an empty file for writing. Files with content are refused.
    pub fn open_new(self: &Arc<Self>, path: &str) -> Result<Arc<NewFile>> {
        let mut tree = self.tree();
        tree.alloc()?;
        let (e, parent) = self.find(&mut tree, path)?;
        let Some(parent) = parent.filter(|_| !e.is_dir) else {
            return Err(Error::Refused("This is a folder".into()));
        };
        if e.size != 0 || e.first_cluster != 0 {
            return Err(Error::Refused("Existing files cannot be changed".into()));
        }
        let place = (parent.first_cluster, e.at);
        if tree.pending.contains_key(&place) {
            return Err(Error::Refused("This file is already being written".into()));
        }
        let file = Arc::new(NewFile {
            vol: self.clone(),
            place,
            dir_runs: self.open_dir(&mut tree, &parent)?.runs.clone(),
            state: Mutex::default(),
        });
        tree.pending.insert(place, Pending { size: 0, file: Arc::downgrade(&file) });
        Ok(file)
    }

    /// Number of files that are still being written.
    pub fn open_writers(&self) -> usize {
        self.tree().pending.len()
    }

    /// Saves everything and marks the drive as cleanly ejected, unless it was
    /// already marked otherwise when it was opened. Writing is off afterwards.
    pub fn finish(&self) -> Result<()> {
        let files: Vec<_> = self.tree().pending.values().filter_map(|p| p.file.upgrade()).collect();
        let mut result = Ok(());
        for f in files {
            result = result.and(f.sync());
        }
        let mut tree = self.tree();
        let Some(a) = tree.alloc.take() else { return result };
        if result.is_ok() && a.marked.is_some() {
            result = self.flush();
            if result.is_ok() && a.marked == Some(true) {
                result = self.write_flags(self.layout.flags & !CLEAR_TO_ZERO);
            }
        }
        self.part.device().allow_writing(false);
        result
    }
}

/// A new file while it is being written. It becomes part of the file system
/// with [`NewFile::sync`]; until then it is empty on the drive.
pub struct NewFile {
    vol: Arc<Volume>,
    place: Place,
    dir_runs: Vec<Run>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    runs: Vec<Run>,
    size: u64,
    /// Data from `buf_at` up to `size` that is not on the drive yet.
    buf: Vec<u8>,
    buf_at: u64,
    /// Clusters whose bitmap entries are not on the drive yet.
    fresh: Vec<Piece>,
    changed: bool,
    failed: Option<Error>,
}

impl NewFile {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn size(&self) -> u64 {
        self.state().size
    }

    pub fn write_at(&self, off: u64, data: &[u8]) -> Result<()> {
        let mut s = self.state();
        self.guard(&mut s, |s| {
            let end = off.checked_add(data.len() as u64).ok_or(Error::Full)?;
            if data.is_empty() {
                return Ok(());
            }
            // Reserve first, so that running out of space changes nothing.
            self.reserve(s, end)?;
            s.changed = true;
            while s.size < off {
                let gap = (off - s.size).min(CHUNK as u64) as usize;
                self.append(s, &vec![0; gap])?;
            }
            let inside = (s.size - off).min(data.len() as u64) as usize;
            if inside > 0 {
                self.write_out(s, true)?;
                self.vol.write_runs(&s.runs, off, &data[..inside])?;
            }
            self.append(s, &data[inside..])
        })?;
        if let Some(p) = self.vol.tree().pending.get_mut(&self.place) {
            p.size = s.size;
        }
        Ok(())
    }

    pub fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<usize> {
        let mut s = self.state();
        self.guard(&mut s, |s| {
            let n = s.size.saturating_sub(off).min(buf.len() as u64) as usize;
            self.write_out(s, true)?;
            self.vol.read_runs(&s.runs, off, &mut buf[..n])?;
            Ok(n)
        })
    }

    /// Puts the complete file on the drive and makes its content visible.
    pub fn sync(&self) -> Result<()> {
        let mut s = self.state();
        self.guard(&mut s, |s| {
            if !s.changed {
                return Ok(());
            }
            self.write_out(s, true)?;
            let v = &*self.vol;
            let mut tree = v.tree();
            let r = (|| {
                let a = tree.alloc()?;
                v.mark_dirty(a)?;
                v.write_bitmap(a, &s.fresh)?;
                let contiguous = s.runs.len() == 1;
                if !contiguous {
                    v.write_chain(&s.runs, 0)?;
                }
                v.flush()?;
                let first = s.runs.first().map_or(0, |r| v.layout.cluster_at(r.disk));
                v.update_entry(&self.dir_runs, self.place.1, first, contiguous, s.size, true)
            })();
            v.stop_on_failure(&mut tree, r)?;
            tree.dirs.remove(&self.place.0);
            s.fresh.clear();
            s.changed = false;
            Ok(())
        })
    }

    /// Remembers a device error: the file must not be continued after it.
    fn guard<T>(&self, s: &mut State, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        if let Some(e) = &s.failed {
            return Err(e.clone());
        }
        let r = f(s);
        if let Err(e @ (Error::Device(_) | Error::Format(_))) = &r {
            s.failed = Some(e.clone());
        }
        r
    }

    fn reserve(&self, s: &mut State, end: u64) -> Result<()> {
        let l = &self.vol.layout;
        let missing = end.saturating_sub(capacity(&s.runs)).div_ceil(l.cluster_size());
        if missing == 0 {
            return Ok(());
        }
        let missing = u32::try_from(missing).map_err(|_| Error::Full)?;
        let next = s.runs.last().map(|r| l.cluster_at(r.disk + r.len - 1) + 1);
        for (c, n) in self.vol.tree().alloc()?.take(missing, next)? {
            extend(&mut s.runs, l.offset(c), u64::from(n) * l.cluster_size());
            s.fresh.push((c, n));
        }
        Ok(())
    }

    fn append(&self, s: &mut State, data: &[u8]) -> Result<()> {
        if s.buf.is_empty() {
            s.buf_at = s.size;
        }
        s.buf.extend_from_slice(data);
        s.size += data.len() as u64;
        if s.buf.len() >= CHUNK {
            self.write_out(s, false)?;
        }
        Ok(())
    }

    /// Writes the collected data; without `all` only complete pieces.
    fn write_out(&self, s: &mut State, all: bool) -> Result<()> {
        let n = if all { s.buf.len() } else { s.buf.len() - s.buf.len() % CHUNK };
        self.vol.write_runs(&s.runs, s.buf_at, &s.buf[..n])?;
        s.buf.drain(..n);
        s.buf_at += n as u64;
        Ok(())
    }
}

impl Drop for NewFile {
    fn drop(&mut self) {
        let mut tree = self.vol.tree();
        tree.pending.remove(&self.place);
        if let Some(a) = &mut tree.alloc {
            a.give_back(&self.state.get_mut().unwrap_or_else(|e| e.into_inner()).fresh);
        }
    }
}
