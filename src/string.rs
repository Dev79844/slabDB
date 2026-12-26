//! German strings (Umbra, CIDR 2020, §3.1) and the arena that backs them.
//!
//! A string is 16 bytes: a 4-byte length, then either 12 inline bytes, or a
//! 4-byte prefix and an 8-byte pointer. Length and prefix share the first
//! word, so most unequal strings are told apart without following the pointer.
//!
//! Deviation from Umbra: Umbra tags the pointer with a 2-bit storage class
//! (persistent, transient, temporary) and checks at run time if a string must
//! be copied. Here the lifetime `'a` carries that fact, and the compiler
//! checks it: a string from a scan borrows from the pinned block, so a
//! pipeline breaker cannot keep it without a copy into the query's [`Arena`].

use std::cmp::Ordering;
use std::marker::PhantomData;
use std::sync::Mutex;

pub const INLINE_LEN: usize = 12;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GermanString<'a> {
    len: u32,
    prefix: [u8; 4],
    tail: Tail,
    _bytes: PhantomData<&'a [u8]>,
}

#[repr(C)]
#[derive(Clone, Copy)]
union Tail {
    inline: [u8; 8],
    ptr: *const u8,
}

// SAFETY: the pointer is a shared borrow of immutable bytes for `'a`, exactly
// like `&'a [u8]`, which is Send and Sync.
unsafe impl Send for GermanString<'_> {}
unsafe impl Sync for GermanString<'_> {}

impl<'a> GermanString<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self::try_inline(bytes).unwrap_or_else(|| GermanString {
            len: u32::try_from(bytes.len()).expect("strings are smaller than a page"),
            prefix: bytes[..4].try_into().unwrap(),
            tail: Tail { ptr: bytes.as_ptr() },
            _bytes: PhantomData,
        })
    }

    /// Builds a string that borrows nothing, if `bytes` is short enough.
    pub fn try_inline(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > INLINE_LEN {
            return None;
        }
        let mut raw = [0u8; INLINE_LEN];
        raw[..bytes.len()].copy_from_slice(bytes);
        Some(GermanString {
            len: bytes.len() as u32,
            prefix: raw[..4].try_into().unwrap(),
            tail: Tail { inline: raw[4..].try_into().unwrap() },
            _bytes: PhantomData,
        })
    }

    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_inline(&self) -> bool {
        self.len() <= INLINE_LEN
    }

    pub fn as_bytes(&self) -> &[u8] {
        let start = if self.is_inline() {
            // The derived pointer covers all of `self`, prefix and tail.
            (self as *const Self).cast::<u8>().wrapping_add(4)
        } else {
            // SAFETY: a string that is not inline was built with `ptr`.
            unsafe { self.tail.ptr }
        };
        // SAFETY: inline: `repr(C)` puts prefix and tail in bytes 4..16, all
        // initialised. Otherwise `ptr` borrows `len` bytes for `'a`.
        unsafe { std::slice::from_raw_parts(start, self.len()) }
    }

    /// Up to `count` characters from character `from`, counted from 0.
    pub fn substring(self, from: usize, count: usize) -> Self {
        let bytes = self.as_bytes();
        // A UTF-8 character starts at each byte that is not 0b10xx_xxxx.
        let mut starts =
            (0..bytes.len()).filter(|&i| bytes[i] & 0xC0 != 0x80).chain([bytes.len()]);
        let Some(start) = starts.nth(from) else { return Self::new(&[]) };
        let end = match count {
            0 => start,
            n => starts.nth(n - 1).unwrap_or(bytes.len()),
        };
        Self::try_inline(&bytes[start..end]).unwrap_or_else(|| {
            // SAFETY: a part that is too long to be inline comes from a string
            // that is not inline either, so `ptr` borrows its bytes for `'a`.
            Self::new(unsafe {
                std::slice::from_raw_parts(self.tail.ptr.add(start), end - start)
            })
        })
    }

    fn head(&self) -> (u32, [u8; 4]) {
        (self.len, self.prefix)
    }
}

impl PartialEq for GermanString<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.head() == other.head() && self.as_bytes() == other.as_bytes()
    }
}

impl Eq for GermanString<'_> {}

impl Ord for GermanString<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        // Short strings are zero-padded, so a different prefix is decisive.
        u32::from_be_bytes(self.prefix)
            .cmp(&u32::from_be_bytes(other.prefix))
            .then_with(|| self.as_bytes().cmp(other.as_bytes()))
    }
}

impl PartialOrd for GermanString<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Debug for GermanString<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", String::from_utf8_lossy(self.as_bytes()))
    }
}

/// Query-lifetime memory for strings, shared by all workers. Workers take
/// whole chunks from it through a [`Bump`], so its lock is rarely touched.
#[derive(Default)]
pub struct Arena {
    chunks: Mutex<Vec<*mut [u8]>>,
}

// SAFETY: the raw pointers are uniquely owned allocations. The arena itself
// only stores and frees them, and it frees them on drop, with `&mut self`.
unsafe impl Send for Arena {}
unsafe impl Sync for Arena {}

impl Arena {
    #[allow(clippy::mut_from_ref)] // Each call returns a different allocation.
    fn chunk(&self, len: usize) -> &mut [u8] {
        let chunk = Box::into_raw(vec![0u8; len].into_boxed_slice());
        self.chunks.lock().unwrap().push(chunk);
        // SAFETY: freshly allocated, handed out once, and freed only when the
        // arena drops, which the returned borrow prevents.
        unsafe { &mut *chunk }
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        for &chunk in self.chunks.get_mut().unwrap().iter() {
            // SAFETY: came from `Box::into_raw`, and no borrow outlives us.
            drop(unsafe { Box::from_raw(chunk) });
        }
    }
}

/// One worker's bump allocator over a shared [`Arena`].
pub struct Bump<'q> {
    arena: &'q Arena,
    free: &'q mut [u8],
}

impl<'q> Bump<'q> {
    const CHUNK: usize = 64 * 1024;

    pub fn new(arena: &'q Arena) -> Self {
        Bump { arena, free: &mut [] }
    }

    /// Copies a string out of its current storage into query-lifetime memory.
    pub fn intern(&mut self, bytes: &[u8]) -> GermanString<'q> {
        if let Some(short) = GermanString::try_inline(bytes) {
            return short;
        }
        if bytes.len() > self.free.len() {
            self.free = self.arena.chunk(bytes.len().max(Self::CHUNK));
        }
        let (dst, rest) = std::mem::take(&mut self.free).split_at_mut(bytes.len());
        self.free = rest;
        dst.copy_from_slice(bytes);
        GermanString::new(dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Strings around the prefix and inline boundaries, with shared prefixes.
    fn samples() -> Vec<Vec<u8>> {
        let mut out = vec![b"a\0".to_vec(), b"abcdefghijklmnop".to_vec(), vec![0xFF; 20]];
        for len in 0..=20 {
            out.push(vec![b'a'; len]);
            out.push([vec![b'a'; len], b"b".to_vec()].concat());
        }
        out
    }

    #[test]
    fn behaves_like_the_byte_string_it_holds() {
        for a in samples() {
            for b in samples() {
                let (x, y) = (GermanString::new(&a), GermanString::new(&b));
                assert_eq!(x.as_bytes(), a);
                assert_eq!(x == y, a == b, "{x:?} == {y:?}");
                assert_eq!(x.cmp(&y), a.cmp(&b), "{x:?} cmp {y:?}");
            }
        }
        assert_eq!(size_of::<GermanString>(), 16);
    }

    #[test]
    fn different_prefixes_are_compared_without_the_pointer() {
        // The pointers are invalid: a dereference would crash the test.
        let fake = |prefix: &[u8; 4]| GermanString {
            len: 1000,
            prefix: *prefix,
            tail: Tail { ptr: std::ptr::without_provenance(1) },
            _bytes: PhantomData,
        };
        assert!(fake(b"abcd") != fake(b"abce"));
        assert!(fake(b"abcd") < fake(b"abce"));
    }

    #[test]
    fn interned_strings_outlive_their_source() {
        let arena = Arena::default();
        let mut bump = Bump::new(&arena);
        let kept: Vec<_> = (0..5000)
            .map(|i| {
                let source = format!("a string that is not inline {i}").repeat(1 + i % 50);
                (bump.intern(source.as_bytes()), source.clone())
            })
            .collect();
        for (s, expected) in &kept {
            assert_eq!(s.as_bytes(), expected.as_bytes());
        }
    }
}
