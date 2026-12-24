//! Temporary measurement: symlinks made through a handle without the privilege,
//! and our own renames and deletes while a directory is held. Not for master.
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileTypeExt, OpenOptionsExt, symlink_file};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

type H = *mut c_void;

#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    fn DeviceIoControl(h: H, code: u32, i: *const c_void, il: u32, o: *mut c_void, ol: u32, got: *mut u32, ov: *mut c_void) -> i32;
    fn GetCurrentProcess() -> H;
    fn CreateSymbolicLinkW(link: *const u16, target: *const u16, flags: u32) -> u8;
}
#[link(name = "advapi32", kind = "raw-dylib")]
unsafe extern "system" {
    fn OpenProcessToken(p: H, access: u32, token: *mut H) -> i32;
    fn CreateRestrictedToken(t: H, flags: u32, n: u32, a: *const c_void, m: u32, b: *const c_void, k: u32, c: *const c_void, out: *mut H) -> i32;
    fn ImpersonateLoggedOnUser(t: H) -> i32;
    fn RevertToSelf() -> i32;
    fn DuplicateTokenEx(t: H, access: u32, a: *const c_void, level: i32, kind: i32, out: *mut H) -> i32;
    fn LookupPrivilegeValueW(system: *const u16, name: *const u16, luid: *mut [u32; 2]) -> i32;
    fn AdjustTokenPrivileges(t: H, off: i32, new: *const [u32; 4], len: u32, old: *mut c_void, got: *mut u32) -> i32;
    fn SetThreadToken(thread: *const H, t: H) -> i32;
}

const BACKUP: u32 = 0x0200_0000;
const REPARSE: u32 = 0x0020_0000;

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// A relative symlink through FSCTL_SET_REPARSE_POINT on a new entry.
fn link_by_handle(link: &Path, target: &str, dir: bool) -> io::Result<()> {
    if dir {
        fs::create_dir(link)?;
    } else {
        File::create_new(link)?;
    }
    let f = OpenOptions::new().access_mode(0x100).custom_flags(BACKUP | REPARSE).open(link)?;
    let t: Vec<u8> = target.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let n = t.len() as u16;
    let mut b = Vec::new();
    b.extend(0xA000_000Cu32.to_le_bytes());
    for v in [12 + 2 * n, 0, n, n, 0, n] {
        b.extend(v.to_le_bytes());
    }
    b.extend(1u32.to_le_bytes()); // SYMLINK_FLAG_RELATIVE
    b.extend(&t);
    b.extend(&t);
    let mut got = 0;
    // SAFETY: a complete symlink reparse buffer, synchronous call.
    if unsafe { DeviceIoControl(f.as_raw_handle(), 0x0009_00A4, b.as_ptr().cast(), b.len() as u32, null_mut(), 0, &mut got, null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn link_by_path(link: &Path, target: &str, flags: u32) -> io::Result<()> {
    let target = wide(Path::new(target));
    // SAFETY: both names end in NUL.
    if unsafe { CreateSymbolicLinkW(wide(link).as_ptr(), target.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn show(name: &str, r: io::Result<()>) {
    println!("{name}\t{}", r.map_or_else(|e| format!("FAILED {e}"), |()| "ok".into()));
}

fn symlinks(root: &Path, who: &str) -> io::Result<()> {
    let d = root.join(who.replace([' ', ','], "-"));
    fs::create_dir_all(&d)?;
    fs::write(d.join("t"), b"target")?;
    show(&format!("{who}: CreateSymbolicLinkW"), link_by_path(&d.join("a"), "t", 0));
    show(&format!("{who}: CreateSymbolicLinkW, unprivileged flag"), link_by_path(&d.join("b"), "t", 2));
    show(&format!("{who}: file symlink by handle"), link_by_handle(&d.join("c"), "t", false));
    show(&format!("{who}: directory symlink by handle"), link_by_handle(&d.join("e"), ".", true));
    for n in ["c", "e"] {
        println!("{who}: {n} reads back {:?}, type link={:?}", fs::read_link(d.join(n)).ok(), fs::symlink_metadata(d.join(n)).map(|m| (m.is_symlink(), m.file_type().is_symlink_dir())).ok());
    }
    println!("{who}: through c: {:?}", fs::read(d.join("c")).map(|v| v.len()).map_err(|e| e.to_string()));
    Ok(())
}

fn held(root: &Path) -> io::Result<()> {
    let open = |p: &Path| OpenOptions::new().read(true).share_mode(7).custom_flags(BACKUP | REPARSE).open(p);
    let fresh = |n: &str| -> io::Result<PathBuf> {
        let b = root.join(n);
        fs::create_dir_all(b.join("p").join("a"))?;
        fs::create_dir(b.join("bk"))?;
        fs::write(b.join("tmp"), b"new")?;
        Ok(b)
    };
    let b = fresh("file")?;
    let h = open(&b.join("p").join("a"))?;
    show("held p\\a: remove it", fs::remove_dir(b.join("p").join("a")));
    show("held p\\a: then a file takes the name", fs::rename(b.join("tmp"), b.join("p").join("a")));
    drop(h);
    let b = fresh("link")?;
    let h = open(&b.join("p").join("a"))?;
    show("held p\\a: remove it (2)", fs::remove_dir(b.join("p").join("a")));
    show("held p\\a: then a symlink takes the name", symlink_file("x", b.join("p").join("a")));
    show("held p\\a: then remove p", fs::remove_file(b.join("p").join("a")).and_then(|()| fs::remove_dir(b.join("p"))));
    drop(h);
    let b = fresh("back")?;
    let h = open(&b.join("p").join("a"))?;
    show("held p\\a: rename it to bk\\a", fs::rename(b.join("p").join("a"), b.join("bk").join("a")));
    drop(h);
    let b = fresh("parent")?;
    let h = open(&b.join("p").join("a"))?;
    show("held p\\a: rename p to bk\\p", fs::rename(b.join("p"), b.join("bk").join("p")));
    drop(h);
    show("released: rename p to bk\\p", fs::rename(b.join("p"), b.join("bk").join("p")));
    let b = fresh("all")?;
    let hp = open(&b.join("p"))?;
    let h = open(&b.join("p").join("a"))?;
    show("held p and p\\a: remove_dir_all p", fs::remove_dir_all(b.join("p")));
    show("held p and p\\a: then a directory takes the name", fs::create_dir(b.join("p")));
    drop((h, hp));
    Ok(())
}

/// Runs `action` with a copy of the process token on this thread; the symlink
/// privilege is switched on in the copy when `on` is set.
fn with_copy(on: bool, action: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let (mut t, mut copy, mut luid) = (null_mut(), null_mut(), [0u32; 2]);
    let name = wide(Path::new("SeCreateSymbolicLinkPrivilege"));
    // SAFETY: plain token calls on live locals. 2 and 2 are SecurityImpersonation
    // and TokenImpersonation; the array is TOKEN_PRIVILEGES with one entry.
    let ok = unsafe {
        OpenProcessToken(GetCurrentProcess(), 0x2, &mut t) != 0
            && DuplicateTokenEx(t, 0x8 | 0x20 | 0x4, null(), 2, 2, &mut copy) != 0
            && LookupPrivilegeValueW(null(), name.as_ptr(), &mut luid) != 0
            && (!on || AdjustTokenPrivileges(copy, 0, &[1, luid[0], luid[1], 2], 0, null_mut(), null_mut()) != 0)
            && SetThreadToken(null(), copy) != 0
    };
    if !ok {
        return Err(io::Error::last_os_error());
    }
    let result = action();
    // SAFETY: takes the token off this thread again.
    if unsafe { SetThreadToken(null(), null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    result
}

fn main() -> io::Result<()> {
    let root = PathBuf::from(std::env::args().nth(1).expect("directory"));
    fs::create_dir_all(&root)?;
    held(&root.join("held"))?;
    symlinks(&root, "administrator")?;
    with_copy(false, || symlinks(&root, "copied token"))?;
    with_copy(true, || symlinks(&root, "copied token, privilege on"))?;
    symlinks(&root, "administrator again")?;
    let (mut t, mut r) = (null_mut(), null_mut());
    // SAFETY: plain token calls on live locals; 1 is DISABLE_MAX_PRIVILEGE.
    let ok = unsafe {
        OpenProcessToken(GetCurrentProcess(), 0x000F_01FF, &mut t) != 0
            && CreateRestrictedToken(t, 1, 0, null(), 0, null(), 0, null(), &mut r) != 0
            && ImpersonateLoggedOnUser(r) != 0
    };
    if !ok {
        return Err(io::Error::last_os_error());
    }
    symlinks(&root, "no privilege")?;
    // SAFETY: ends the impersonation started above.
    unsafe { RevertToSelf() };
    Ok(())
}
