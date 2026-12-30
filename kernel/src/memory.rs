//! Memory objects: zeroed frames that address spaces map, as many times
//! as handles and mappings ask. An object frees its frames when the last
//! handle and mapping holding it go, and an address space holds a mapping
//! until no page maps its frames, so no frame is freed while user code
//! reaches it. No object is mapped writable and executable at once. One
//! object at a time may hold the framebuffer's lower part instead of frames.

use alloc::sync::Arc;
use alloc::vec::Vec;

use thisos_abi::Error;
use thisos_frames::Frame;
use thisos_hal::{FramebufferPages as _, Mappable, PageTables, Pages, Platform, Protection};
use thisos_locks::Rank;
use thisos_regions::Uses;

use crate::Lock;
use crate::framebuffer::Lower;
use crate::{Arch, frames};

/// The framebuffer pages the kernel's architecture grants.
pub type FramebufferPages = <<Arch as Platform>::PageTables as PageTables>::FramebufferPages;

pub struct MemoryObject {
    backing: Backing,
    /// Taken with interrupts on, and never by a trap handler: mapping and
    /// unmapping take it.
    uses: Lock<Uses>,
}

/// What an object's pages are.
enum Backing {
    /// Frames of its own, which it frees.
    Ram(Vec<Frame>),
    /// The framebuffer below the log, which it gives back.
    Framebuffer(Lower),
}

impl MemoryObject {
    /// An object of `pages` zeroed frames. Fails with [`Error::NoMemory`]
    /// if the frames or the heap run short.
    pub fn new(pages: usize) -> Result<Self, Error> {
        let mut frames = Vec::new();
        frames
            .try_reserve_exact(pages)
            .map_err(|_| Error::NoMemory)?;
        let mut object = Self::with(Backing::Ram(frames));
        for _ in 0..pages {
            // Dropping the object frees the frames taken so far.
            let mut frame = frames::alloc().ok_or(Error::NoMemory)?;
            Arch::fill_frame(&mut frame, 0, &[]);
            if let Backing::Ram(frames) = &mut object.backing {
                frames.push(frame);
            }
        }
        Ok(object)
    }

    /// The object that holds `lower`.
    pub fn framebuffer(lower: Lower) -> Self {
        Self::with(Backing::Framebuffer(lower))
    }

    fn with(backing: Backing) -> Self {
        Self {
            backing,
            uses: Lock::new(Rank::USES, Uses::default()),
        }
    }

    pub fn pages(&self) -> usize {
        match &self.backing {
            Backing::Ram(frames) => frames.len(),
            Backing::Framebuffer(lower) => lower.pages.count(),
        }
    }

    /// The framebuffer part the object holds, or `None` for one of RAM.
    pub fn lower(&self) -> Option<&Lower> {
        match &self.backing {
            Backing::Ram(_) => None,
            Backing::Framebuffer(lower) => Some(lower),
        }
    }

    /// The frames, or [`Error::WrongType`] for the framebuffer's object,
    /// which has none for the kernel to copy through.
    fn frames(&self) -> Result<&[Frame], Error> {
        match &self.backing {
            Backing::Ram(frames) => Ok(frames),
            Backing::Framebuffer(_) => Err(Error::WrongType),
        }
    }

    /// The frames, to fill before anything shares or maps the object.
    /// Panics for the framebuffer's object.
    pub fn frames_mut(&mut self) -> &mut [Frame] {
        match &mut self.backing {
            Backing::Ram(frames) => frames,
            Backing::Framebuffer(_) => panic!("the framebuffer's object has no frames"),
        }
    }

    /// Copies out the object's `len` bytes from `offset`, a page or less at
    /// a time: hands `out` each piece and its offset from `offset`, and
    /// returns `false` at the first piece `out` refuses. Fails with
    /// [`Error::OutOfRange`] if the bytes run past the object's end, or
    /// [`Error::WrongType`] for the framebuffer's object.
    pub fn read(
        &self,
        offset: usize,
        len: usize,
        mut out: impl FnMut(usize, &[u8]) -> bool,
    ) -> Result<bool, Error> {
        let frames = self.frames()?;
        let mut buf = [0; 4096];
        for (frame, at, done, piece) in self.pieces(offset, len)? {
            let buf = &mut buf[..piece];
            Arch::read_frame(&frames[frame], at, buf);
            if !out(done, buf) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Copies `len` bytes into the object from `offset`, a page or less at
    /// a time: `fill` writes each piece, given its offset from `offset`,
    /// and returns how many of its first bytes it wrote. The copy stops
    /// with `false` at the first piece `fill` writes only part of, with
    /// the bytes before that part's end written. Fails with
    /// [`Error::OutOfRange`] if the bytes run past the object's end,
    /// [`Error::WrongType`] for the framebuffer's object, or
    /// [`Error::Conflict`] while the object is mapped executable; no
    /// executable mapping starts until it is done. Holds no lock while it
    /// copies.
    pub fn write(
        &self,
        offset: usize,
        len: usize,
        mut fill: impl FnMut(usize, &mut [u8]) -> usize,
    ) -> Result<bool, Error> {
        let frames = self.frames()?;
        let pieces = self.pieces(offset, len)?;
        self.uses.lock().start_write()?;
        let mut buf = [0; 4096];
        let mut filled = true;
        for (frame, at, done, piece) in pieces {
            let buf = &mut buf[..piece];
            let wrote = fill(done, buf);
            Arch::write_frame(&frames[frame], at, &buf[..wrote]);
            if wrote < piece {
                filled = false;
                break;
            }
        }
        self.uses.lock().end_write();
        Ok(filled)
    }

    /// The pieces of the `len` bytes from `offset`, one per frame they
    /// touch: the frame's index, the offset in it, the piece's offset from
    /// `offset`, and its length. Fails with [`Error::OutOfRange`] if the
    /// bytes run past the object's end.
    fn pieces(
        &self,
        offset: usize,
        len: usize,
    ) -> Result<impl Iterator<Item = (usize, usize, usize, usize)>, Error> {
        if offset
            .checked_add(len)
            .is_none_or(|end| end > 4096 * self.pages())
        {
            return Err(Error::OutOfRange);
        }
        let mut done = 0;
        Ok(core::iter::from_fn(move || {
            if done == len {
                return None;
            }
            let at = offset + done;
            let piece = (4096 - at % 4096).min(len - done);
            let item = (at / 4096, at % 4096, done, piece);
            done += piece;
            Some(item)
        }))
    }
}

impl Drop for MemoryObject {
    fn drop(&mut self) {
        // The framebuffer's part gives itself back as it drops.
        if let Backing::Ram(frames) = &mut self.backing {
            for frame in frames.drain(..) {
                frames::free(frame);
            }
        }
    }
}

/// An address space's hold on the object one of its mappings maps, which
/// counts toward the object's writable or executable mappings until it
/// drops.
pub struct Mapping {
    object: Arc<MemoryObject>,
    protection: Protection,
}

impl Mapping {
    /// A hold on `object` for a mapping with `protection`. Fails with
    /// [`Error::Conflict`] if the object's other mappings forbid it.
    pub fn new(object: Arc<MemoryObject>, protection: Protection) -> Result<Self, Error> {
        object.uses.lock().add(protection)?;
        Ok(Self { object, protection })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        self.object.uses.lock().remove(self.protection);
    }
}

impl Mappable<FramebufferPages> for Mapping {
    fn pages(&self) -> Pages<'_, FramebufferPages> {
        match &self.object.backing {
            Backing::Ram(frames) => Pages::Ram(frames),
            Backing::Framebuffer(lower) => Pages::Framebuffer(&lower.pages),
        }
    }
}

#[cfg(test)]
impl Mapping {
    /// The object's frames. Panics for the framebuffer's object.
    pub fn frames(&self) -> &[Frame] {
        match self.object.frames() {
            Ok(frames) => frames,
            Err(e) => panic!("no frames: {e:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn an_object_frees_its_frames_after_its_last_holder() {
        let before = frames::free_frames();
        let Ok(object) = MemoryObject::new(3) else {
            panic!("no memory for 3 pages");
        };
        assert_eq!(frames::free_frames(), before - 3);
        let object = Arc::new(object);
        let Ok(mapping) = Mapping::new(Arc::clone(&object), Protection::ReadOnly) else {
            panic!("a read-only mapping conflicted");
        };
        drop(object);
        assert_eq!(mapping.frames().len(), 3);
        assert_eq!(frames::free_frames(), before - 3);
        drop(mapping);
        assert_eq!(frames::free_frames(), before);
    }

    #[test_case]
    fn an_object_too_big_for_memory_takes_nothing() {
        let before = frames::free_frames();
        assert!(matches!(
            MemoryObject::new(before + 1),
            Err(Error::NoMemory)
        ));
        assert_eq!(frames::free_frames(), before);
        assert!(matches!(
            MemoryObject::new(usize::MAX),
            Err(Error::NoMemory)
        ));
    }

    #[test_case]
    fn mappings_never_make_an_object_writable_and_executable() {
        let Ok(object) = MemoryObject::new(1) else {
            panic!("no memory for a page");
        };
        let object = Arc::new(object);
        let map = |protection| Mapping::new(Arc::clone(&object), protection);
        let Ok(writable) = map(Protection::ReadWrite) else {
            panic!("the first mapping conflicted");
        };
        assert!(matches!(map(Protection::ReadExecute), Err(Error::Conflict)));
        drop(writable);
        assert!(map(Protection::ReadExecute).is_ok());
    }
}
