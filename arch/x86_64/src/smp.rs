//! Starting the APs, the CPUs besides the one the firmware booted. The MADT
//! lists them. Each starts in real mode at a trampoline in a frame below
//! 1 MiB, which takes it through protected mode into long mode on low page
//! tables that hold the kernel's upper half, and on into the kernel, where
//! it sets up its own state and starts its timer. It stores its index and
//! APIC ID in its slot, where the BSP finds them, and calls the kernel's
//! entry, still with interrupts off.

use core::arch::global_asm;
use core::hint::spin_loop;
use core::mem::offset_of;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use bootloader_api::info::{MemoryRegion, MemoryRegionKind};
use thisos_acpi::State;
use thisos_hal::{Cpu, CpuStart};
use thisos_locks::MAX_CPUS;
use x86_64::VirtAddr;
use x86_64::registers::control::{Cr4, Cr4Flags};

use crate::once::Once;
use crate::{X86_64, acpi, apic, paging, percpu, phys_offset, trap, tsc};

/// Each AP's stack, the size of a kernel thread's.
const STACK_SIZE: usize = 64 * 1024;
/// How long an AP gets to check in after its last startup IPI.
const TIMEOUT_MS: u32 = 250;
/// The SDM's waits after INIT and after the first startup IPI.
const INIT_WAIT_US: u64 = 10_000;
const STARTUP_WAIT_US: u64 = 200;
/// Where conventional memory ends and the legacy video area starts.
const LOW_END: u64 = 0xa_0000;
/// Where [`Data`] sits in the trampoline's page, after the code.
const DATA: usize = 0x800;
/// A slot's value once its AP checked in, with the APIC ID below it and
/// the index it read from its own block at [`INDEX_SHIFT`].
const CHECKED_IN: u64 = 1 << 32;
const INDEX_SHIFT: u32 = 40;
/// A slot's value once the boot CPU stopped waiting for its AP, which
/// [`CHECKED_IN`] never is.
const TIMED_OUT: u64 = 1;
/// A slot's value while its AP sets itself up, once it claimed its start.
const CLAIMED: u64 = 2;
/// A slot's value while the boot CPU waits for an AP to claim start
/// number n is `WAITING | n`, which no other value is.
const WAITING: u64 = 1 << 63;

// The trampoline's GDT: flat 32-bit code and data, and 64-bit code.
const CODE32: u16 = 0x08;
const DATA32: u16 = 0x10;
const CODE64: u16 = 0x18;
const GDT: [u64; 4] = [
    0,
    0x00cf_9a00_0000_ffff,
    0x00cf_9200_0000_ffff,
    0x00af_9a00_0000_ffff,
];

/// What the trampoline reads, at [`DATA`] in its page. The BSP writes it
/// before each AP's INIT.
#[repr(C)]
struct Data {
    gdt: [u64; 4],
    /// LGDT's operand: the limit in the low 16 bits, the base above.
    gdtr: u64,
    /// The far jumps' operands into 32-bit and 64-bit code: the offset in
    /// the low 32 bits, the selector above.
    far32: u64,
    far64: u64,
    /// The low tables, which the AP turns paging on with.
    low_cr3: u64,
    /// What the AP takes from the BSP once it runs in the upper half.
    kernel_cr3: u64,
    stack: u64,
    /// Where the AP jumps into the upper half: `thisos_ap_high`.
    high: u64,
    /// The AP's slot.
    index: u64,
    /// The start's number, which the AP claims its slot with.
    start: u64,
}

const _: () = assert!(DATA + size_of::<Data>() <= 4096);

// The trampoline, which the BSP copies to the start of a frame below 1 MiB.
// A startup IPI starts the AP at its first byte, in real mode, with CS
// holding the frame's address / 16. It finds its own address from CS and
// keeps it in ESI, since everything it reads is at a fixed offset from it,
// and the BSP writes each far pointer and the GDT's base as an address.
// Interrupts stay off from here on. In 32-bit mode it turns on PAE, the low
// tables, long mode and no-execute, which the kernel's upper half uses, then
// paging; in 64-bit mode, still in the low 2 MiB, it jumps to
// thisos_ap_high. AT&T syntax, which spells operand sizes in 16-bit code.
global_asm!(
    ".pushsection .rodata.thisos_ap_trampoline, \"a\", @progbits",
    ".globl thisos_ap_trampoline",
    ".hidden thisos_ap_trampoline",
    ".globl thisos_ap_32",
    ".hidden thisos_ap_32",
    ".globl thisos_ap_64",
    ".hidden thisos_ap_64",
    ".globl thisos_ap_trampoline_end",
    ".hidden thisos_ap_trampoline_end",
    ".code16",
    "thisos_ap_trampoline:",
    "cli",
    "cld",
    "xorl %esi, %esi",
    "movw %cs, %si",
    "shll $4, %esi",
    "movw %cs, %ax",
    "movw %ax, %ds",
    "lgdtl {data}+{gdtr}",
    "movl %cr0, %eax",
    "orl $1, %eax",
    "movl %eax, %cr0",
    "ljmpl *{data}+{far32}",
    ".code32",
    "thisos_ap_32:",
    "movw ${data32}, %ax",
    "movw %ax, %ds",
    "movw %ax, %es",
    "movw %ax, %ss",
    "movl %cr4, %eax",
    "orl $0x20, %eax",
    "movl %eax, %cr4",
    "movl {data}+{low_cr3}(%esi), %eax",
    "movl %eax, %cr3",
    "movl $0xc0000080, %ecx",
    "rdmsr",
    "orl $0x900, %eax",
    "wrmsr",
    "movl %cr0, %eax",
    "orl $0x80000000, %eax",
    "movl %eax, %cr0",
    "ljmpl *{data}+{far64}(%esi)",
    ".code64",
    "thisos_ap_64:",
    "movl %esi, %esi",
    "movq {data}+{high}(%rsi), %rax",
    "jmpq *%rax",
    "thisos_ap_trampoline_end:",
    ".popsection",
    data = const DATA,
    gdtr = const offset_of!(Data, gdtr),
    far32 = const offset_of!(Data, far32),
    far64 = const offset_of!(Data, far64),
    low_cr3 = const offset_of!(Data, low_cr3),
    high = const offset_of!(Data, high),
    data32 = const DATA32,
    options(att_syntax),
);

// The AP's first code in the upper half, in the kernel's image. It reads
// everything it needs from the trampoline's page, then loads the kernel's
// tables, which don't map that page. The stack's top is 16-byte aligned, as
// the call wants.
global_asm!(
    ".pushsection .text.thisos_ap_high, \"ax\", @progbits",
    ".globl thisos_ap_high",
    ".hidden thisos_ap_high",
    "thisos_ap_high:",
    "mov rsp, [rsi + {data} + {stack}]",
    "mov rdi, [rsi + {data} + {index}]",
    "mov rax, [rsi + {data} + {kernel_cr3}]",
    "mov rsi, [rsi + {data} + {start}]",
    "mov cr3, rax",
    "xor ebp, ebp",
    "call {main}",
    "ud2",
    ".popsection",
    data = const DATA,
    stack = const offset_of!(Data, stack),
    index = const offset_of!(Data, index),
    kernel_cr3 = const offset_of!(Data, kernel_cr3),
    start = const offset_of!(Data, start),
    main = sym ap_main,
);

unsafe extern "C" {
    static thisos_ap_trampoline: u8;
    static thisos_ap_32: u8;
    static thisos_ap_64: u8;
    static thisos_ap_trampoline_end: u8;
    static thisos_ap_high: u8;
}

/// Each AP's slot, by its index among the running CPUs: [`WAITING`] with
/// the start's number until the AP claims it, then [`CLAIMED`] until it
/// checks in, then [`CHECKED_IN`] with its APIC ID, or [`TIMED_OUT`] if
/// the boot CPU gave up first. Each step is a compare-exchange, so a late
/// AP never counts itself after the boot CPU gave up, and an AP that never
/// claimed its start touched nothing of its index's, which the next AP can
/// then have.
static SLOTS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// How many CPUs have checked in, the boot CPU included. Each AP counts
/// itself, so that one counts from the moment it checks in, even if the
/// boot CPU stops right then; see `Platform::cpus_running`.
static RUNNING: AtomicUsize = AtomicUsize::new(1);

/// Each running CPU's APIC ID, by its index, for IPIs.
static APIC_IDS: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];

/// What each AP calls once it checks in.
static ENTRY: Once<fn() -> !> = Once::new();

/// Whether the next AP to start waits before it claims its start until
/// the boot CPU gives up on it; see [`hold_first_ap`].
static HOLD: AtomicBool = AtomicBool::new(false);

/// For a test: the first AP that [`start`] starts waits until the boot
/// CPU gives up on it before it claims its start, as an AP that comes up
/// late does.
pub fn hold_first_ap() {
    HOLD.store(true, Ordering::Relaxed);
}

/// An AP's stacks: the one it runs on and its IST stacks.
type ApStacks = (paging::Stack, [paging::Stack; 4]);

/// The running APs' stacks, kept for good.
static STACKS: Once<[Option<ApStacks>; MAX_CPUS]> = Once::new();

/// The loader's memory map.
static REGIONS: Once<&'static [MemoryRegion]> = Once::new();

/// Keeps the loader's memory map for [`start`].
pub fn record(regions: &'static [MemoryRegion]) {
    REGIONS.init(regions);
}

/// Starts every AP the MADT lists as enabled; see
/// `Platform::start_cpus`. Panics if the ACPI tables are malformed, if the
/// TSC's rate is unknown, or if fewer than four frames below 640 KiB are
/// free for the trampoline.
pub fn start(
    stack: &mut dyn FnMut(usize) -> paging::Stack,
    report: &mut dyn FnMut(CpuStart),
    entry: fn() -> !,
) -> usize {
    let Some(madt) = acpi::madt() else {
        return 1;
    };
    let bsp = apic::id();
    APIC_IDS[0].store(bsp, Ordering::Relaxed);
    for cpu in madt.cpus().filter(|c| c.state == State::OnlineCapable) {
        report(CpuStart::Skipped { id: cpu.apic_id });
    }
    let aps = || {
        madt.cpus()
            .filter(move |c| c.state == State::Enabled && c.apic_id != bsp)
    };
    let listed = aps().count();
    if listed == 0 {
        return 1;
    }
    assert!(
        listed < MAX_CPUS,
        "the MADT lists {} CPUs, more than {MAX_CPUS}",
        listed + 1
    );
    let Some(hz) = tsc::rate() else {
        panic!("the TSC's rate is unknown, so the startup IPIs can't be timed");
    };
    let Some(&regions) = REGIONS.get() else {
        panic!("boot_info didn't record the memory map");
    };
    let [page, level_4, level_3, level_2] = low_frames(regions);
    // SAFETY: The loader mapped all physical memory at phys_offset.
    // low_frames gives Usable frames below 1 MiB, which neither the loader
    // nor the frame allocator hands out, and start runs once, so the
    // frames are its own; no CPU uses them yet.
    unsafe {
        paging::write_ap_tables(phys_offset(), level_4, level_3, level_2);
    }
    write_code(page);
    let Ok(vector) = u8::try_from(page >> 12) else {
        unreachable!("the trampoline is below 1 MiB");
    };
    let data = |stack: u64, index: usize, start: u64| Data {
        gdt: GDT,
        gdtr: (to_u64(size_of_val(&GDT)) - 1) | (page + to_u64(DATA + offset_of!(Data, gdt))) << 16,
        far32: (page + offset(&raw const thisos_ap_32)) | u64::from(CODE32) << 32,
        far64: (page + offset(&raw const thisos_ap_64)) | u64::from(CODE64) << 32,
        low_cr3: level_4,
        kernel_cr3: paging::kernel_level_4(),
        stack,
        high: VirtAddr::from_ptr(&raw const thisos_ap_high).as_u64(),
        index: to_u64(index),
        start,
    };
    ENTRY.init(entry);
    report(CpuStart::Starting {
        listed,
        timeout_ms: TIMEOUT_MS,
    });
    let mut stacks = [const { None }; MAX_CPUS];
    let mut running = 1;
    for (n, cpu) in aps().enumerate() {
        let start = to_u64(n);
        let ap_stack = stack(STACK_SIZE);
        let ist = [(); 4].map(|()| stack(trap::IST_STACK_SIZE));
        // The AP takes traps from ring 3 on the stack it runs on until the
        // scheduler gives it threads; it reaches no ring 3 meanwhile.
        percpu::prepare(
            running,
            ist.each_ref().map(|s| s.range().end),
            ap_stack.range(),
        );
        SLOTS[running].store(WAITING | start, Ordering::Release);
        // Before the startup IPI, which apic::send fences after it, so a
        // CPU that learns of the AP from the AP itself finds its ID.
        APIC_IDS[running].store(cpu.apic_id, Ordering::Relaxed);
        write_data(page, data(ap_stack.range().end, running, start));
        let started = tsc::read();
        let slot = match signal(cpu.apic_id, vector, hz, &SLOTS[running], start) {
            Started::Up(slot) => slot,
            failed => {
                if stop(cpu.apic_id, &failed, listed - n - 1, report) {
                    continue;
                }
                break;
            }
        };
        let micros = tsc::read().wrapping_sub(started) * 1_000_000 / hz;
        // The AP counts itself too, but maybe not yet, and the count is to
        // include it once this returns.
        RUNNING.fetch_max(running + 1, Ordering::SeqCst);
        let Ok(reported) = u32::try_from(slot & (CHECKED_IN - 1)) else {
            unreachable!("an APIC ID is 32 bits");
        };
        let Ok(reported_cpu) = usize::try_from(slot >> INDEX_SHIFT) else {
            unreachable!("x86_64's usize is 64 bits");
        };
        report(CpuStart::Up {
            cpu: running,
            id: cpu.apic_id,
            reported,
            reported_cpu,
            micros,
        });
        stacks[running] = Some((ap_stack, ist));
        running += 1;
    }
    STACKS.init(stacks);
    running
}

/// How an AP's start ended.
enum Started {
    /// It checked in, with this slot value.
    Up(u64),
    /// It never claimed its start, so it touched nothing of its index's.
    Silent,
    /// It claimed its start but didn't check in.
    Stuck,
}

/// Sends the AP with APIC ID `id` INIT and startup IPIs for the
/// trampoline at page `vector`, with the SDM's waits timed on a TSC that
/// counts at `hz`, and waits for it to claim start number `start` at
/// `slot`, then to check in there, up to the timeout for each.
fn signal(id: u32, vector: u8, hz: u64, slot: &AtomicU64, start: u64) -> Started {
    let claimed = || slot.load(Ordering::Acquire) != WAITING | start;
    let timeout = u64::from(TIMEOUT_MS) * 1000;
    apic::send_init(id);
    wait(hz, INIT_WAIT_US, || false);
    apic::send_startup(id, vector);
    wait(hz, STARTUP_WAIT_US, claimed);
    if !claimed() {
        apic::send_startup(id, vector);
    }
    wait(hz, timeout, claimed);
    if give_up(slot, WAITING | start).is_ok() {
        return Started::Silent;
    }
    wait(hz, timeout, || slot.load(Ordering::Acquire) != CLAIMED);
    match give_up(slot, CLAIMED) {
        Ok(()) => Started::Stuck,
        Err(value) => Started::Up(value),
    }
}

/// Sends INIT to the AP with APIC ID `id`, whose start ended as `failed`,
/// and reports it. Returns whether the next of the `left` APs after it may
/// start.
fn stop(id: u32, failed: &Started, left: usize, report: &mut dyn FnMut(CpuStart)) -> bool {
    // Back to waiting for a startup IPI, so that it can't run the
    // trampoline with the next AP's data.
    apic::send_init(id);
    if matches!(failed, Started::Stuck) {
        // Its block may be half set up, so no AP can have its index.
        report(CpuStart::Stuck { id, left });
        return false;
    }
    report(CpuStart::Silent { id });
    true
}

/// Marks `slot` [`TIMED_OUT`] if it still holds `from`, so that its AP
/// gets no further. Returns what it holds otherwise.
fn give_up(slot: &AtomicU64, from: u64) -> Result<(), u64> {
    slot.compare_exchange(from, TIMED_OUT, Ordering::Acquire, Ordering::Acquire)
        .map(|_| ())
}

/// Claims start number `start` at `slot` unless the boot CPU gave up on it
/// or moved on to another start. Returns whether it did.
fn claim(slot: &AtomicU64, start: u64) -> bool {
    slot.compare_exchange(
        WAITING | start,
        CLAIMED,
        Ordering::Acquire,
        Ordering::Relaxed,
    )
    .is_ok()
}

/// Checks an AP in at `slot` with `value` unless the boot CPU gave up on
/// it first, and only then counts it in `running` as CPU `index`. Returns
/// whether it did.
fn check_in(slot: &AtomicU64, value: u64, running: &AtomicUsize, index: usize) -> bool {
    if slot
        .compare_exchange(CLAIMED, value, Ordering::Release, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    // SeqCst, pairing with a panic's claim before it reads the count: the
    // panic either counts this CPU or finds the claim in the kernel's entry.
    running.fetch_max(index + 1, Ordering::SeqCst);
    true
}

/// The AP's code once it runs in the kernel's upper half and on its own
/// stack, with interrupts off, on the kernel's tables: it claims start
/// number `start`, sets up its own state as CPU `index`, starts its timer,
/// checks in with the index it reads back through GS and its APIC ID, and
/// calls the kernel's entry.
extern "sysv64" fn ap_main(index: usize, start: u64) -> ! {
    if HOLD.swap(false, Ordering::Relaxed) {
        // Until the boot CPU gives up, so that the claim below fails.
        while SLOTS[index].load(Ordering::Acquire) == WAITING | start {
            spin_loop();
        }
    }
    // Before anything here touches the index's block: the boot CPU gives
    // an index whose start nobody claimed to the next AP.
    if !claim(&SLOTS[index], start) {
        X86_64::halt();
    }
    // SAFETY: This AP claimed its index's start, and start gives an index
    // to another AP only if nobody claimed it, so the block, which start
    // prepared, is this AP's alone. Interrupts are off, and nothing on this
    // AP has used the segment registers or descriptor tables since the
    // trampoline, whose GDT the kernel's tables no longer map. The boot CPU
    // ran init_cpu long ago.
    unsafe {
        percpu::init_cpu(index);
    }
    let id = apic::id();
    let read = u64::try_from(percpu::index()).unwrap_or(u64::MAX);
    apic::start_on_ap();
    let Some(&entry) = ENTRY.get() else {
        unreachable!("start stores the entry before it starts an AP");
    };
    if !check_in(
        &SLOTS[index],
        CHECKED_IN | read << INDEX_SHIFT | u64::from(id),
        &RUNNING,
        index,
    ) {
        // The boot CPU gave up on this AP and sends it INIT, and starts no
        // more APs.
        X86_64::halt();
    }
    // Shootdowns skipped this CPU until now, though it has used the
    // kernel's tables since the trampoline, so a kernel page unmapped in
    // between could still be in its TLB. Turning PGE off flushes all of it,
    // global entries too, and every unmap after the count reached this CPU
    // shoots down here. The unmapping CPU's INVLPG, which is serializing,
    // makes its table write visible before it reads the count.
    // SAFETY: Global pages only change what the TLB keeps.
    unsafe { Cr4::update(|flags| flags.remove(Cr4Flags::PAGE_GLOBAL)) };
    // SAFETY: As above, and every CPU runs with them on.
    unsafe { Cr4::update(|flags| flags.insert(Cr4Flags::PAGE_GLOBAL)) };
    entry()
}

/// How many CPUs the MADT lists as enabled, the boot CPU among them, or 1
/// without an MADT; see `Platform::cpus_listed`.
pub fn listed() -> usize {
    acpi::madt().map_or(1, |madt| {
        madt.cpus()
            .filter(|cpu| cpu.state == State::Enabled)
            .count()
            .max(1)
    })
}

/// How many CPUs have checked in, the boot CPU included. Each has loaded
/// its IDT.
pub fn running() -> usize {
    RUNNING.load(Ordering::SeqCst)
}

/// The APIC ID of the running CPU numbered `cpu`. Panics if `cpu` is out
/// of range.
pub fn apic_id(cpu: usize) -> u32 {
    APIC_IDS[cpu].load(Ordering::Relaxed)
}

/// The four highest Usable frames below [`LOW_END`], highest first.
fn low_frames(regions: &[MemoryRegion]) -> [u64; 4] {
    let usable = |page: u64| {
        regions
            .iter()
            .any(|r| r.kind == MemoryRegionKind::Usable && r.start <= page && page + 4096 <= r.end)
    };
    let mut frames = [0; 4];
    let mut found = 0;
    for page in (0..LOW_END / 4096)
        .rev()
        .map(|i| i * 4096)
        .filter(|&p| usable(p))
    {
        frames[found] = page;
        found += 1;
        if found == frames.len() {
            return frames;
        }
    }
    panic!("only {found} free frames below {LOW_END:#x}, and the APs' trampoline needs 4");
}

/// The trampoline's address in the kernel's image, from its symbols.
fn trampoline() -> &'static [u8] {
    let start = &raw const thisos_ap_trampoline;
    let len = (&raw const thisos_ap_trampoline_end).addr() - start.addr();
    // SAFETY: The two symbols bound the trampoline's bytes, in a read-only
    // section of the kernel's image, which is mapped for the kernel's life.
    unsafe { core::slice::from_raw_parts(start, len) }
}

/// `symbol`'s offset into the trampoline.
fn offset(symbol: *const u8) -> u64 {
    to_u64(symbol.addr() - (&raw const thisos_ap_trampoline).addr())
}

fn to_u64(n: usize) -> u64 {
    let Ok(n) = u64::try_from(n) else {
        unreachable!("x86_64's usize is 64 bits");
    };
    n
}

/// Copies the trampoline to the start of the frame at `page`.
fn write_code(page: u64) {
    let code = trampoline();
    assert!(code.len() <= DATA, "the trampoline runs into its data");
    // SAFETY: page is one of low_frames', which start alone holds, mapped
    // through the physical-memory mapping, and no AP runs from it yet.
    unsafe {
        ptr::copy_nonoverlapping(
            code.as_ptr(),
            (phys_offset() + page).as_mut_ptr::<u8>(),
            code.len(),
        );
    }
}

/// Writes the trampoline's data in the frame at `page`.
fn write_data(page: u64, data: Data) {
    let at = (phys_offset() + page + to_u64(DATA)).as_mut_ptr::<Data>();
    // SAFETY: As in write_code. DATA is 8-byte aligned, which Data needs.
    // No AP reads it meanwhile: the last one checked in after it read
    // everything, or was sent INIT.
    unsafe { ptr::write(at, data) };
}

/// Spins until `done` or until `micros` pass on a TSC that counts at `hz`.
fn wait(hz: u64, micros: u64, done: impl Fn() -> bool) {
    let cycles = micros * hz / 1_000_000;
    let started = tsc::read();
    while !done() && tsc::read().wrapping_sub(started) < cycles {
        core::hint::spin_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ap_after_the_timeout_doesnt_claim_or_count() {
        let (slot, running) = (AtomicU64::new(WAITING | 5), AtomicUsize::new(1));
        assert_eq!(give_up(&slot, WAITING | 5), Ok(()));
        assert!(!claim(&slot, 5));
        assert!(!check_in(&slot, CHECKED_IN | 7, &running, 3));
        assert_eq!(slot.load(Ordering::Relaxed), TIMED_OUT);
        assert_eq!(running.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn an_ap_before_the_timeout_counts_as_up() {
        let (slot, running) = (AtomicU64::new(WAITING | 5), AtomicUsize::new(1));
        assert!(claim(&slot, 5));
        assert_eq!(give_up(&slot, WAITING | 5), Err(CLAIMED));
        assert!(check_in(&slot, CHECKED_IN | 7, &running, 3));
        assert_eq!(running.load(Ordering::Relaxed), 4);
        assert_eq!(give_up(&slot, CLAIMED), Err(CHECKED_IN | 7));
    }

    #[test]
    fn a_late_ap_cant_claim_the_next_start_at_its_index() {
        let slot = AtomicU64::new(WAITING | 5);
        assert_eq!(give_up(&slot, WAITING | 5), Ok(()));
        slot.store(WAITING | 6, Ordering::Relaxed);
        assert!(!claim(&slot, 5));
        assert!(claim(&slot, 6));
    }

    #[test]
    fn an_ap_stuck_after_its_claim_doesnt_count() {
        let (slot, running) = (AtomicU64::new(WAITING | 5), AtomicUsize::new(1));
        assert!(claim(&slot, 5));
        assert_eq!(give_up(&slot, CLAIMED), Ok(()));
        assert!(!check_in(&slot, CHECKED_IN | 7, &running, 3));
        assert_eq!(running.load(Ordering::Relaxed), 1);
    }
}
