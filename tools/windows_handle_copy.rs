//! Temporary measurement: file data copied through handles against `CopyFileExW`,
//! and entry operations relative to a held directory. Not for master.
//!
//! `windows_handle_copy copy DIR VOLUME KIND` prints one timing row per size and
//! variant; `windows_handle_copy probe DIR` prints one line per operation.
#![allow(non_snake_case, clippy::upper_case_acronyms)]

use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::Instant;

type H = *mut c_void;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum: u16,
    buffer: *const u16,
}
#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root: H,
    name: *const UnicodeString,
    attributes: u32,
    security: *const c_void,
    quality: *const c_void,
}
#[repr(C)]
struct IoStatus {
    status: isize,
    information: usize,
}
#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: H,
}
#[repr(C)]
struct BasicInfo {
    creation: i64,
    access: i64,
    write: i64,
    change: i64,
    attributes: u32,
}
#[repr(C)]
struct Extents {
    source: H,
    source_offset: i64,
    target_offset: i64,
    count: i64,
}

#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    fn CopyFileExW(s: *const u16, d: *const u16, p: *const c_void, a: *const c_void, c: *mut i32, f: u32) -> i32;
    fn SetFileInformationByHandle(h: H, class: i32, info: *const c_void, len: u32) -> i32;
    fn GetFileInformationByHandleEx(h: H, class: i32, info: *mut c_void, len: u32) -> i32;
    fn ReadFile(h: H, b: *mut u8, n: u32, got: *mut u32, o: *mut Overlapped) -> i32;
    fn WriteFile(h: H, b: *const u8, n: u32, got: *mut u32, o: *mut Overlapped) -> i32;
    fn GetOverlappedResult(h: H, o: *const Overlapped, got: *mut u32, wait: i32) -> i32;
    fn CreateEventW(a: *const c_void, manual: i32, state: i32, name: *const u16) -> H;
    fn DeviceIoControl(h: H, code: u32, i: *const c_void, il: u32, o: *mut c_void, ol: u32, got: *mut u32, ov: *mut Overlapped) -> i32;
    fn GetModuleHandleW(name: *const u16) -> H;
    fn GetProcAddress(module: H, name: *const u8) -> *const c_void;
}
#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtCreateFile(h: *mut H, access: u32, oa: *const ObjectAttributes, ios: *mut IoStatus, alloc: *const i64, attrs: u32, share: u32, disposition: u32, options: u32, ea: *const c_void, ea_len: u32) -> i32;
    fn NtSetInformationFile(h: H, ios: *mut IoStatus, info: *const c_void, len: u32, class: i32) -> i32;
}
type CopyChunk = unsafe extern "system" fn(H, H, H, *mut IoStatus, u32, *const i64, *const i64, *const u32, *const u32, u32) -> i32;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const DELETE: u32 = 0x0001_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const SHARE_ALL: u32 = 7;
const NO_BUFFERING: u32 = 0x2000_0000;
const OVERLAPPED: u32 = 0x4000_0000;
const BACKUP: u32 = 0x0200_0000;
const OPEN_REPARSE: u32 = 0x0020_0000;
const SEQUENTIAL: u32 = 0x0800_0000;
// NtCreateFile dispositions and options.
const FILE_OPEN: u32 = 1;
const FILE_CREATE: u32 = 2;
const O_DIRECTORY: u32 = 0x1;
const O_SEQUENTIAL: u32 = 0x4;
const O_NO_BUFFER: u32 = 0x8;
const O_SYNC: u32 = 0x20;
const O_NON_DIRECTORY: u32 = 0x40;
const O_REPARSE: u32 = 0x0020_0000;
const COPY_NO_BUFFERING: u32 = 0x1000;
const LIMIT: u64 = 4 * 1024 * 1024;

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}
fn last() -> io::Error {
    io::Error::last_os_error()
}
fn nt(status: i32) -> io::Result<()> {
    if status >= 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("status 0x{:08x}", status as u32)))
    }
}

fn open_dir(p: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).share_mode(SHARE_ALL).custom_flags(BACKUP | OPEN_REPARSE).open(p)
}

/// Opens or creates `name` relative to `root`.
fn at(root: &File, name: &str, access: u32, disposition: u32, options: u32) -> io::Result<File> {
    let name: Vec<u16> = name.encode_utf16().collect();
    let us = UnicodeString { length: (name.len() * 2) as u16, maximum: (name.len() * 2) as u16, buffer: name.as_ptr() };
    let oa = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root: root.as_raw_handle(),
        name: &us,
        attributes: 0x40,
        security: null(),
        quality: null(),
    };
    let mut ios = IoStatus { status: 0, information: 0 };
    let mut h: H = null_mut();
    // SAFETY: every pointer addresses a live local for the synchronous call.
    nt(unsafe { NtCreateFile(&mut h, access | SYNCHRONIZE, &oa, &mut ios, null(), 0x80, SHARE_ALL, disposition, options, null(), 0) })?;
    // SAFETY: the call succeeded, so `h` is a new handle that nobody else owns.
    Ok(File::from(unsafe { OwnedHandle::from_raw_handle(h) }))
}

/// Sets what `CopyFileExW` carries over: the time and the attributes.
fn set_basic(f: &File, m: &fs::Metadata) -> io::Result<()> {
    let info = BasicInfo { creation: 0, access: 0, write: m.last_write_time() as i64, change: 0, attributes: m.file_attributes() };
    // SAFETY: class 0 is FileBasicInfo and `info` has its layout.
    if unsafe { SetFileInformationByHandle(f.as_raw_handle(), 0, (&raw const info).cast(), size_of::<BasicInfo>() as u32) } == 0 {
        return Err(last());
    }
    Ok(())
}

struct Aligned(Vec<u8>, usize, usize);
impl Aligned {
    fn new(len: usize) -> Self {
        let v = vec![0u8; len + 4096];
        let off = v.as_ptr().align_offset(4096);
        Self(v, off, len)
    }
    fn ptr(&mut self) -> *mut u8 {
        self.0[self.1..self.1 + self.2].as_mut_ptr()
    }
}

/// Synchronous reads and writes through the cache.
fn copy_buffered(src: &mut File, dst: &mut File, size: u64, chunk: usize, buf: &mut Vec<u8>) -> io::Result<()> {
    let want = (size as usize).clamp(1, chunk);
    if buf.len() < want {
        buf.resize(want, 0);
    }
    let mut left = size;
    while left > 0 {
        let n = src.read(&mut buf[..want.min(left as usize)])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        dst.write_all(&buf[..n])?;
        left -= n as u64;
    }
    Ok(())
}

/// Unbuffered overlapped copy with `depth` buffers of `chunk` bytes.
fn copy_overlapped(src: &File, dst: &File, size: u64, chunk: usize, depth: usize) -> io::Result<()> {
    struct Slot {
        buf: Aligned,
        ov: Box<Overlapped>,
        state: u8, // 0 idle, 1 reading, 2 writing
        pos: u64,
        _event: OwnedHandle,
    }
    let start = |ov: &mut Overlapped, pos: u64| {
        ov.internal = 0;
        ov.internal_high = 0;
        ov.offset = pos as u32;
        ov.offset_high = (pos >> 32) as u32;
    };
    let pending = |ok: i32| if ok != 0 || last().raw_os_error() == Some(997) { Ok(()) } else { Err(last()) };
    dst.set_len(size)?;
    let mut slots = Vec::new();
    for _ in 0..depth {
        // SAFETY: creates an unnamed manual-reset event that the slot owns.
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(last());
        }
        slots.push(Slot {
            buf: Aligned::new(chunk),
            ov: Box::new(Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, event }),
            state: 0,
            pos: 0,
            // SAFETY: the event was just created and has no other owner.
            _event: unsafe { OwnedHandle::from_raw_handle(event) },
        });
    }
    let (mut next, mut busy) = (0u64, 0usize);
    loop {
        for s in &mut slots {
            if s.state != 0 {
                let h = if s.state == 1 { src } else { dst };
                let mut got = 0u32;
                // SAFETY: the operation of this slot uses this OVERLAPPED; the call waits for it.
                if unsafe { GetOverlappedResult(h.as_raw_handle(), &*s.ov, &mut got, 1) } == 0 {
                    return Err(last());
                }
                if s.state == 1 {
                    start(&mut s.ov, s.pos);
                    let n = (got as usize).next_multiple_of(4096) as u32;
                    // SAFETY: the buffer holds `chunk` bytes and lives until the slot is waited for.
                    pending(unsafe { WriteFile(dst.as_raw_handle(), s.buf.ptr(), n, null_mut(), &mut *s.ov) })?;
                    s.state = 2;
                    continue;
                }
                s.state = 0;
                busy -= 1;
            }
            if next < size {
                s.pos = next;
                next += chunk as u64;
                start(&mut s.ov, s.pos);
                // SAFETY: as for the write above.
                pending(unsafe { ReadFile(src.as_raw_handle(), s.buf.ptr(), chunk as u32, null_mut(), &mut *s.ov) })?;
                s.state = 1;
                busy += 1;
            }
        }
        if busy == 0 {
            break;
        }
    }
    dst.set_len(size)
}

fn copy_chunk_fn() -> Option<CopyChunk> {
    let name: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
    // SAFETY: both names end in NUL; ntdll is always loaded.
    let p = unsafe { GetProcAddress(GetModuleHandleW(name.as_ptr()), c"NtCopyFileChunk".as_ptr().cast()) };
    // SAFETY: the documented signature of NtCopyFileChunk.
    (!p.is_null()).then(|| unsafe { std::mem::transmute::<*const c_void, CopyChunk>(p) })
}

fn copy_kernel(f: CopyChunk, src: &File, dst: &File, size: u64, chunk: u64) -> io::Result<()> {
    let mut pos = 0i64;
    while (pos as u64) < size {
        let n = chunk.min(size - pos as u64);
        let mut ios = IoStatus { status: 0, information: 0 };
        // SAFETY: both handles are open and synchronous; the locals outlive the call.
        nt(unsafe { f(src.as_raw_handle(), dst.as_raw_handle(), null_mut(), &mut ios, n as u32, &pos, &pos, null(), null(), 0) })?;
        if ios.information == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        pos += ios.information as i64;
    }
    Ok(())
}

fn clone_range(src: &File, dst: &File, size: u64, cluster: u64) -> io::Result<()> {
    let aligned = size.next_multiple_of(cluster);
    dst.set_len(aligned)?;
    let e = Extents { source: src.as_raw_handle(), source_offset: 0, target_offset: 0, count: aligned as i64 };
    let mut got = 0;
    // SAFETY: FSCTL_DUPLICATE_EXTENTS_TO_FILE with its input structure, synchronous.
    if unsafe { DeviceIoControl(dst.as_raw_handle(), 0x0009_8344, (&raw const e).cast(), size_of::<Extents>() as u32, null_mut(), 0, &mut got, null_mut()) } == 0 {
        return Err(last());
    }
    dst.set_len(size)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum V {
    CopyFileEx,
    CopyFileExAgain,
    HandleBuffered,
    HandleOverlapped(usize),
    HandleKernel,
    HandleKernelUnbuffered,
    ClonePath,
    CloneHandle,
}

fn one(v: V, src: &Path, dir: &Path, held: &File, name: &str, buf: &mut Vec<u8>, flush: bool) -> io::Result<()> {
    let dst = dir.join(name);
    let access = GENERIC_READ | GENERIC_WRITE;
    let keep;
    match v {
        V::CopyFileEx | V::CopyFileExAgain => {
            let size = fs::metadata(src)?.len();
            let flags = if size > LIMIT { COPY_NO_BUFFERING } else { 0 };
            // SAFETY: both names end in NUL and outlive the call.
            if unsafe { CopyFileExW(wide(src).as_ptr(), wide(&dst).as_ptr(), null(), null(), null_mut(), flags) } == 0 {
                return Err(last());
            }
            fs::metadata(&dst)?;
            if !flush {
                return Ok(());
            }
            keep = OpenOptions::new().write(true).open(&dst)?;
        }
        V::ClonePath => {
            let s = File::open(src)?;
            let m = s.metadata()?;
            keep = OpenOptions::new().read(true).write(true).create(true).truncate(true).share_mode(0).open(&dst)?;
            clone_range(&s, &keep, m.len(), 4096)?;
            set_basic(&keep, &m)?;
        }
        V::CloneHandle => {
            let s = File::open(src)?;
            let m = s.metadata()?;
            keep = at(held, name, access, FILE_CREATE, O_SYNC | O_NON_DIRECTORY)?;
            clone_range(&s, &keep, m.len(), 4096)?;
            set_basic(&keep, &m)?;
        }
        V::HandleBuffered => {
            let mut s = OpenOptions::new().read(true).custom_flags(SEQUENTIAL).open(src)?;
            let m = s.metadata()?;
            let mut d = at(held, name, access, FILE_CREATE, O_SYNC | O_NON_DIRECTORY | O_SEQUENTIAL)?;
            copy_buffered(&mut s, &mut d, m.len(), 1 << 20, buf)?;
            set_basic(&d, &m)?;
            keep = d;
        }
        V::HandleOverlapped(depth) => {
            let s = OpenOptions::new().read(true).custom_flags(NO_BUFFERING | OVERLAPPED).open(src)?;
            let m = s.metadata()?;
            keep = at(held, name, access, FILE_CREATE, O_NON_DIRECTORY | O_NO_BUFFER)?;
            copy_overlapped(&s, &keep, m.len(), 1 << 20, depth)?;
            set_basic(&keep, &m)?;
        }
        V::HandleKernel | V::HandleKernelUnbuffered => {
            let f = copy_chunk_fn().ok_or_else(|| io::Error::other("no NtCopyFileChunk"))?;
            let raw = v == V::HandleKernelUnbuffered;
            let s = OpenOptions::new().read(true).custom_flags(if raw { NO_BUFFERING } else { SEQUENTIAL }).open(src)?;
            let m = s.metadata()?;
            keep = at(held, name, access, FILE_CREATE, O_SYNC | O_NON_DIRECTORY | if raw { O_NO_BUFFER } else { O_SEQUENTIAL })?;
            copy_kernel(f, &s, &keep, m.len(), 1 << 20)?;
            set_basic(&keep, &m)?;
        }
    }
    if flush {
        keep.sync_all()?;
    }
    Ok(())
}

fn fill(path: &Path, size: u64, seed: u64) -> io::Result<()> {
    let mut f = File::create(path)?;
    let mut x = seed | 1;
    let mut block = vec![0u8; 1 << 20];
    let mut left = size;
    while left > 0 {
        for w in block.chunks_exact_mut(8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            w.copy_from_slice(&x.to_le_bytes());
        }
        let n = left.min(1 << 20) as usize;
        f.write_all(&block[..n])?;
        left -= n as u64;
    }
    f.sync_all()
}

fn same(a: &Path, b: &Path) -> io::Result<bool> {
    let (mut a, mut b) = (File::open(a)?, File::open(b)?);
    let (mut x, mut y) = (vec![0; 1 << 20], vec![0; 1 << 20]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            return Ok(b.read(&mut y)? == 0);
        }
        if b.read_exact(&mut y[..n]).is_err() || x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

/// Writes everything the volume still holds in memory, outside the timing.
fn settle(volume: &str) -> io::Result<()> {
    OpenOptions::new().read(true).write(true).share_mode(SHARE_ALL).open(volume)?.sync_all()
}

/// Opening a file without buffering drops its pages from the cache.
fn forget(p: &Path) -> io::Result<()> {
    OpenOptions::new().read(true).custom_flags(NO_BUFFERING).open(p).map(drop)
}

/// `volume` is a name such as `\\\\.\\D:`. Each variant follows each other one
/// equally often (Williams design), so that no neighbour favours one of them.
fn copy_table(root: &Path, volume: &str, kind: &str) -> io::Result<()> {
    let all = match kind {
        "big" => vec![V::CopyFileEx, V::HandleBuffered],
        _ => vec![V::CopyFileEx, V::HandleBuffered, V::HandleKernel, V::CopyFileExAgain],
    };
    let sizes: &[(u64, usize, bool, bool, usize)] = match kind {
        "big" => &[(20 << 30, 1, true, false, 1)],
        _ => &[
            (1 << 10, 1000, false, false, 2),
            (64 << 10, 1000, false, false, 2),
            (1 << 20, 100, false, false, 2),
            ((8 << 20) + 5, 20, true, false, 2),
            (1 << 30, 1, true, false, 1),
            (1 << 30, 1, true, true, 1),
        ],
    };
    let n = all.len();
    println!("size\tfiles\tsource\tflush\tvariant\tmedian_ms\tmin_ms\tmax_ms\tratio_median\tratio_low\tratio_high");
    for &(size, count, cold, flush, squares) in sizes {
        let base = root.join(format!("s{size}-{count}-{cold}-{flush}"));
        fs::create_dir_all(base.join("src"))?;
        let names: Vec<String> = (0..count).map(|i| format!("file{i:05}.dat")).collect();
        for (i, name) in names.iter().enumerate() {
            fill(&base.join("src").join(name), size, 77 + i as u64)?;
        }
        let mut buf = Vec::new();
        let mut times = vec![Vec::new(); n];
        // Round 0 warms up and compares the content.
        for round in 0..=squares * n {
            for k in 0..n {
                let step = if k % 2 == 1 { k.div_ceil(2) } else { n - k / 2 };
                let which = (step + round) % n;
                let dir = base.join(format!("d{round}-{k}"));
                fs::create_dir(&dir)?;
                let held = open_dir(&dir)?;
                for name in &names {
                    let source = base.join("src").join(name);
                    if cold {
                        forget(&source)?;
                    } else {
                        fs::read(&source)?;
                    }
                }
                settle(volume)?;
                let t = Instant::now();
                for name in &names {
                    one(all[which], &base.join("src").join(name), &dir, &held, name, &mut buf, flush)?;
                }
                let ms = t.elapsed().as_secs_f64() * 1e3;
                if round > 0 {
                    times[which].push(ms);
                } else {
                    for name in &names {
                        assert!(same(&base.join("src").join(name), &dir.join(name))?, "{:?} {name} differs", all[which]);
                    }
                }
                drop(held);
                fs::remove_dir_all(&dir)?;
            }
        }
        let quart = |mut l: Vec<f64>| {
            l.sort_by(f64::total_cmp);
            (l[l.len() / 2], l[0], l[l.len() - 1], l[l.len() / 4], l[l.len() * 3 / 4])
        };
        for (v, l) in all.iter().zip(&times) {
            let (m, lo, hi, ..) = quart(l.clone());
            let ratios = l.iter().zip(&times[0]).map(|(a, b)| a / b).collect();
            let (r, _, _, q1, q3) = quart(ratios);
            println!("{size}\t{count}\t{}\t{flush}\t{v:?}\t{m:.1}\t{lo:.1}\t{hi:.1}\t{r:.3}\t{q1:.3}\t{q3:.3}", if cold { "cold" } else { "cached" });
        }
        fs::remove_dir_all(&base)?;
    }
    Ok(())
}

/// Buffer of FILE_RENAME_INFORMATION / FILE_LINK_INFORMATION with a root handle.
fn named_info(root: &File, name: &str) -> Vec<u64> {
    let name: Vec<u16> = name.encode_utf16().collect();
    let mut b = vec![0u8; 20 + name.len() * 2];
    b[8..16].copy_from_slice(&(root.as_raw_handle() as u64).to_le_bytes());
    b[16..20].copy_from_slice(&((name.len() * 2) as u32).to_le_bytes());
    for (i, u) in name.iter().enumerate() {
        b[20 + i * 2..22 + i * 2].copy_from_slice(&u.to_le_bytes());
    }
    b.resize(b.len().next_multiple_of(8).max(24), 0);
    b.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect()
}
fn set_named(f: &File, root: &File, name: &str, class: i32) -> io::Result<()> {
    let info = named_info(root, name);
    let mut ios = IoStatus { status: 0, information: 0 };
    let len = (20 + name.encode_utf16().count() * 2).max(24) as u32;
    // SAFETY: `info` is an aligned buffer of at least `len` bytes with the documented layout.
    nt(unsafe { NtSetInformationFile(f.as_raw_handle(), &mut ios, info.as_ptr().cast(), len, class) })
}

fn junction_data(target: &Path) -> Vec<u8> {
    let print: Vec<u16> = target.as_os_str().encode_wide().collect();
    let subst: Vec<u16> = "\\??\\".encode_utf16().chain(print.iter().copied()).collect();
    let (s, p) = (subst.len() * 2, print.len() * 2);
    let mut b = Vec::new();
    b.extend(0xA000_0003u32.to_le_bytes());
    for v in [8 + s + 2 + p + 2, 0, 0, s, s + 2, p] {
        b.extend((v as u16).to_le_bytes());
    }
    for u in subst.iter().chain(&[0]).chain(&print).chain(&[0]) {
        b.extend(u.to_le_bytes());
    }
    b
}
fn set_junction(dir: &File, target: &Path) -> io::Result<()> {
    let b = junction_data(target);
    let mut got = 0;
    // SAFETY: FSCTL_SET_REPARSE_POINT with a complete buffer, synchronous.
    if unsafe { DeviceIoControl(dir.as_raw_handle(), 0x0009_00A4, b.as_ptr().cast(), b.len() as u32, null_mut(), 0, &mut got, null_mut()) } == 0 {
        return Err(last());
    }
    Ok(())
}

fn list_by_handle(d: &File, class: i32, name_at: usize, len_at: usize) -> io::Result<Vec<String>> {
    let mut b = vec![0u64; 8192];
    // SAFETY: the buffer is aligned and its size is passed.
    if unsafe { GetFileInformationByHandleEx(d.as_raw_handle(), class, b.as_mut_ptr().cast(), 65536) } == 0 {
        return Err(last());
    }
    let bytes: Vec<u8> = b.iter().flat_map(|w| w.to_le_bytes()).collect();
    let word = |p: usize| u32::from_le_bytes(bytes[p..p + 4].try_into().unwrap()) as usize;
    let (mut at, mut out) = (0, Vec::new());
    loop {
        let n = word(at + len_at);
        let u: Vec<u16> = bytes[at + name_at..at + name_at + n].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        out.push(String::from_utf16_lossy(&u));
        if word(at) == 0 {
            return Ok(out);
        }
        at += word(at);
    }
}

fn names(p: &Path) -> String {
    let mut v: Vec<String> = fs::read_dir(p).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
    v.sort();
    format!("{v:?}")
}

/// Runs every operation relative to a held directory: as it is, after the empty
/// directory became a junction in place, and after it was moved and a junction
/// took its name.
fn probe(root: &Path) -> io::Result<()> {
    let ops = ["is it a link", "is it a link, attributes only", "reopen by empty name", "create", "mkdir", "rename in", "link in", "junction", "delete", "read dir", "times", "named stream", "list streams", "handle rename Win32"];
    println!("state\toperation\tresult\toutside\theld directory");
    for state in ["plain", "junction in place", "moved"] {
        for (i, op) in ops.iter().enumerate() {
            let base = root.join(format!("{}-{i}", &state[..2]));
            let (p, out, a) = (base.join("p"), base.join("out"), base.join("p").join("a"));
            fs::create_dir_all(&a)?;
            fs::create_dir(&out)?;
            fs::write(base.join("tmp"), b"new")?;
            fs::write(out.join("keep"), b"outside")?;
            let filled = state != "junction in place";
            if filled {
                fs::write(a.join("keep"), b"inside")?;
            }
            let held = open_dir(&a)?;
            let light = OpenOptions::new().access_mode(0x80).share_mode(SHARE_ALL).custom_flags(BACKUP).open(&a)?;
            let mut now = a.clone();
            if state == "junction in place" {
                let w = OpenOptions::new().access_mode(0x100).share_mode(SHARE_ALL).custom_flags(BACKUP | OPEN_REPARSE).open(&a)?;
                set_junction(&w, &out)?;
            } else if state == "moved" {
                now = p.join("aside");
                fs::rename(&a, &now)?;
                fs::create_dir(&a)?;
                let w = OpenOptions::new().access_mode(0x100).share_mode(SHARE_ALL).custom_flags(BACKUP | OPEN_REPARSE).open(&a)?;
                set_junction(&w, &out)?;
            }
            let sync = O_SYNC | O_REPARSE;
            let source = || OpenOptions::new().access_mode(DELETE | SYNCHRONIZE | 0x180).share_mode(SHARE_ALL).open(base.join("tmp"));
            let result: io::Result<String> = (|| match *op {
                "is it a link" => held.metadata().map(|m| format!("is_symlink={} is_dir={}", m.is_symlink(), m.is_dir())),
                "is it a link, attributes only" => light.metadata().map(|m| format!("is_symlink={} is_dir={}; create: {:?}", m.is_symlink(), m.is_dir(), at(&light, "new", GENERIC_WRITE, FILE_CREATE, sync | O_NON_DIRECTORY).map(drop).map_err(|e| e.to_string()))),
                "reopen by empty name" => list_by_handle(&at(&light, "", 0x1, FILE_OPEN, sync | O_DIRECTORY)?, 10, 104, 60).map(|v| format!("{v:?}")),
                "create" => at(&held, "new", GENERIC_WRITE, FILE_CREATE, sync | O_NON_DIRECTORY).map(|_| "ok".into()),
                "mkdir" => at(&held, "new", 0x100, FILE_CREATE, sync | O_DIRECTORY).map(|_| "ok".into()),
                "rename in" => set_named(&source()?, &held, "new", 10).map(|()| "ok".into()),
                "link in" => set_named(&source()?, &held, "new", 11).map(|()| "ok".into()),
                "junction" => {
                    let d = at(&held, "new", 0x100, FILE_CREATE, sync | O_DIRECTORY)?;
                    set_junction(&d, &out).map(|()| "ok".into())
                }
                "delete" => {
                    let f = at(&held, "keep", DELETE, FILE_OPEN, sync)?;
                    let flags = 0x1u32 | 0x2 | 0x10;
                    // SAFETY: class 21 is FileDispositionInfoEx, one u32 of flags.
                    if unsafe { SetFileInformationByHandle(f.as_raw_handle(), 21, (&raw const flags).cast(), 4) } != 0 {
                        return Ok("ok".into());
                    }
                    let first = last();
                    let old = 1u8;
                    // SAFETY: class 4 is FileDispositionInfo, one byte.
                    if unsafe { SetFileInformationByHandle(f.as_raw_handle(), 4, (&raw const old).cast(), 1) } == 0 {
                        return Err(last());
                    }
                    drop(f);
                    Ok(format!("ok with the older form, after {first}; name taken again: {:?}", at(&held, "keep", GENERIC_WRITE, FILE_CREATE, sync).map(drop).map_err(|e| e.to_string())))
                }
                // FileIdBothDirectoryInfo (10): name length at 60, name at 104.
                "read dir" => list_by_handle(&held, 10, 104, 60).map(|v| format!("{v:?}")),
                "times" => {
                    let f = at(&held, "keep", 0x100, FILE_OPEN, sync)?;
                    set_basic(&f, &fs::metadata(base.join("tmp"))?).map(|()| "ok".into())
                }
                "named stream" => {
                    let f = at(&held, "keep", GENERIC_READ, FILE_OPEN, sync)?;
                    at(&f, ":extra", GENERIC_WRITE, FILE_CREATE, O_SYNC | O_NON_DIRECTORY).map(|_| "ok".into())
                }
                // FileStreamInfo (7): name length at 4, name at 24.
                "list streams" => list_by_handle(&at(&held, "keep", GENERIC_READ, FILE_OPEN, sync)?, 7, 24, 4).map(|v| format!("{v:?}")),
                _ => {
                    let info = named_info(&held, "new");
                    // SAFETY: class 3 is FileRenameInfo; the buffer has its layout.
                    if unsafe { SetFileInformationByHandle(source()?.as_raw_handle(), 3, info.as_ptr().cast(), 26) } == 0 {
                        return Err(last());
                    }
                    Ok("ok".into())
                }
            })();
            let result = result.unwrap_or_else(|e| format!("FAILED {e}"));
            let inside = if state == "junction in place" { "(link)".into() } else { names(&now) };
            println!("{state}\t{op}\t{result}\t{}\t{inside}", names(&out));
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let dir = PathBuf::from(&args[2]);
    fs::create_dir_all(&dir)?;
    println!("NtCopyFileChunk present: {}", copy_chunk_fn().is_some());
    match args[1].as_str() {
        "probe" => probe(&dir),
        _ => copy_table(&dir, &args[3], &args[4]),
    }
}
