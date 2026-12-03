//! Frame-registration shims for `x86_64-pc-windows-gnu` builds.
//!
//! Rust's GNU startup object (`rsbegin.o`) calls the legacy libgcc entry
//! points `___register_frame_info` and `___deregister_frame_info` when DWARF
//! unwind data is present. Some Windows GNU toolchains (for example the one
//! `cargo-zigbuild` uses) do not provide them, so the link fails. This module
//! defines both symbols and forwards each call to the modern
//! `__register_frame_info` / `__deregister_frame_info` in whichever of
//! libgcc or libunwind is loaded. The target is resolved on first use and
//! cached. If neither library is present the call does nothing, which is
//! correct because the hooks matter only while DWARF unwinding is active.
//!
//! The root binary calls `force_link` from `main()` so the linker keeps
//! the object that defines the symbols. On every other target `force_link`
//! is an empty `const fn`.

#[cfg(all(target_os = "windows", target_env = "gnu"))]
mod shim {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress, LoadLibraryA};
    use windows::core::PCSTR;

    type RegisterFrameInfo = unsafe extern "C" fn(eh_frame: *const u8, object: *mut c_void);
    type DeregisterFrameInfo = unsafe extern "C" fn(eh_frame: *const u8);

    const UNRESOLVED: usize = 0;
    const MISSING: usize = 1;

    static REGISTER_FRAME_INFO: AtomicUsize = AtomicUsize::new(UNRESOLVED);
    static DEREGISTER_FRAME_INFO: AtomicUsize = AtomicUsize::new(UNRESOLVED);

    const LIBRARIES: [&[u8]; 4] = [
        b"libgcc_s_seh-1.dll\0",
        b"libgcc_s_sjlj-1.dll\0",
        b"libgcc_s_dw2-1.dll\0",
        b"libunwind.dll\0",
    ];

    const SYM_REGISTER: &[u8] = b"__register_frame_info\0";
    const SYM_DEREGISTER: &[u8] = b"__deregister_frame_info\0";

    /// Returns the cached address of `symbol`, resolving it on first use.
    ///
    /// Racing first callers resolve independently and store the same
    /// address, so the cache needs no lock.
    fn cached_address(cache: &AtomicUsize, symbol: &'static [u8]) -> Option<usize> {
        let mut state = cache.load(Ordering::Acquire);
        if state == UNRESOLVED {
            state = resolve(symbol).unwrap_or(MISSING);
            cache.store(state, Ordering::Release);
        }
        (state != MISSING).then_some(state)
    }

    /// Looks `symbol` up in the first candidate library that exports it.
    fn resolve(symbol: &'static [u8]) -> Option<usize> {
        LIBRARIES.iter().find_map(|library| lookup(library, symbol))
    }

    #[allow(unsafe_code)]
    fn lookup(library: &'static [u8], symbol: &'static [u8]) -> Option<usize> {
        let library = PCSTR(library.as_ptr());
        // SAFETY: `library` and `symbol` point at static NUL-terminated byte
        // literals. GetModuleHandleA and LoadLibraryA only read the name;
        // a module returned by LoadLibraryA stays loaded for the life of the
        // process, so the address GetProcAddress returns stays valid.
        unsafe {
            let module = GetModuleHandleA(library)
                .or_else(|_| LoadLibraryA(library))
                .ok()?;
            GetProcAddress(module, PCSTR(symbol.as_ptr())).map(|f| f as usize)
        }
    }

    /// Forwards `rsbegin.o`'s frame-registration hook to libgcc or libunwind.
    ///
    /// # Safety
    ///
    /// Called by the C runtime with the arguments `__register_frame_info`
    /// expects; they are passed through unchanged.
    #[unsafe(no_mangle)]
    #[allow(unsafe_code)]
    pub unsafe extern "C" fn ___register_frame_info(eh_frame: *const u8, object: *mut c_void) {
        if let Some(address) = cached_address(&REGISTER_FRAME_INFO, SYM_REGISTER) {
            // SAFETY: `address` is the export `__register_frame_info`, whose C
            // signature is `RegisterFrameInfo`; the caller's arguments are
            // forwarded unchanged.
            unsafe { std::mem::transmute::<usize, RegisterFrameInfo>(address)(eh_frame, object) }
        }
    }

    /// Forwards `rsbegin.o`'s frame-deregistration hook to libgcc or libunwind.
    ///
    /// # Safety
    ///
    /// Called by the C runtime with the argument `__deregister_frame_info`
    /// expects; it is passed through unchanged.
    #[unsafe(no_mangle)]
    #[allow(unsafe_code)]
    pub unsafe extern "C" fn ___deregister_frame_info(eh_frame: *const u8) {
        if let Some(address) = cached_address(&DEREGISTER_FRAME_INFO, SYM_DEREGISTER) {
            // SAFETY: `address` is the export `__deregister_frame_info`, whose
            // C signature is `DeregisterFrameInfo`; the caller's argument is
            // forwarded unchanged.
            unsafe { std::mem::transmute::<usize, DeregisterFrameInfo>(address)(eh_frame) }
        }
    }
}

/// Keeps the frame-registration shims linked into the final binary.
///
/// Call it once from `main()`. It does nothing at run time.
#[inline(never)]
pub fn force_link() {
    #[cfg(all(target_os = "windows", target_env = "gnu"))]
    std::hint::black_box(shim::___register_frame_info as *const ());
}

#[cfg(test)]
mod tests {
    use super::force_link;

    #[test]
    fn force_link_has_no_observable_effect() {
        force_link();
        force_link();
    }
}
