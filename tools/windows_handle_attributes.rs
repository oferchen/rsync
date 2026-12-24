//! Temporary measurement: attributes, times, ACLs and named streams through a
//! handle, next to the calls by path. Not for master.
use std::ffi::{OsStr, c_void};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::{Duration, SystemTime};

type H = *mut c_void;

#[repr(C)]
struct Name { len: u16, max: u16, text: *const u16 }
#[repr(C)]
struct Object { len: u32, root: H, name: *const Name, flags: u32, sd: *const c_void, qos: *const c_void }
#[repr(C)]
struct Io { status: isize, info: usize }

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtCreateFile(h: *mut H, access: u32, o: *const Object, io: *mut Io, size: *const i64, attrs: u32, share: u32, disp: u32, opts: u32, ea: *const c_void, eal: u32) -> i32;
    fn RtlNtStatusToDosError(s: i32) -> u32;
}
#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    fn GetFileInformationByHandleEx(h: H, class: i32, b: *mut c_void, n: u32) -> i32;
    fn SetFileInformationByHandle(h: H, class: i32, b: *const c_void, n: u32) -> i32;
}
#[link(name = "advapi32", kind = "raw-dylib")]
unsafe extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(s: *const u16, rev: u32, sd: *mut H, n: *mut u32) -> i32;
    fn ConvertSecurityDescriptorToStringSecurityDescriptorW(sd: H, rev: u32, info: u32, s: *mut *mut u16, n: *mut u32) -> i32;
    fn GetSecurityDescriptorDacl(sd: H, present: *mut i32, acl: *mut H, defaulted: *mut i32) -> i32;
    fn SetSecurityInfo(h: H, kind: i32, info: u32, o: H, g: H, d: H, s: H) -> u32;
    fn SetNamedSecurityInfoW(n: *const u16, kind: i32, info: u32, o: H, g: H, d: H, s: H) -> u32;
    fn GetSecurityInfo(h: H, kind: i32, info: u32, o: *mut H, g: *mut H, d: *mut H, s: *mut H, sd: *mut H) -> u32;
    fn GetNamedSecurityInfoW(n: *const u16, kind: i32, info: u32, o: *mut H, g: *mut H, d: *mut H, s: *mut H, sd: *mut H) -> u32;
}

const READ_ATTR: u32 = 0x80;
const WRITE_ATTR: u32 = 0x100;
const LIST: u32 = 0x1;
const DELETE: u32 = 0x1_0000;
const READ_CONTROL: u32 = 0x2_0000;
const WRITE_DAC: u32 = 0x4_0000;
const SYNC: u32 = 0x10_0000;
const DACL: u32 = 4;
const PROTECTED: u32 = 0x8000_0000;
const UNPROTECTED: u32 = 0x2000_0000;

fn wide(s: &OsStr) -> Vec<u16> { s.encode_wide().chain(Some(0)).collect() }
fn dos(code: u32) -> io::Error { io::Error::from_raw_os_error(code as i32) }

/// Opens (`disp` 1) or creates and truncates (`disp` 5) `name` below `root`.
fn at(root: &File, name: &str, access: u32, disp: u32) -> io::Result<File> {
    let text: Vec<u16> = name.encode_utf16().collect();
    let n = Name { len: text.len() as u16 * 2, max: text.len() as u16 * 2, text: text.as_ptr() };
    let o = Object { len: size_of::<Object>() as u32, root: root.as_raw_handle(), name: &n, flags: 0x40, sd: null(), qos: null() };
    let (mut h, mut io) = (null_mut(), Io { status: 0, info: 0 });
    // SAFETY: all structures live across this synchronous call.
    let s = unsafe { NtCreateFile(&mut h, access | SYNC, &o, &mut io, null(), 0x80, 7, disp, 0x0020_0000 | 0x4000 | 0x20, null(), 0) };
    // SAFETY: the function takes a number; `h` is a new handle on success.
    if s < 0 { return Err(dos(unsafe { RtlNtStatusToDosError(s) })); }
    Ok(unsafe { File::from_raw_handle(h) })
}

fn place(p: &Path) -> io::Result<File> {
    OpenOptions::new().access_mode(READ_ATTR).share_mode(7).custom_flags(0x0200_0000).open(p)
}

fn text(sd: H) -> String {
    let (mut s, mut n) = (null_mut(), 0);
    // SAFETY: `sd` is a valid descriptor; the text is read before it is leaked.
    unsafe {
        if ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, 1, DACL, &mut s, &mut n) == 0 { return "?".into(); }
        String::from_utf16_lossy(std::slice::from_raw_parts(s, n as usize)).trim_end_matches('\0').into()
    }
}
fn acl_of(p: &Path) -> String {
    let mut sd = null_mut();
    // SAFETY: the name ends in NUL; `sd` receives the descriptor.
    let e = unsafe { GetNamedSecurityInfoW(wide(p.as_os_str()).as_ptr(), 1, DACL, null_mut(), null_mut(), null_mut(), null_mut(), &mut sd) };
    if e != 0 { return dos(e).to_string(); }
    text(sd)
}
fn acl_of_handle(f: &File) -> io::Result<String> {
    let mut sd = null_mut();
    // SAFETY: the handle is open; `sd` receives the descriptor.
    let e = unsafe { GetSecurityInfo(f.as_raw_handle(), 1, DACL, null_mut(), null_mut(), null_mut(), null_mut(), &mut sd) };
    if e != 0 { return Err(dos(e)); }
    Ok(text(sd))
}

enum To<'a> { Path(&'a Path), Handle(&'a File) }
fn set_acl(to: To, sddl: &str, flags: u32) -> io::Result<()> {
    let (mut sd, mut d, mut a, mut b) = (null_mut(), null_mut(), 0, 0);
    // SAFETY: live locals; the descriptor is leaked on purpose.
    let e = unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(OsStr::new(sddl)).as_ptr(), 1, &mut sd, null_mut()) == 0
            || GetSecurityDescriptorDacl(sd, &mut a, &mut d, &mut b) == 0 { return Err(io::Error::last_os_error()); }
        match to {
            To::Path(p) => SetNamedSecurityInfoW(wide(p.as_os_str()).as_ptr(), 1, DACL | flags, null_mut(), null_mut(), d, null_mut()),
            To::Handle(f) => SetSecurityInfo(f.as_raw_handle(), 1, DACL | flags, null_mut(), null_mut(), d, null_mut()),
        }
    };
    if e == 0 { Ok(()) } else { Err(dos(e)) }
}

fn show(name: &str, r: io::Result<()>) {
    println!("{name}\t{}", r.map_or_else(|e| format!("FAILED {e}"), |()| "ok".into()));
}

/// `d` with a file and a directory that has a file, all with inherited entries.
fn tree(b: &Path) -> io::Result<PathBuf> {
    let d = b.join("d");
    fs::create_dir_all(d.join("sub"))?;
    fs::write(d.join("f"), b"1")?;
    fs::write(d.join("sub").join("g"), b"1")?;
    Ok(d)
}

fn acls(root: &Path) -> io::Result<()> {
    const DIR: &str = "D:(A;OICI;FA;;;WD)(A;OICI;FR;;;BG)";
    const PLAIN: &str = "D:(A;;FA;;;WD)(A;;FR;;;BG)";
    for (flag, what) in [(0, "plain"), (PROTECTED, "protected"), (UNPROTECTED, "unprotected")] {
        for (sddl, kind) in [(DIR, "inheritable"), (PLAIN, "not inheritable")] {
            let mut seen = Vec::new();
            for (way, access) in [("path", 0), ("dac", 0), ("dac+list", LIST), ("dac+attr", READ_ATTR), ("dac+list+attr", LIST | READ_ATTR)] {
                let b = root.join(format!("acl-{what}-{kind}-{way}").replace([' ', '+'], "_"));
                let d = tree(&b)?;
                let r = if way == "path" { set_acl(To::Path(&d), sddl, flag) } else {
                    at(&place(&b)?, "d", READ_CONTROL | WRITE_DAC | access, 1).and_then(|h| set_acl(To::Handle(&h), sddl, flag))
                };
                let after: Vec<String> = [d.clone(), d.join("f"), d.join("sub"), d.join("sub").join("g")].iter().map(|p| acl_of(p)).collect();
                if way == "path" { println!("ACL dir {what} {kind}: by path {r:?} {after:#?}"); seen = after; continue; }
                println!("ACL dir {what} {kind}: {way} {}\tdir {} f {} sub {} g {}", r.map_or_else(|e| e.to_string(), |()| "ok".into()),
                    after[0] == seen[0], after[1] == seen[1], after[2] == seen[2], after[3] == seen[3]);
                if after != seen { println!("  got {after:#?}"); }
            }
        }
        let b = root.join(format!("aclf-{what}"));
        let d = tree(&b)?;
        let r = set_acl(To::Path(&d.join("f")), PLAIN, flag);
        let one = acl_of(&d.join("f"));
        println!("ACL file {what}: path {r:?} {one}");
        for (n, access) in [("k0", 0), ("k1", READ_ATTR), ("k2", LIST), ("k3", LIST | READ_ATTR), ("k4", 0x1F_01FF & !SYNC)] {
            fs::write(d.join(n), b"1")?;
            let by_path = format!("p{n}");
            fs::write(d.join(&by_path), b"1")?;
            let r1 = set_acl(To::Path(&d.join(&by_path)), PLAIN, flag);
            let h = at(&place(&d)?, n, READ_CONTROL | WRITE_DAC | access, 1)?;
            let r2 = set_acl(To::Handle(&h), PLAIN, flag);
            let (p, q) = (acl_of(&d.join(&by_path)), acl_of(&d.join(n)));
            println!("ACL file {what} access {access:#x}: path {r1:?} handle {r2:?} same {}", p == q);
            if p != q { println!("  path   {p}\n  handle {q}"); }
            println!("  read by handle same as by path {:?}", acl_of_handle(&h).map(|t| t == q));
            // The usual way to open: Win32, by path, with the same access.
            let w = format!("w{n}");
            fs::write(d.join(&w), b"1")?;
            let h = OpenOptions::new().access_mode(READ_CONTROL | WRITE_DAC | access).share_mode(7).custom_flags(0x0200_0000).open(d.join(&w))?;
            let r3 = set_acl(To::Handle(&h), PLAIN, flag);
            println!("  Win32 handle {r3:?} same {}", acl_of(&d.join(&w)) == p);
        }
    }
    // The directory is moved away while its parent is held, a link takes the name.
    let b = root.join("moved");
    let d = tree(&b)?;
    let h = place(&d)?;
    fs::rename(&d, b.join("away"))?;
    fs::create_dir(&d)?;
    fs::write(d.join("f"), b"decoy")?;
    let before = acl_of(&d.join("f"));
    show("moved: ACL of f through the held directory", at(&h, "f", READ_CONTROL | WRITE_DAC, 1).and_then(|f| set_acl(To::Handle(&f), PLAIN, PROTECTED)));
    println!("moved: decoy unchanged {} real changed {}", before == acl_of(&d.join("f")), acl_of(&b.join("away").join("f")).contains(";;;BG"));
    show("moved: ACL of the held directory itself, unprotected", at(&h, "", READ_CONTROL | WRITE_DAC | LIST | READ_ATTR, 1).and_then(|f| set_acl(To::Handle(&f), DIR, UNPROTECTED)));
    println!("moved: dir {} decoy {}", acl_of(&b.join("away")), acl_of(&d));
    Ok(())
}

fn names(f: &File) -> io::Result<Vec<String>> {
    let mut b = vec![0u64; 8192];
    // SAFETY: class 7 is FileStreamInfo; the buffer is aligned and its size passed.
    if unsafe { GetFileInformationByHandleEx(f.as_raw_handle(), 7, b.as_mut_ptr().cast(), 65536) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let u: Vec<u16> = b.iter().flat_map(|w| [0, 16, 32, 48].map(|s| (w >> s) as u16)).collect();
    let long = |i: usize| u[i] as usize | (u[i + 1] as usize) << 16;
    let (mut i, mut found) = (0, Vec::new());
    loop {
        found.push(String::from_utf16_lossy(&u[i + 12..i + 12 + long(i + 2) / 2]));
        match long(i) { 0 => return Ok(found), n => i += n / 2 }
    }
}

fn streams(root: &Path) -> io::Result<()> {
    let b = root.join("streams");
    let d = tree(&b)?;
    let held = place(&d)?;
    for (kind, name) in [("file", "f"), ("directory", "sub"), ("read-only file", "ro")] {
        if name == "ro" {
            fs::write(d.join("ro"), b"1")?;
            let mut p = fs::metadata(d.join("ro"))?.permissions();
            p.set_readonly(true);
            fs::set_permissions(d.join("ro"), p)?;
        }
        let path = |s: &str| { let mut p = d.join(name).into_os_string(); p.push(s); PathBuf::from(p) };
        show(&format!("{kind}: stream by path"), File::create(path(":p:$DATA")).and_then(|mut f| f.write_all(b"p")));
        show(&format!("{kind}: stream by directory handle"), at(&held, &format!("{name}:s:$DATA"), 0x12_0116, 5).and_then(|mut f| f.write_all(b"abc")));
        for (what, access) in [("attributes", READ_ATTR), ("read+write attributes", READ_ATTR | WRITE_ATTR)] {
            let entry = at(&held, name, access, 1)?;
            show(&format!("{kind}: stream by entry handle ({what})"), at(&entry, ":e:$DATA", 0x12_0116, 5).and_then(|mut f| f.write_all(b"entry")));
            println!("{kind}: names {:?}", names(&entry));
            let mut v = String::new();
            show(&format!("{kind}: read by entry handle"), at(&entry, ":e:$DATA", 0x12_0089, 1).and_then(|mut f| f.read_to_string(&mut v).map(|_| ())));
            println!("{kind}: value {v:?}, missing stream: {:?}", at(&entry, ":none:$DATA", 0x12_0089, 1).err().map(|e| e.to_string()));
        }
        let entry = at(&held, name, READ_ATTR, 1)?;
        for class in [21, 4] {
            let s = if class == 21 { ":e:$DATA" } else { ":s:$DATA" };
            show(&format!("{kind}: remove {s} by entry handle, class {class}"), at(&entry, s, DELETE | READ_ATTR, 1).and_then(|f| {
                let flags: u32 = if class == 21 { 3 } else { 1 };
                // SAFETY: class 21 reads one u32, class 4 one byte.
                if unsafe { SetFileInformationByHandle(f.as_raw_handle(), class, (&raw const flags).cast(), if class == 21 { 4 } else { 1 }) } == 0 { return Err(io::Error::last_os_error()); }
                Ok(())
            }));
        }
        println!("{kind}: names after {:?}, entry still there {}", names(&entry), d.join(name).exists());
    }
    Ok(())
}

fn attributes(root: &Path) -> io::Result<()> {
    let b = root.join("attributes");
    let d = tree(&b)?;
    let held = place(&d)?;
    // Only READONLY set, so that clearing it leaves no attribute at all.
    let set = |f: &File, attrs: u32| {
        let mut info = [0u8; 40];
        info[32..36].copy_from_slice(&attrs.to_ne_bytes());
        // SAFETY: class 0 is FileBasicInfo, 40 bytes.
        if unsafe { SetFileInformationByHandle(f.as_raw_handle(), 0, info.as_ptr().cast(), 40) } == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    };
    let look = |n: &str| fs::symlink_metadata(d.join(n)).map(|m| format!("{:#x}", m.file_attributes()));
    for n in ["f", "sub"] {
        let f = at(&held, n, READ_ATTR | WRITE_ATTR, 1)?;
        show(&format!("{n}: only read-only"), set(&f, 1));
        println!("{n}: {:?}", look(n));
        #[allow(clippy::permissions_set_readonly_false)]
        let mut p = f.metadata()?.permissions();
        p.set_readonly(false);
        show(&format!("{n}: std File::set_permissions clears it"), f.set_permissions(p));
        println!("{n}: {:?}", look(n));
        show(&format!("{n}: attribute NORMAL"), set(&f, 0x80));
        println!("{n}: {:?}", look(n));
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        show(&format!("{n}: times"), f.set_times(FileTimes::new().set_modified(t)));
        println!("{n}: time set {:?}", fs::metadata(d.join(n)).and_then(|m| m.modified()).map(|m| m == t));
    }
    let itself = at(&held, "", READ_ATTR | WRITE_ATTR, 1)?;
    let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    show("held directory itself: times", itself.set_times(FileTimes::new().set_modified(t)));
    println!("held directory itself: time set {:?}", fs::metadata(&d).and_then(|m| m.modified()).map(|m| m == t));
    Ok(())
}

fn main() -> io::Result<()> {
    let root = PathBuf::from(std::env::args().nth(1).expect("directory"));
    fs::create_dir_all(&root)?;
    attributes(&root)?;
    streams(&root)?;
    acls(&root)
}
