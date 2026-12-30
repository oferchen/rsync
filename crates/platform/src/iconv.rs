//! Character set conversion with the host's `iconv(3)`.
//!
//! upstream: `rsync.c` `setup_iconv()` and `iconvbufs()` use the same three
//! calls, so the charsets rsync knows, and what each one can store, are those
//! of the host's C library.
//!
//! The C library may load a charset from disk when it is opened. A process
//! that is going to change its root or restrict its own file access must open
//! its charsets first.

/// Why a conversion stopped, as the `errno` of `iconv(3)` tells it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    /// `EILSEQ`: bytes that are not valid in the source charset, or a
    /// character that the target charset does not have.
    Invalid,
    /// `EINVAL`: the input ends in the middle of a character.
    Incomplete,
}

#[cfg(unix)]
impl Fault {
    /// The error that `strerror(errno)` describes after the failed call.
    #[must_use]
    pub fn os_error(self) -> std::io::Error {
        std::io::Error::from_raw_os_error(match self {
            Self::Invalid => libc::EILSEQ,
            Self::Incomplete => libc::EINVAL,
        })
    }
}

/// A conversion that did not reach the end of its input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stopped {
    /// How many input bytes were converted before the bad one.
    pub consumed: usize,
    /// What is wrong with the byte at `consumed`.
    pub fault: Fault,
}

#[cfg(unix)]
pub use descriptor::Iconv;

#[cfg(unix)]
mod descriptor {
    use std::ffi::{CString, c_char, c_int, c_void};
    use std::io;
    use std::ptr;

    use super::{Fault, Stopped};

    /// Room added when a call reports that the output is full. Larger than any
    /// single character, so the next call always makes progress.
    const GROWTH: usize = 64;

    // SAFETY: the signatures are those of POSIX, with `iconv_t` as the pointer
    // it is on every supported Unix. They are declared here because `libc`
    // deprecates its Apple ones for the library they link, and this workspace
    // denies deprecated items.
    #[allow(unsafe_code)]
    #[cfg_attr(target_vendor = "apple", link(name = "iconv"))]
    unsafe extern "C" {
        fn iconv_open(tocode: *const c_char, fromcode: *const c_char) -> *mut c_void;
        fn iconv(
            cd: *mut c_void,
            inbuf: *mut *mut c_char,
            inbytesleft: *mut usize,
            outbuf: *mut *mut c_char,
            outbytesleft: *mut usize,
        ) -> usize;
        fn iconv_close(cd: *mut c_void) -> c_int;
    }

    /// An open conversion from one charset to another.
    ///
    /// The descriptor keeps state between calls, so every call needs `&mut`
    /// and threads that share one need a lock. Dropping it closes it.
    #[derive(Debug)]
    pub struct Iconv {
        descriptor: *mut c_void,
    }

    // SAFETY: a descriptor is heap memory of the C library with no tie to the
    // thread that opened it. `Iconv` is its only owner and every call takes
    // `&mut self`, so moving it to another thread cannot cause a concurrent
    // use. It is deliberately not `Sync`.
    #[allow(unsafe_code)]
    unsafe impl Send for Iconv {}

    impl Iconv {
        /// Opens the conversion from charset `from` to charset `to`.
        ///
        /// # Errors
        ///
        /// Returns the error of `iconv_open(3)` when the host does not know the
        /// pair.
        #[allow(unsafe_code)]
        pub fn open(to: &str, from: &str) -> io::Result<Self> {
            let to = CString::new(to)?;
            let from = CString::new(from)?;
            // SAFETY: both arguments are NUL-terminated and outlive the call.
            // Neither `nix` nor `rustix` wraps any `iconv` function, and `libc`
            // deprecates its Apple declarations, so this module has its own.
            let descriptor = unsafe { iconv_open(to.as_ptr(), from.as_ptr()) };
            // `iconv_open` reports a failure as `(iconv_t)-1`.
            if descriptor.addr() == usize::MAX {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { descriptor })
        }

        /// Forgets the state of an earlier conversion.
        #[allow(unsafe_code)]
        pub fn reset(&mut self) {
            // SAFETY: the descriptor is open for as long as `self` lives, and
            // null buffers ask `iconv` only to return to its initial state.
            unsafe {
                iconv(
                    self.descriptor,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
        }

        /// Converts `input` and appends the result to `output`.
        ///
        /// # Errors
        ///
        /// Returns where and why the conversion stopped. Everything before that
        /// place has been appended.
        pub fn convert(&mut self, input: &[u8], output: &mut Vec<u8>) -> Result<(), Stopped> {
            // musl stores `*` for a character that the target charset does not
            // have and only counts it, and a call that then fails for another
            // reason loses the count. One character per call shows each of
            // them. glibc reports `EILSEQ`. So does macOS, except for some
            // characters that it replaces, `ﬁ` by `fi`, without counting them.
            let one_by_one = cfg!(target_env = "musl");
            let mut consumed = 0;
            let mut end = 0;
            while consumed < input.len() {
                end = if one_by_one {
                    end.max(consumed + 1)
                } else {
                    input.len()
                };
                let converted = output.len();
                let (taken, result) = self.call(Some(&input[consumed..end]), output);
                let fault = match result {
                    Ok(substituted) if one_by_one && substituted > 0 => {
                        output.truncate(converted);
                        Fault::Invalid
                    }
                    Ok(_) => {
                        consumed += taken;
                        continue;
                    }
                    Err(errno) => {
                        consumed += taken;
                        match errno {
                            libc::E2BIG => {
                                grow(output);
                                continue;
                            }
                            libc::EINVAL if end < input.len() => {
                                end += 1;
                                continue;
                            }
                            libc::EINVAL => Fault::Incomplete,
                            _ => Fault::Invalid,
                        }
                    }
                };
                return Err(Stopped { consumed, fault });
            }
            Ok(())
        }

        /// Ends a conversion and appends what the descriptor still holds.
        ///
        /// A charset that builds a character from several parts, such as
        /// CP1258, keeps the last one back until it knows that no more follows.
        pub fn finish(&mut self, output: &mut Vec<u8>) {
            while self.call(None, output).1 == Err(libc::E2BIG) {
                grow(output);
            }
        }

        /// Makes one `iconv` call into the spare capacity of `output`.
        ///
        /// Returns how many input bytes it took, and its result: the count of
        /// characters it replaced, or the `errno`.
        #[allow(unsafe_code)]
        fn call(
            &mut self,
            input: Option<&[u8]>,
            output: &mut Vec<u8>,
        ) -> (usize, Result<usize, i32>) {
            let length = input.map_or(0, <[u8]>::len);
            let start = input.map_or(ptr::null(), <[u8]>::as_ptr);
            let mut next: *mut c_char = start.cast_mut().cast();
            let mut left = length;
            let spare = output.spare_capacity_mut();
            let room = spare.len();
            let mut free: *mut c_char = spare.as_mut_ptr().cast();
            let mut free_left = room;
            // SAFETY: the descriptor is open for as long as `self` lives, and
            // `&mut self` keeps every other call out. `next` and `left`
            // describe `input`, which `iconv` only reads although its
            // prototype is not `const`; a null `next` asks for a flush. `free`
            // and `free_left` describe the spare capacity of `output`, which is
            // borrowed mutably and overlaps nothing.
            let count = unsafe {
                iconv(
                    self.descriptor,
                    &raw mut next,
                    &raw mut left,
                    &raw mut free,
                    &raw mut free_left,
                )
            };
            let result = if count == usize::MAX {
                let error = io::Error::last_os_error();
                Err(error.raw_os_error().unwrap_or_default())
            } else {
                Ok(count)
            };
            let written = output.len() + (room - free_left);
            // SAFETY: `iconv` lowers `free_left` by exactly the number of bytes
            // it wrote from the start of the spare capacity, so all bytes up to
            // `written` are initialised and within the capacity.
            unsafe { output.set_len(written) };
            (length - left, result)
        }
    }

    impl Drop for Iconv {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: `open` returned this descriptor, nothing else owns it,
            // and `drop` runs once.
            unsafe { iconv_close(self.descriptor) };
        }
    }

    /// Makes room for at least one more character.
    fn grow(output: &mut Vec<u8>) {
        let spare = output.capacity() - output.len();
        output.reserve(spare + GROWTH);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{Fault, Iconv, Stopped};

    fn convert(to: &str, from: &str, input: &[u8]) -> (Result<(), Stopped>, Vec<u8>) {
        let mut descriptor = Iconv::open(to, from).expect("the host knows both charsets");
        let mut output = Vec::new();
        let result = descriptor.convert(input, &mut output);
        if result.is_ok() {
            descriptor.finish(&mut output);
        }
        (result, output)
    }

    #[test]
    fn converts_between_charsets() {
        assert_eq!(
            convert("ISO-8859-1", "UTF-8", "café".as_bytes()),
            (Ok(()), b"caf\xe9".to_vec())
        );
        assert_eq!(
            convert("UTF-8", "ISO-8859-1", b"caf\xe9"),
            (Ok(()), "café".as_bytes().to_vec())
        );
    }

    #[test]
    fn an_unknown_charset_cannot_be_opened() {
        assert!(Iconv::open("UTF-8", "NOSUCH").is_err());
        assert!(Iconv::open("NOSUCH", "UTF-8").is_err());
        assert!(Iconv::open("UTF-8", "ISO\0-8859-1").is_err());
    }

    /// WHY: a character that the target does not have must stop the
    /// conversion. musl stores `*` in its place and reports success, which
    /// would give two files the same name.
    #[test]
    fn a_character_the_target_lacks_is_a_fault() {
        for (input, consumed) in [("a€b", 1), ("€", 0), ("ééé€", 6)] {
            let (result, output) = convert("ISO-8859-1", "UTF-8", input.as_bytes());
            assert_eq!(
                result,
                Err(Stopped {
                    consumed,
                    fault: Fault::Invalid
                }),
                "{input}"
            );
            assert!(!output.contains(&b'*'), "{input}: {output:?}");
        }
    }

    /// WHY: rsync prints `strerror(errno)`, and the two texts differ.
    #[test]
    fn a_cut_character_differs_from_an_invalid_one() {
        for (input, consumed, fault) in [
            (&b"caf\xc3"[..], 3, Fault::Incomplete),
            (&b"caf\xff."[..], 3, Fault::Invalid),
            (&b"caf\xc3."[..], 3, Fault::Invalid),
        ] {
            let (result, _) = convert("UTF-8", "UTF-8", input);
            assert_eq!(result, Err(Stopped { consumed, fault }), "{input:?}");
        }
    }

    /// WHY: the output starts without any room and has to grow many times.
    #[test]
    fn a_long_input_grows_the_output() {
        let input = vec![0xe9; 5000];
        let (result, output) = convert("UTF-8", "ISO-8859-1", &input);
        assert_eq!(result, Ok(()));
        assert_eq!(output, "é".repeat(5000).into_bytes());
    }

    /// WHY: a descriptor is used for many names, and one bad name must not
    /// change the next.
    #[test]
    fn reset_allows_reuse_after_a_fault() {
        let mut descriptor = Iconv::open("ISO-8859-1", "UTF-8").expect("open");
        let mut output = Vec::new();
        assert!(descriptor.convert(b"caf\xc3", &mut output).is_err());
        output.clear();
        descriptor.reset();
        assert_eq!(descriptor.convert("é".as_bytes(), &mut output), Ok(()));
        descriptor.finish(&mut output);
        assert_eq!(output, b"\xe9");
    }

    /// WHY: the GNU C library keeps the last letter of a CP1258 name back,
    /// because an accent may follow. Without the final flush the name loses it.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn finish_writes_the_letter_that_was_held_back() {
        assert_eq!(convert("UTF-8", "CP1258", b"na"), (Ok(()), b"na".to_vec()));
    }
}
