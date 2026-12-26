//! Bridge to the Java class `local.ssdleser.Core`.

use crate::{exfat::Entry, exfat::File, session::Session, usbfs::UsbFs, write::NewFile, Error};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CString};
use std::os::fd::BorrowedFd;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, OnceLock};

type Obj = *mut c_void;
type Env = *mut *const [*const c_void; 233];

// Positions in the function table defined by jni.h
const FIND_CLASS: usize = 6;
const THROW_NEW: usize = 14;
const GET_ARRAY_LENGTH: usize = 171;
const NEW_BYTE_ARRAY: usize = 176;
const GET_BYTE_ARRAY_REGION: usize = 200;
const SET_BYTE_ARRAY_REGION: usize = 208;

macro_rules! call {
    ($env:expr, $slot:expr, fn($($t:ty),*) $(-> $r:ty)?, $($a:expr),*) => {{
        let f: extern "system" fn(Env, $($t),*) $(-> $r)? = std::mem::transmute((**$env)[$slot]);
        f($env, $($a),*)
    }};
}

unsafe fn throw(env: Env, message: &str) {
    let class = call!(env, FIND_CLASS, fn(*const c_char) -> Obj, c"java/io/IOException".as_ptr());
    if !class.is_null() {
        let text = CString::new(message.replace('\0', " ")).unwrap_or_default();
        call!(env, THROW_NEW, fn(Obj, *const c_char) -> i32, class, text.as_ptr());
    }
}

unsafe fn bytes_from(env: Env, array: Obj) -> Vec<u8> {
    let len = call!(env, GET_ARRAY_LENGTH, fn(Obj) -> i32, array).max(0);
    let mut v = vec![0u8; len as usize];
    call!(env, GET_BYTE_ARRAY_REGION, fn(Obj, i32, i32, *mut u8), array, 0, len, v.as_mut_ptr());
    v
}

unsafe fn bytes_to(env: Env, data: &[u8]) -> Obj {
    let array = call!(env, NEW_BYTE_ARRAY, fn(i32) -> Obj, data.len() as i32);
    if !array.is_null() {
        call!(env, SET_BYTE_ARRAY_REGION, fn(Obj, i32, i32, *const u8), array, 0, data.len() as i32, data.as_ptr());
    }
    array
}

/// Java gets numbers instead of pointers: a stale number causes an error
/// instead of a crash.
struct Table<T> {
    next: i64,
    items: HashMap<i64, Arc<T>>,
}

impl<T> Table<T> {
    fn add(slot: &Mutex<Table<T>>, item: Arc<T>) -> i64 {
        let mut t = slot.lock().unwrap_or_else(|e| e.into_inner());
        t.next += 1;
        let id = t.next;
        t.items.insert(id, item);
        id
    }
    fn get(slot: &Mutex<Table<T>>, id: i64) -> Result<Arc<T>, String> {
        let t = slot.lock().unwrap_or_else(|e| e.into_inner());
        t.items.get(&id).cloned().ok_or_else(|| "The drive is no longer open".into())
    }
    fn remove(slot: &Mutex<Table<T>>, id: i64) {
        let old = slot.lock().unwrap_or_else(|e| e.into_inner()).items.remove(&id);
        drop(old);
    }
}

fn sessions() -> &'static Mutex<Table<Session<UsbFs>>> {
    static T: OnceLock<Mutex<Table<Session<UsbFs>>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(Table { next: 0, items: HashMap::new() }))
}

fn files() -> &'static Mutex<Table<File>> {
    static T: OnceLock<Mutex<Table<File>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(Table { next: 0, items: HashMap::new() }))
}

fn new_files() -> &'static Mutex<Table<NewFile>> {
    static T: OnceLock<Mutex<Table<NewFile>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(Table { next: 0, items: HashMap::new() }))
}

/// Runs `f` and turns errors and panics into an IOException.
unsafe fn guard<T>(env: Env, fallback: T, f: impl FnOnce() -> Result<T, String>) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => v,
        Ok(Err(m)) => {
            throw(env, &m);
            fallback
        }
        Err(_) => {
            throw(env, "Internal error in the core");
            fallback
        }
    }
}

fn text(b: Vec<u8>) -> Result<String, String> {
    String::from_utf8(b).map_err(|_| "Invalid path".into())
}

/// Directory (1), attributes (2), size (8), time (8), name length (4), name.
fn pack(out: &mut Vec<u8>, e: &Entry) {
    out.push(e.is_dir.into());
    out.extend_from_slice(&e.attributes.to_le_bytes());
    out.extend_from_slice(&e.size.to_le_bytes());
    out.extend_from_slice(&e.modified.to_le_bytes());
    out.extend_from_slice(&(e.name.len() as u32).to_le_bytes());
    out.extend_from_slice(e.name.as_bytes());
}

#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_open(
    env: Env, _: Obj, fd: i32, interface: i32, ep_in: i32, ep_out: i32, max_transfer: i32,
) -> i64 {
    guard(env, 0, || {
        if fd < 0 {
            return Err("No USB connection".into());
        }
        let fd = BorrowedFd::borrow_raw(fd);
        let pipe = UsbFs::new(fd, interface as u8, ep_in as u8, ep_out as u8).map_err(|e| e.to_string())?;
        let s = Session::open(pipe, max_transfer.max(4096) as usize).map_err(|e| e.to_string())?;
        Ok(Table::add(sessions(), Arc::new(s)))
    })
}

#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_close(env: Env, _: Obj, id: i64) {
    guard(env, (), || {
        if let Ok(s) = Table::get(sessions(), id) {
            s.close();
        }
        Table::remove(sessions(), id);
        Ok(())
    })
}

/// Lines: label, size, cluster size, not cleanly ejected (0/1).
#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_info(env: Env, _: Obj, id: i64) -> Obj {
    guard(env, std::ptr::null_mut(), || {
        let s = Table::get(sessions(), id)?;
        let v = &s.volume;
        let label = v.label().replace('\n', " ");
        let t = format!("{label}\n{}\n{}\n{}", v.size(), v.cluster_size(), u8::from(v.is_dirty()));
        Ok(bytes_to(env, t.as_bytes()))
    })
}

#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_stat(env: Env, _: Obj, id: i64, path: Obj) -> Obj {
    guard(env, std::ptr::null_mut(), || {
        let s = Table::get(sessions(), id)?;
        let e = s.volume.stat(&text(bytes_from(env, path))?).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        pack(&mut out, &e);
        Ok(bytes_to(env, &out))
    })
}

/// First the number of damaged entries (4), then every readable entry.
#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_list(env: Env, _: Obj, id: i64, path: Obj) -> Obj {
    guard(env, std::ptr::null_mut(), || {
        let s = Table::get(sessions(), id)?;
        let dir = s.volume.list(&text(bytes_from(env, path))?).map_err(|e| e.to_string())?;
        let mut out = dir.damaged.to_le_bytes().to_vec();
        dir.entries.iter().for_each(|e| pack(&mut out, e));
        Ok(bytes_to(env, &out))
    })
}

#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_openFile(env: Env, _: Obj, id: i64, path: Obj) -> i64 {
    guard(env, 0, || {
        let s = Table::get(sessions(), id)?;
        let f = s.volume.open_file(&text(bytes_from(env, path))?).map_err(|e| e.to_string())?;
        Ok(Table::add(files(), Arc::new(f)))
    })
}

#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_closeFile(env: Env, _: Obj, id: i64) {
    guard(env, (), || {
        Table::remove(files(), id);
        Ok(())
    })
}

#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_read(
    env: Env, _: Obj, id: i64, offset: i64, array: Obj, len: i32,
) -> i32 {
    guard(env, -1, || {
        let f = Table::get(files(), id)?;
        let offset = u64::try_from(offset).map_err(|_| "Invalid position")?;
        let room = call!(env, GET_ARRAY_LENGTH, fn(Obj) -> i32, array);
        let mut buf = vec![0u8; len.clamp(0, room.max(0)) as usize];
        let n = f.read_at(offset, &mut buf).map_err(|e| e.to_string())?;
        call!(env, SET_BYTE_ARRAY_REGION, fn(Obj, i32, i32, *const u8), array, 0, n as i32, buf.as_ptr());
        Ok(n as i32)
    })
}

// ---- Writing ----

/// Checks the file system, which can take a while, and then allows writing.
/// Returns the number of clusters that are marked as used for no reason.
#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_enableWriting(env: Env, _: Obj, id: i64) -> i32 {
    guard(env, 0, || {
        let s = Table::get(sessions(), id)?;
        s.volume.enable_writing().map(|n| n as i32).map_err(|e| e.to_string())
    })
}

/// Number of folders checked so far.
#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_checkedFolders(env: Env, _: Obj, id: i64) -> i32 {
    guard(env, 0, || Ok(Table::get(sessions(), id)?.volume.checked_folders() as i32))
}

/// Free space in bytes, or -1 while writing is off.
#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_freeSpace(env: Env, _: Obj, id: i64) -> i64 {
    guard(env, -1, || Ok(Table::get(sessions(), id)?.volume.free_space().map_or(-1, |n| n as i64)))
}

/// Number of files that are still being written.
#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_openWriters(env: Env, _: Obj, id: i64) -> i32 {
    guard(env, 0, || Ok(Table::get(sessions(), id)?.volume.open_writers() as i32))
}

/// Saves everything and turns writing off.
#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_finish(env: Env, _: Obj, id: i64) {
    guard(env, (), || Table::get(sessions(), id)?.volume.finish().map_err(|e| e.to_string()))
}

/// Creates an empty file or folder. Returns its name, or null if it exists.
#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_create(
    env: Env, _: Obj, id: i64, parent: Obj, name: Obj, is_dir: u8,
) -> Obj {
    guard(env, std::ptr::null_mut(), || {
        let s = Table::get(sessions(), id)?;
        let (parent, name) = (text(bytes_from(env, parent))?, text(bytes_from(env, name))?);
        match s.volume.create(&parent, &name, is_dir != 0) {
            Ok(name) => Ok(bytes_to(env, name.as_bytes())),
            Err(Error::Exists(_)) => Ok(std::ptr::null_mut()),
            Err(e) => Err(e.to_string()),
        }
    })
}

/// Opens an empty file for writing.
#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_openNew(env: Env, _: Obj, id: i64, path: Obj) -> i64 {
    guard(env, 0, || {
        let s = Table::get(sessions(), id)?;
        let f = s.volume.open_new(&text(bytes_from(env, path))?).map_err(|e| e.to_string())?;
        Ok(Table::add(new_files(), f))
    })
}

/// Returns false if the drive is full.
#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_write(
    env: Env, _: Obj, id: i64, offset: i64, array: Obj, len: i32,
) -> u8 {
    guard(env, 0, || {
        let f = Table::get(new_files(), id)?;
        let offset = u64::try_from(offset).map_err(|_| "Invalid position")?;
        let room = call!(env, GET_ARRAY_LENGTH, fn(Obj) -> i32, array);
        if len < 0 || len > room {
            return Err("Invalid length".into());
        }
        let mut buf = vec![0u8; len as usize];
        call!(env, GET_BYTE_ARRAY_REGION, fn(Obj, i32, i32, *mut u8), array, 0, len, buf.as_mut_ptr());
        match f.write_at(offset, &buf) {
            Ok(()) => Ok(1),
            Err(Error::Full) => Ok(0),
            Err(e) => Err(e.to_string()),
        }
    })
}

#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_readNew(
    env: Env, _: Obj, id: i64, offset: i64, array: Obj, len: i32,
) -> i32 {
    guard(env, -1, || {
        let f = Table::get(new_files(), id)?;
        let offset = u64::try_from(offset).map_err(|_| "Invalid position")?;
        let room = call!(env, GET_ARRAY_LENGTH, fn(Obj) -> i32, array);
        let mut buf = vec![0u8; len.clamp(0, room.max(0)) as usize];
        let n = f.read_at(offset, &mut buf).map_err(|e| e.to_string())?;
        call!(env, SET_BYTE_ARRAY_REGION, fn(Obj, i32, i32, *const u8), array, 0, n as i32, buf.as_ptr());
        Ok(n as i32)
    })
}

#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_newSize(env: Env, _: Obj, id: i64) -> i64 {
    guard(env, 0, || Ok(Table::get(new_files(), id)?.size() as i64))
}

/// Puts everything written so far safely on the drive.
#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_sync(env: Env, _: Obj, id: i64) {
    guard(env, (), || Table::get(new_files(), id)?.sync().map_err(|e| e.to_string()))
}

/// Saves the file and closes it in any case.
#[no_mangle]
unsafe extern "system" fn Java_local_ssdleser_Core_closeNew(env: Env, _: Obj, id: i64) {
    guard(env, (), || {
        let f = Table::get(new_files(), id)?;
        let r = f.sync().map_err(|e| e.to_string());
        drop(f);
        Table::remove(new_files(), id);
        r
    })
}
