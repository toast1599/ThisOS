//! The kernel's page tables, which the architecture builds from the
//! loader's at boot. Trap handlers never touch them: their lock is a spin
//! lock, and a handler that found it held by the code it interrupted would
//! never return.
//!
//! Nor does code with interrupts off, once the timer has started: an unmap
//! holds the lock until every other running CPU has answered its TLB
//! shootdown, and a CPU spinning for the lock with interrupts off never
//! answers. `with` asserts it.

use core::ops::{Deref, Range};
#[cfg(test)]
use core::sync::atomic::{AtomicUsize, Ordering};

use thisos_frames::Frame;
#[cfg(test)]
use thisos_hal::Translation;
use thisos_hal::{AddressSpace as _, Cpu as _, MapError, PageTables as _, Platform};
use thisos_locks::Rank;

use crate::Lock;
use crate::memory::Mapping;
use crate::{Arch, frames, timer};

type PageTables = <Arch as Platform>::PageTables;
/// A user address space, whose mappings hold memory objects.
pub type AddressSpace = <PageTables as thisos_hal::PageTables>::AddressSpace<Mapping>;

static PAGE_TABLES: Lock<Option<Kernel>> = Lock::new(Rank::PAGE_TABLES, None);

/// The kernel's page tables.
struct Kernel {
    tables: PageTables,
}

/// A kernel thread's or a trap's stack.
pub type Stack = thisos_hal::Stack<Arch>;

/// Switches to page tables of the kernel's own. `kernel::init` calls this
/// once, after `frames::init`.
pub fn init() {
    let Some(tables) = Arch::take_page_tables(&mut frames::alloc) else {
        panic!("the page tables were taken already");
    };
    let space = tables.kernel_space();
    log::info!(
        "page tables: the kernel's own, kernel space {:#x}..{:#x}",
        space.start,
        space.end
    );
    #[cfg(target_arch = "aarch64")]
    log::info!(
        "SCTLR_EL1: {:#x} from the loader, now {:#x}",
        thisos_arch_aarch64::loader_sctlr(),
        thisos_arch_aarch64::sctlr()
    );
    *PAGE_TABLES.lock() = Some(Kernel { tables });
}

fn with<T>(f: impl FnOnce(&mut Kernel) -> T) -> T {
    assert!(
        Arch::interrupts_enabled() || !timer::started(),
        "took the page-table lock with interrupts off, where a TLB shootdown \
         can't reach this CPU"
    );
    let mut kernel = PAGE_TABLES.lock();
    let Some(kernel) = kernel.as_mut() else {
        panic!("paging::init didn't run");
    };
    f(kernel)
}

/// The virtual addresses [`map`] maps into.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "nothing outside the tests maps into kernel space yet"
    )
)]
pub fn kernel_space() -> Range<u64> {
    with(|kernel| kernel.tables.kernel_space())
}

/// Maps the page at `page` to `frame` for good, no-execute, and writable if
/// `writable`.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "nothing outside the tests maps into kernel space yet"
    )
)]
pub fn map(page: u64, frame: Frame, writable: bool) -> Result<(), MapError> {
    with(|kernel| kernel.tables.map(page, frame, writable, &mut frames::alloc))
}

/// Unmaps the page at `page` in kernel space, and returns its frame, or
/// `None` if nothing was mapped there. Its address is never mapped again.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "nothing outside the tests maps into kernel space yet"
    )
)]
pub fn unmap(page: u64) -> Option<Frame> {
    with(|kernel| kernel.tables.unmap(page))
}

/// A new address space with an empty lower half, or `None` if no frame is
/// free.
pub fn new_space() -> Option<Space> {
    with(|kernel| kernel.tables.new_space(&mut frames::alloc)).map(|space| Space(Some(space)))
}

/// A user address space that destroys itself when it drops: its tables'
/// frames go back to the allocator, and its mappings' holds on their
/// objects go. A process and its threads share it, and whichever lets go
/// last, the reaper or a process's last handle, destroys it, with
/// interrupts on.
pub struct Space(Option<AddressSpace>);

impl Deref for Space {
    type Target = AddressSpace;

    fn deref(&self) -> &AddressSpace {
        let Some(space) = &self.0 else {
            unreachable!("only drop takes the space");
        };
        space
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        if let Some(space) = self.0.take() {
            space.destroy(&mut drop, &mut frames::free);
        }
    }
}

/// Makes the CPU use the kernel's own tables, with an empty lower half.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "threads switch through Platform::activate_kernel_tables, which takes no lock, so only the tests call this"
    )
)]
pub fn activate() {
    with(|kernel| kernel.tables.activate());
}

/// Maps a stack of `size` bytes, rounded up to whole pages, writable and
/// no-execute, with an unmapped page below it that an overflow runs into,
/// as `PageTables::map_stack` does. Returns `None` if the stacks' addresses
/// or the frames run out.
pub fn map_stack(size: usize) -> Option<Stack> {
    #[cfg(test)]
    let (mut taken, mut freed) = (0, 0);
    let stack = with(|kernel| {
        kernel.tables.map_stack(
            size,
            &mut || {
                let frame = frames::alloc();
                #[cfg(test)]
                {
                    taken += usize::from(frame.is_some());
                }
                frame
            },
            &mut |frame| {
                #[cfg(test)]
                {
                    freed += 1;
                }
                frames::free(frame);
            },
        )
    });
    // Every frame taken that the stack neither holds nor gave back went to
    // a table, which stays when the stack goes.
    #[cfg(test)]
    {
        let held = if stack.is_some() {
            size.div_ceil(4096)
        } else {
            0
        };
        STACK_TABLE_FRAMES.fetch_add(taken - freed - held, Ordering::Relaxed);
    }
    stack
}

/// Unmaps `stack` and frees its frames. Its addresses are never mapped
/// again.
pub fn unmap_stack(stack: Stack) {
    with(|kernel| kernel.tables.unmap_stack(stack, &mut frames::free));
}

#[cfg(test)]
static STACK_TABLE_FRAMES: AtomicUsize = AtomicUsize::new(0);

/// How many frames the stacks' tables have taken, which tests take off
/// the frames they expect back once a thread is freed.
#[cfg(test)]
pub fn stack_table_frames() -> usize {
    STACK_TABLE_FRAMES.load(Ordering::Relaxed)
}

/// Maps `frame` at the end of the heap and adds it to the heap.
pub fn grow_heap(frame: Frame) -> Result<(), MapError> {
    with(|kernel| kernel.tables.grow_heap(frame, &mut frames::alloc))
}

/// Where `addr` is mapped, or `None` if it isn't.
#[cfg(test)]
pub fn translate(addr: u64) -> Option<Translation> {
    with(|kernel| kernel.tables.translate(addr))
}

/// Whether anything is mapped in the lower half.
#[cfg(test)]
fn lower_half_mapped() -> bool {
    with(|kernel| kernel.tables.lower_half_mapped())
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use core::ptr;
    use core::sync::atomic::AtomicU64;

    use thisos_hal::{Access, MapErrorKind, Probe, Protection, Trap};

    use super::*;
    use crate::memory::MemoryObject;
    use crate::testing;

    static PROBE: AtomicU64 = AtomicU64::new(0);

    /// Whether the memory at `p` is writable and executable, or `None` if
    /// it isn't mapped.
    fn access<T>(p: *const T) -> Option<(bool, bool)> {
        let t = translate(u64::try_from(p.addr()).ok()?)?;
        Some((t.writable, t.executable))
    }

    fn code() {}

    #[test_case]
    fn code_is_executable_and_read_only() {
        let f: fn() = code;
        #[expect(
            clippy::as_conversions,
            reason = "a function pointer becomes an address only through as"
        )]
        let p = f as *const ();
        assert_eq!(access(p), Some((false, true)));
    }

    #[test_case]
    fn statics_and_the_stack_are_writable_and_no_execute() {
        let local = 0u64;
        assert_eq!(access(ptr::from_ref(&PROBE)), Some((true, false)));
        assert_eq!(access(ptr::from_ref(&local)), Some((true, false)));
    }

    #[test_case]
    fn the_guard_page_is_unmapped() {
        assert_eq!(translate(Arch::guard_page()), None);
    }

    #[test_case]
    fn reading_the_guard_page_faults() {
        testing::expect_trap(
            |trap| {
                trap == Trap::PageFault {
                    address: Arch::guard_page(),
                    access: Access::Read,
                }
            },
            Probe::ReadGuardPage,
        );
    }

    // A bit the CPU won't hold reads back different, RES1 bits included,
    // since SCTLR sets them.
    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn sctlr_holds_the_kernels_value() {
        assert_eq!(
            thisos_arch_aarch64::sctlr(),
            thisos_arch_aarch64::SCTLR,
            "SCTLR_EL1"
        );
    }

    #[test_case]
    fn the_lower_half_is_unmapped() {
        assert!(!lower_half_mapped());
    }

    /// Whether `trap` is the page fault on `access` that ends `probe`.
    fn faults_on_target(probe: Probe, access: Access, trap: Trap) -> bool {
        Arch::probe_target(probe).is_some_and(|address| trap == Trap::PageFault { address, access })
    }

    /// Checks that `probe`'s target is mapped, writable and executable as
    /// `expected` says.
    fn check_target(probe: Probe, expected: (bool, bool)) {
        let Some(address) = Arch::probe_target(probe) else {
            panic!("{probe:?} has no target");
        };
        let mapped = translate(address).map(|t| (t.writable, t.executable));
        assert_eq!(mapped, Some(expected), "{probe:?} target {address:#x}");
    }

    // The entry says read-only; the fault shows the CPU enforces it, which
    // it does in ring 0 only with CR0.WP on.
    #[test_case]
    fn writing_a_read_only_page_faults() {
        check_target(Probe::WriteReadOnly, (false, false));
        testing::expect_trap(
            |trap| faults_on_target(Probe::WriteReadOnly, Access::Write, trap),
            Probe::WriteReadOnly,
        );
    }

    // The entry says no-execute; the fault shows the CPU enforces it, which
    // it does only with EFER.NXE on.
    #[test_case]
    fn calling_a_no_execute_page_faults() {
        check_target(Probe::ExecuteNoExecute, (false, false));
        testing::expect_trap(
            |trap| faults_on_target(Probe::ExecuteNoExecute, Access::Execute, trap),
            Probe::ExecuteNoExecute,
        );
    }

    #[test_case]
    fn map_puts_a_frame_in_kernel_space() {
        let space = kernel_space();
        // The last page, out of the way of anything that maps from the start.
        let page = space.end - 4096;
        let Some(frame) = frames::alloc() else {
            panic!("no free frame");
        };
        let phys = frame.start();
        if let Err(e) = map(page, frame, true) {
            panic!("mapping {page:#x} failed: {:?}", e.kind);
        }
        assert_eq!(
            translate(page + 8),
            Some(Translation {
                phys: phys + 8,
                writable: true,
                executable: false,
                user: false,
            })
        );
        let Some(frame) = frames::alloc() else {
            panic!("no free frame");
        };
        let Err(e) = map(page, frame, false) else {
            panic!("{page:#x} was mapped twice");
        };
        assert_eq!(e.kind, MapErrorKind::Mapped);
        let Err(e) = map(space.start - 4096, e.given, false) else {
            panic!("a page below kernel space was mapped");
        };
        assert_eq!(e.kind, MapErrorKind::OutsideKernelSpace);
        frames::free(e.given);
    }

    fn translate_active(addr: u64) -> Option<Translation> {
        Arch::translate_active(addr)
    }

    fn frame() -> Frame {
        let Some(frame) = frames::alloc() else {
            panic!("no free frame");
        };
        frame
    }

    fn space() -> AddressSpace {
        let Some(space) = with(|kernel| kernel.tables.new_space(&mut frames::alloc)) else {
            panic!("no free frame for a space");
        };
        space
    }

    fn object(pages: usize) -> MemoryObject {
        let Ok(object) = MemoryObject::new(pages) else {
            panic!("no memory for {pages} pages");
        };
        object
    }

    fn mapping(object: &Arc<MemoryObject>, protection: Protection) -> Mapping {
        let Ok(mapping) = Mapping::new(Arc::clone(object), protection) else {
            panic!("a {protection:?} mapping conflicted");
        };
        mapping
    }

    /// Maps a new one-page object at `page` in `space`, and returns its
    /// frame's address.
    fn map_user(space: &AddressSpace, page: u64, protection: Protection) -> u64 {
        map_object(space, page, &Arc::new(object(1)), protection)
    }

    /// Maps all of `object` at `addr` in `space`, and returns its first
    /// frame's address.
    fn map_object(
        space: &AddressSpace,
        addr: u64,
        object: &Arc<MemoryObject>,
        protection: Protection,
    ) -> u64 {
        let mapping = mapping(object, protection);
        let (phys, pages) = (mapping.frames()[0].start(), object.pages());
        if let Err(e) = space.map(addr, mapping, 0, pages, protection, &mut frames::alloc) {
            panic!("mapping {addr:#x} failed: {:?}", e.kind);
        }
        phys
    }

    /// Destroys `space`, and returns the address of the first frame of
    /// each mapping it still had, in order of address.
    fn destroy(space: AddressSpace) -> Vec<u64> {
        let mut mapped = Vec::new();
        space.destroy(
            &mut |m| mapped.push(m.frames()[0].start()),
            &mut frames::free,
        );
        mapped
    }

    #[test_case]
    fn a_space_maps_translates_and_unmaps() {
        let before = frames::free_frames();
        let space = space();
        let pages = [
            (Protection::ReadOnly, false, false),
            (Protection::ReadWrite, true, false),
            (Protection::ReadExecute, false, true),
        ];
        let mut mapped = Vec::new();
        for (i, (protection, writable, executable)) in (0u64..).zip(pages) {
            let page = 0x40_0000 + 4096 * i;
            let phys = map_user(&space, page, protection);
            assert_eq!(
                space.translate(page + 8),
                Some(Translation {
                    phys: phys + 8,
                    writable,
                    executable,
                    user: true,
                }),
                "{protection:?}"
            );
            mapped.push((page, phys));
        }
        for (page, phys) in mapped {
            let Some(mapping) = space.unmap(page) else {
                panic!("{page:#x} wasn't mapped");
            };
            assert_eq!(mapping.frames()[0].start(), phys);
            assert_eq!(space.translate(page), None);
            assert!(space.unmap(page).is_none(), "{page:#x} unmapped twice");
        }
        assert_eq!(destroy(space), []);
        assert_eq!(frames::free_frames(), before);
    }

    #[test_case]
    fn a_mapping_covers_its_pages_and_unmaps_only_whole() {
        let space = space();
        let object = Arc::new(object(4));
        let frames: Vec<u64> = mapping(&object, Protection::ReadOnly)
            .frames()
            .iter()
            .map(Frame::start)
            .collect();
        let addr = 0x40_0000;
        let mapping = mapping(&object, Protection::ReadWrite);
        if let Err(e) = space.map(
            addr,
            mapping,
            1,
            2,
            Protection::ReadWrite,
            &mut frames::alloc,
        ) {
            panic!("mapping {addr:#x} failed: {:?}", e.kind);
        }
        let phys = |page| space.translate(page).map(|t| t.phys);
        assert_eq!(phys(addr), Some(frames[1]));
        assert_eq!(phys(addr + 4096), Some(frames[2]));
        assert_eq!(phys(addr + 2 * 4096), None);
        assert!(
            space.unmap(addr + 4096).is_none(),
            "unmapped half a mapping"
        );
        assert!(space.unmap(addr).is_some());
        assert_eq!(phys(addr + 4096), None);
        assert_eq!(destroy(space), []);
    }

    #[test_case]
    fn a_map_with_a_full_heap_fails_and_hands_the_object_back() {
        let space = space();
        let object = Arc::new(object(1));
        let addr = space.user_space().start;
        let mapping = mapping(&object, Protection::ReadOnly);
        let filler = testing::fill_heap();
        // The space has no mappings, so recording its first needs memory.
        let Err(e) = space.map(
            addr,
            mapping,
            0,
            1,
            Protection::ReadOnly,
            &mut frames::alloc,
        ) else {
            panic!("{addr:#x} was mapped with no memory to record it");
        };
        drop(filler);
        assert_eq!(e.kind, MapErrorKind::NoMemory);
        assert_eq!(space.translate(addr), None);
        drop(e);
        assert_eq!(Arc::strong_count(&object), 1);
        assert_eq!(destroy(space), []);
    }

    #[test_case]
    fn a_failed_map_maps_nothing_and_hands_the_object_back() {
        let space = space();
        let object = Arc::new(object(2));
        let lowest = space.user_space().start;
        let end = space.user_space().end;
        for (addr, first, pages, kind) in [
            (0x40_0001, 0, 1, MapErrorKind::Unaligned),
            (lowest - 4096, 0, 1, MapErrorKind::OutsideUserSpace),
            (end, 0, 1, MapErrorKind::OutsideUserSpace),
            (kernel_space().start, 0, 1, MapErrorKind::OutsideUserSpace),
            (end - 4096, 0, 2, MapErrorKind::OutOfRange),
            (lowest, 0, 0, MapErrorKind::OutOfRange),
            (lowest, 1, 2, MapErrorKind::OutOfRange),
            (lowest, usize::MAX, 2, MapErrorKind::OutOfRange),
        ] {
            let mapping = mapping(&object, Protection::ReadOnly);
            let Err(e) = space.map(
                addr,
                mapping,
                first,
                pages,
                Protection::ReadOnly,
                &mut frames::alloc,
            ) else {
                panic!("{addr:#x} was mapped");
            };
            assert_eq!(e.kind, kind, "{addr:#x}, {first}, {pages}");
        }
        let phys = map_object(&space, lowest + 4096, &object, Protection::ReadOnly);
        for addr in [lowest, lowest + 2 * 4096] {
            let mapping = mapping(&object, Protection::ReadOnly);
            let Err(e) = space.map(
                addr,
                mapping,
                0,
                2,
                Protection::ReadOnly,
                &mut frames::alloc,
            ) else {
                panic!("{addr:#x} overlapped a mapping");
            };
            assert_eq!(e.kind, MapErrorKind::Mapped);
        }
        assert_eq!(space.translate(lowest), None);
        // Far from the first mapping, so new tables are needed, and none
        // comes.
        let far = 0x40_0000_0000;
        let mapping = mapping(&object, Protection::ReadOnly);
        let Err(e) = space.map(far, mapping, 0, 2, Protection::ReadOnly, &mut || None) else {
            panic!("{far:#x} was mapped without tables");
        };
        assert_eq!(e.kind, MapErrorKind::NoFrames);
        assert_eq!(space.translate(far), None);
        assert!(space.unmap(far).is_none());
        drop(e);
        assert_eq!(Arc::strong_count(&object), 2, "the object and one mapping");
        assert_eq!(destroy(space), [phys]);
        assert_eq!(Arc::strong_count(&object), 1);
    }

    #[test_case]
    fn spaces_share_an_objects_frames() {
        let before = frames::free_frames();
        let (a, b) = (space(), space());
        let object = Arc::new(object(1));
        let page = 0x40_0000;
        let phys = map_object(&a, page, &object, Protection::ReadWrite);
        assert_eq!(
            map_object(&b, page + 4096, &object, Protection::ReadOnly),
            phys
        );
        assert_eq!(b.translate(page + 4096).map(|t| t.phys), Some(phys));
        drop(object);
        assert_eq!(destroy(a), [phys]);
        assert_eq!(b.translate(page + 4096).map(|t| t.phys), Some(phys));
        assert_eq!(destroy(b), [phys]);
        assert_eq!(frames::free_frames(), before);
    }

    #[test_case]
    fn each_space_sees_its_own_lower_half() {
        let page = 0x40_0000;
        let (a, b) = (space(), space());
        let phys_a = map_user(&a, page, Protection::ReadWrite);
        let phys_b = map_user(&b, page, Protection::ReadWrite);
        let Ok(statics) = u64::try_from(ptr::from_ref(&PROBE).addr()) else {
            panic!("a static's address doesn't fit a u64");
        };
        let kernel = translate_active(statics);
        assert!(kernel.is_some(), "the kernel's statics aren't mapped");
        for (space, phys) in [(&a, phys_a), (&b, phys_b)] {
            space.activate();
            assert_eq!(translate_active(page).map(|t| t.phys), Some(phys));
            assert_eq!(translate_active(statics), kernel);
        }
        activate();
        assert_eq!(translate_active(page), None);
        assert_eq!(destroy(a), [phys_a]);
        assert_eq!(destroy(b), [phys_b]);
    }

    // The pages sit under three different level 3 entries, so destroy has
    // a table of each level to free for each.
    #[test_case]
    fn destroying_the_active_space_gives_back_every_frame() {
        let before = frames::free_frames();
        let space = space();
        let pages = [0x1_0000, 0x40_0000_0000, space.user_space().end - 4096];
        let phys: Vec<u64> = pages
            .iter()
            .map(|&page| map_user(&space, page, Protection::ReadWrite))
            .collect();
        space.activate();
        let mapped = destroy(space);
        assert_eq!(translate_active(pages[0]), None, "still in the space");
        assert_eq!(mapped, phys);
        assert_eq!(frames::free_frames(), before);
    }

    #[test_case]
    fn unmap_gives_back_a_kernel_space_frame() {
        // Below the page map_puts_a_frame_in_kernel_space leaves mapped.
        let page = kernel_space().end - 2 * 4096;
        let frame = frame();
        let phys = frame.start();
        if let Err(e) = map(page, frame, true) {
            panic!("mapping {page:#x} failed: {:?}", e.kind);
        }
        let Some(frame) = unmap(page) else {
            panic!("{page:#x} wasn't mapped");
        };
        assert_eq!(frame.start(), phys);
        frames::free(frame);
        assert_eq!(translate(page), None);
        assert!(unmap(page).is_none(), "{page:#x} unmapped twice");
    }

    // Elsewhere the read could reach a device register, or memory that
    // something else writes.
    #[test_case]
    const READING_OUTSIDE_KERNEL_SPACE_PANICS: testing::ExpectPanic = testing::ExpectPanic {
        name: "thisos_kernel::paging::tests::reading_outside_kernel_space_panics",
        run: || Arch::catch(Probe::ReadKernel(kernel_space().start - 1)),
        message: "outside kernel_space()",
        after: None,
    };

    // CPU 1's probe reads the page until it faults, so its TLB holds the
    // page when CPU 0 unmaps it, and only a shootdown drops it there; without
    // one the probe reads on and the test times out.
    #[test_case]
    fn an_unmapped_kernel_page_leaves_other_cpus_tlbs() {
        use core::sync::atomic::AtomicBool;

        use crate::{thread, timer};

        static PAGE: AtomicU64 = AtomicU64::new(0);
        static READING: AtomicBool = AtomicBool::new(false);
        static FAULTED: AtomicBool = AtomicBool::new(false);
        if !testing::several_cpus() {
            return;
        }
        // Below the pages the two tests above map.
        let page = kernel_space().end - 3 * 4096;
        if let Err(e) = map(page, frame(), false) {
            panic!("mapping {page:#x} failed: {:?}", e.kind);
        }
        PAGE.store(page, Ordering::Relaxed);
        thread::spawn_on(1, move || {
            READING.store(true, Ordering::Release);
            testing::expect_trap(
                |trap| {
                    trap == Trap::PageFault {
                        address: PAGE.load(Ordering::Relaxed),
                        access: Access::Read,
                    }
                },
                Probe::ReadKernel(page),
            );
            FAULTED.store(true, Ordering::Release);
        });
        testing::spin_until("CPU 1 reading", || READING.load(Ordering::Acquire));
        // CPU 1 runs the probe through at least one whole tick meanwhile.
        let start = timer::ticks();
        testing::spin_until("two ticks", || timer::ticks() >= start + 2);
        let Some(frame) = unmap(page) else {
            panic!("{page:#x} wasn't mapped");
        };
        frames::free(frame);
        testing::spin_until("CPU 1's fault", || FAULTED.load(Ordering::Acquire));
        thread::wait_for_exits();
    }

    /// Maps a frame at `probe`'s user target in a new space, with
    /// `protection`, after `fill` has written it, and runs `probe` there,
    /// expecting a trap for which `expected` is true.
    fn probe_user(
        probe: Probe,
        protection: Protection,
        fill: fn(&mut Frame),
        expected: fn(Trap) -> bool,
    ) {
        let Some(target) = Arch::probe_target(probe) else {
            panic!("{probe:?} has no target");
        };
        let space = space();
        let mut object = object(1);
        fill(&mut object.frames_mut()[0]);
        let phys = map_object(&space, target, &Arc::new(object), protection);
        space.activate();
        // Mapped for user code, so only SMEP or SMAP can make it fault.
        assert_eq!(
            translate_active(target).map(|t| (t.phys, t.user)),
            Some((phys, true))
        );
        testing::expect_trap(expected, probe);
        activate();
        assert_eq!(destroy(space), [phys]);
    }

    #[test_case]
    fn the_kernel_cant_read_user_pages() {
        probe_user(
            Probe::ReadUser,
            Protection::ReadOnly,
            |_| {},
            |trap| faults_on_target(Probe::ReadUser, Access::Read, trap),
        );
    }

    // The frame holds a ret, so if SMEP let the call through it would
    // return, and the test would time out instead of running garbage.
    #[test_case]
    fn the_kernel_cant_run_user_pages() {
        probe_user(
            Probe::ExecuteUser,
            Protection::ReadExecute,
            Arch::write_return,
            |trap| faults_on_target(Probe::ExecuteUser, Access::Execute, trap),
        );
    }
}
