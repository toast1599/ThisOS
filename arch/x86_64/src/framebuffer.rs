//! The framebuffer's memory, reached through a raw pointer with volatile
//! stores. No Rust reference to it exists: the loader's mapping of all
//! physical memory maps the same frames a second time, and the compiler
//! must not treat device memory as ordinary RAM.

use core::ops::Range;

use thisos_hal::Pixels;
use x86_64::VirtAddr;
use x86_64::structures::paging::Page;

use crate::once::Once;
use crate::paging::{ADDRESS, PCD, PS_OR_PAT, PWT, PageTables};

/// The framebuffer's pixels. Only `new` makes one, so `base` is aligned
/// and the `len` pixels from it are the framebuffer, mapped for the rest of
/// the kernel's life and reached through nothing but the handles `new`
/// makes and user code's mappings of `FramebufferPages`. It points at pixel
/// pairs, which have the strictest alignment of the stores.
#[derive(Debug)]
pub struct FramebufferPixels {
    base: *mut u64,
    len: usize,
}

// SAFETY: The pixels are reached only through the handles `new` makes,
// through volatile stores alone, so moving one to another thread moves no
// reference with it.
unsafe impl Send for FramebufferPixels {}

// SAFETY: A shared handle only stores, with volatile stores of whole pixels
// or aligned pixel pairs, and never reads, so stores from several threads
// interleave pixels but never tear one or make a reference to the memory.
unsafe impl Sync for FramebufferPixels {}

impl FramebufferPixels {
    /// Three handles to the pixels in `range`: one for the kernel's
    /// console, one for a panic that can't use it and one for the CPUs'
    /// status cells. `None` when the range doesn't
    /// start 8-byte aligned, which pair stores need. All only store, so
    /// they interleave pixels but never break each other's stores.
    ///
    /// # Safety
    ///
    /// `range` is the framebuffer, mapped for the rest of the kernel's life,
    /// and nothing else in the kernel reads or writes it, through this
    /// mapping or any other. Call this at most once.
    pub unsafe fn new(range: Range<*mut u8>) -> Option<[Self; 3]> {
        if range.start.addr() % 8 != 0 {
            return None;
        }
        let len = range.end.addr().checked_sub(range.start.addr())? / 4;
        let pixels = || Self {
            base: range.start.cast(),
            len,
        };
        Some([pixels(), pixels(), pixels()])
    }

    /// The pixels' virtual addresses.
    pub fn range(&self) -> Range<VirtAddr> {
        let pixels = self.base.cast::<u32>();
        VirtAddr::from_ptr(pixels)..VirtAddr::from_ptr(pixels.wrapping_add(self.len))
    }
}

impl Pixels for FramebufferPixels {
    fn len(&self) -> usize {
        self.len
    }

    fn store(&self, index: usize, pixel: u32) {
        assert!(
            index < self.len,
            "pixel {index} outside the framebuffer's {}",
            self.len
        );
        // SAFETY: index is in range, so the pixel is inside the framebuffer,
        // which new's caller says is mapped and reached only through new's
        // handles, and 4-byte aligned, as base is.
        unsafe {
            self.base
                .cast::<u32>()
                .wrapping_add(index)
                .write_volatile(pixel);
        }
    }

    fn store_pair(&self, index: usize, pixels: u64) {
        assert!(
            index % 2 == 0 && index + 1 < self.len,
            "pixel pair {index} misaligned or outside the framebuffer's {}",
            self.len
        );
        // SAFETY: As in store, for both pixels. base is 8-byte aligned, and
        // an even index is a whole number of pairs from it.
        unsafe {
            self.base.wrapping_add(index / 2).write_volatile(pixels);
        }
    }
}

/// Where the framebuffer is in physical memory, as the loader mapped it.
struct Region {
    /// The first pixel's physical address.
    phys: u64,
    /// In bytes.
    len: usize,
    /// The leaf bits that pick the memory type of the kernel's mapping.
    memory_type: u64,
}

static REGION: Once<Region> = Once::new();

/// Records the framebuffer mapped at `range`, for [`pages`], unless it isn't
/// one run of physical memory in 4 KiB pages of one memory type.
///
/// # Safety
///
/// `phys_offset` must be where the loader mapped all physical memory, and
/// nothing else may use the page tables until this returns. `range` must be
/// the framebuffer, and its memory type must not change after this.
pub unsafe fn record(range: Range<VirtAddr>, phys_offset: VirtAddr) {
    // SAFETY: The caller guarantees both conditions.
    let tables = unsafe { PageTables::current(phys_offset) };
    let leaf = |addr: VirtAddr| {
        let value = tables.leaf(Page::containing_address(addr))?.load();
        Some((value & ADDRESS, value & (PWT | PCD | PS_OR_PAT)))
    };
    let Some((first, memory_type)) = leaf(range.start) else {
        return;
    };
    let base = range.start.align_down(4096u64);
    let contiguous = (0..range.end - base)
        .step_by(4096)
        .all(|at| leaf(base + at) == Some((first + at, memory_type)));
    let Ok(len) = usize::try_from(range.end - range.start) else {
        unreachable!("x86_64's addresses are 64 bits");
    };
    if contiguous {
        REGION.init(Region {
            phys: first + (range.start - base),
            len,
            memory_type,
        });
    }
}

/// The whole pages of the framebuffer from `from` on, in bytes from the first
/// pixel, or `None` if there are none or [`record`] recorded nothing.
pub fn pages(from: usize) -> Option<FramebufferPages> {
    REGION.get()?.pages(from)
}

impl Region {
    fn pages(&self, from: usize) -> Option<FramebufferPages> {
        let bytes = |len: usize| u64::try_from(len).ok();
        let end = self.phys.checked_add(bytes(self.len)?)? & !0xfff;
        let first = self
            .phys
            .checked_add(bytes(from)?)?
            .checked_next_multiple_of(4096)?;
        let count = usize::try_from(end.checked_sub(first)? / 4096).ok()?;
        (count > 0).then_some(FramebufferPages {
            phys: first,
            start: usize::try_from(first - self.phys).ok()?,
            count,
            memory_type: self.memory_type,
        })
    }
}

/// Whole pages of the framebuffer, for user code to map. Only [`pages`]
/// makes one, so each page is inside the framebuffer and holds nothing else.
#[derive(Debug)]
pub struct FramebufferPages {
    phys: u64,
    start: usize,
    count: usize,
    memory_type: u64,
}

impl FramebufferPages {
    /// The physical address of page `index`. Panics if it is out of range.
    pub fn phys(&self, index: usize) -> u64 {
        assert!(
            index < self.count,
            "page {index} outside the framebuffer's {}",
            self.count
        );
        let Ok(index) = u64::try_from(index) else {
            unreachable!("x86_64's addresses are 64 bits");
        };
        self.phys + 4096 * index
    }

    /// The leaf bits that give a page the memory type of the kernel's
    /// mapping, so that the two never disagree about it.
    pub fn memory_type(&self) -> u64 {
        self.memory_type
    }
}

impl thisos_hal::FramebufferPages for FramebufferPages {
    fn start(&self) -> usize {
        self.start
    }

    fn count(&self) -> usize {
        self.count
    }
}

#[cfg(test)]
pub mod tests {
    use thisos_hal::FramebufferPages as _;

    use super::*;

    /// `count` pages at `phys`, which PWT gives their memory type.
    pub fn pages_at(phys: u64, count: usize) -> FramebufferPages {
        FramebufferPages {
            phys,
            start: 0,
            count,
            memory_type: PWT,
        }
    }

    #[test]
    fn pages_leave_out_what_shares_a_page_with_something_else() {
        let region = |phys, len| Region {
            phys,
            len,
            memory_type: PWT,
        };
        let pages = |region: &Region, from| {
            let pages = region.pages(from)?;
            Some((pages.phys(0), pages.start(), pages.count()))
        };
        let aligned = region(0x8000_0000, 4 * 4096);
        assert_eq!(pages(&aligned, 0), Some((0x8000_0000, 0, 4)));
        assert_eq!(pages(&aligned, 1), Some((0x8000_1000, 4096, 3)));
        assert_eq!(pages(&aligned, 4096), Some((0x8000_1000, 4096, 3)));
        assert_eq!(pages(&aligned, 3 * 4096 + 1), None);
        assert_eq!(pages(&aligned, 5 * 4096), None);
        assert_eq!(pages(&aligned, usize::MAX), None);
        // Starts and ends inside a page, neither of which is handed out.
        let odd = region(0x8000_0800, 3 * 4096);
        assert_eq!(pages(&odd, 0), Some((0x8000_1000, 0x800, 2)));
        assert_eq!(pages(&odd, 0x801), Some((0x8000_2000, 0x1800, 1)));
    }
}
