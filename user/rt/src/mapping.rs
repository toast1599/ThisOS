//! [`Mapping`], a memory object mapped into the program and reached one
//! volatile access at a time. No reference into the pages exists: another
//! mapping of the object, here or in another process, may write them at any
//! moment.

use core::fmt;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU64, Ordering};

use thisos_abi::Syscall;

use crate::{Error, Handle, Memory, Rights, length};

/// Access that only reads.
#[derive(Debug)]
pub enum ReadOnly {}

/// Access that reads and writes.
#[derive(Debug)]
pub enum ReadWrite {}

/// Where mappings start: 16 TiB, far above the heap, and far below the
/// stack at the end of user space.
const BASE: u64 = 0x1000_0000_0000;

/// Where the next mapping goes. It only grows, so an address is never used
/// twice.
static NEXT: AtomicU64 = AtomicU64::new(BASE);

/// Part of a memory object, mapped until this drops, at an address the
/// runtime picks. Offsets are in bytes from the part's start, and an access
/// panics if its offset isn't a multiple of its width or it runs past the
/// end. Accesses are volatile, and don't order anything for another process
/// that maps the object; a message does. The raw pointer keeps a mapping on
/// the thread that made it.
pub struct Mapping<A> {
    base: *mut u8,
    len: usize,
    access: PhantomData<A>,
}

impl Mapping<ReadOnly> {
    /// Maps `len` bytes of `memory` from `offset`, both multiples of 4096,
    /// to read. Needs [`Rights::READ`]. Fails with [`Error::BadAddress`]
    /// for another offset or when user space has no room left, with
    /// [`Error::OutOfRange`] for another length, 0, or a range past the
    /// object's end, or with [`Error::NoMemory`].
    pub fn new(memory: &Handle<Memory>, offset: usize, len: usize) -> Result<Self, Error> {
        map(memory, offset, len, Rights::READ)
    }
}

impl Mapping<ReadWrite> {
    /// Maps `len` bytes of `memory` from `offset` to read and write. Needs
    /// [`Rights::READ`] and [`Rights::WRITE`]. Fails as
    /// [`Mapping::<ReadOnly>::new`] does, or with [`Error::Conflict`] while
    /// the object is mapped executable anywhere.
    pub fn new(memory: &Handle<Memory>, offset: usize, len: usize) -> Result<Self, Error> {
        map(memory, offset, len, Rights::READ | Rights::WRITE)
    }

    /// Writes `value` at `offset`.
    pub fn write_u8(&self, offset: usize, value: u8) {
        self.write(offset, value);
    }

    /// Writes `value` at `offset`, in the CPU's byte order.
    pub fn write_u32(&self, offset: usize, value: u32) {
        self.write(offset, value);
    }

    /// Writes `value` at `offset`, in the CPU's byte order.
    pub fn write_u64(&self, offset: usize, value: u64) {
        self.write(offset, value);
    }

    fn write<T: Int>(&self, offset: usize, value: T) {
        // SAFETY: at checks that the T is aligned and inside the pages,
        // which stay mapped until self drops, and writable, since only a
        // ReadWrite mapping gets here.
        unsafe { self.at::<T>(offset).write_volatile(value) };
    }
}

impl<A> Mapping<A> {
    /// Reads the byte at `offset`.
    pub fn read_u8(&self, offset: usize) -> u8 {
        self.read(offset)
    }

    /// Reads the 4 bytes at `offset`, in the CPU's byte order.
    pub fn read_u32(&self, offset: usize) -> u32 {
        self.read(offset)
    }

    /// Reads the 8 bytes at `offset`, in the CPU's byte order.
    pub fn read_u64(&self, offset: usize) -> u64 {
        self.read(offset)
    }

    fn read<T: Int>(&self, offset: usize) -> T {
        // SAFETY: at checks that the T is aligned and inside the pages,
        // which stay mapped until self drops. Any bytes are a valid T.
        unsafe { self.at::<T>(offset).read_volatile() }
    }

    /// The `T` at `offset`. Panics unless it is aligned and in the mapping.
    fn at<T: Int>(&self, offset: usize) -> *mut T {
        let width = size_of::<T>();
        assert!(
            fits(offset, width, self.len),
            "{width} bytes at {offset:#x} are misaligned or outside a mapping of {:#x}",
            self.len
        );
        self.base.wrapping_add(offset).cast()
    }
}

/// The integers a mapping is read and written as: any bytes are a valid
/// one, and its size is its alignment.
trait Int: Copy {}

impl Int for u8 {}
impl Int for u32 {}
impl Int for u64 {}

/// Whether `width` bytes at `offset` are aligned to `width` and end within
/// `len`.
fn fits(offset: usize, width: usize, len: usize) -> bool {
    offset.is_multiple_of(width) && offset.checked_add(width).is_some_and(|end| end <= len)
}

fn map<A>(
    memory: &Handle<Memory>,
    offset: usize,
    len: usize,
    rights: Rights,
) -> Result<Mapping<A>, Error> {
    loop {
        let addr = NEXT.load(Ordering::Relaxed);
        let mapped = crate::mapping_syscall(
            Syscall::Map,
            [
                u64::from(memory.value()),
                length(offset),
                length(len),
                addr,
                u64::from(rights.bits()),
            ],
        );
        match mapped {
            // The kernel took the range, or found it inside user space, so
            // the sum stays far below 2^64.
            Ok(_) | Err(Error::AddressInUse) => {
                NEXT.store(addr + length(len), Ordering::Relaxed);
            }
            Err(e) => return Err(e),
        }
        if mapped.is_ok() {
            return Ok(Mapping {
                base: ptr_at(addr),
                len,
                access: PhantomData,
            });
        }
    }
}

impl<A> Drop for Mapping<A> {
    fn drop(&mut self) {
        let addr = crate::address(self.base);
        if let Err(e) = crate::mapping_syscall(Syscall::Unmap, [addr]) {
            panic!("unmapping {addr:#x} failed: {e:?}");
        }
    }
}

impl<A> fmt::Debug for Mapping<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mapping")
            .field("base", &self.base)
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

/// A pointer to `addr`, the one place the crate turns an integer into one:
/// memory it maps itself through the map syscall, which no other Rust
/// pointer reaches.
#[expect(
    clippy::disallowed_methods,
    reason = "the pages come from the map syscall, never from a Rust pointer"
)]
pub fn ptr_at(addr: u64) -> *mut u8 {
    let Ok(addr) = usize::try_from(addr) else {
        unreachable!("ThisOS's addresses are 64 bits");
    };
    core::ptr::with_exposed_provenance_mut(addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_access_is_aligned_and_ends_in_the_mapping() {
        for (offset, width) in [(0, 8), (4088, 8), (4092, 4), (4095, 1)] {
            assert!(fits(offset, width, 4096), "{width} bytes at {offset}");
        }
        for (offset, width) in [
            (4, 8),
            (2, 4),
            (4096, 1),
            (4096, 8),
            (usize::MAX, 1),
            (usize::MAX - 7, 8),
        ] {
            assert!(!fits(offset, width, 4096), "{width} bytes at {offset}");
        }
    }
}
