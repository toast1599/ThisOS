//! The IOAPICs, which take device interrupt lines and send each to a CPU as
//! a vector. The MADT lists them, each with the first GSI its lines take.
//! `start` masks every line, since firmware may leave some open. An open
//! line goes to the boot CPU on vector [`VECTOR_BASE`] plus its GSI.
//!
//! The trap entry masks a level-triggered line before its end of
//! interrupt, so that it doesn't trap again until the kernel unmasks it,
//! once the device stopped asserting it. An edge-triggered line stays
//! open: a masked line drops edges rather than holding them, and a device
//! whose edge was dropped may never send another.

use core::ops::Range;

use thisos_acpi::{Polarity, Route, Trigger};
use thisos_hal::{Cpu, IrqStart};
use thisos_locks::{Lock, Rank};
use x86_64::VirtAddr;

use crate::once::Once;
use crate::{X86_64, acpi, apic, pat, phys_offset};

/// How many IOAPICs `start` takes: a PC has one, a large server a few.
const MAX_CHIPS: usize = 8;
/// The window register's offset from the select register, in `u32`s.
const WINDOW: usize = 4;
const VERSION: u32 = 0x01;
/// Line `n`'s redirection entry is the register pair from `0x10 + 2n`, its
/// low half first.
const REDIRECTION: u32 = 0x10;
/// The low half's vector, polarity, trigger mode and mask. The other
/// fields are zero: fixed delivery to one APIC ID.
const VECTOR: u32 = 0xff;
const ACTIVE_LOW: u32 = 1 << 13;
const LEVEL: u32 = 1 << 15;
const MASKED: u32 = 1 << 16;
/// Where the high half holds the destination APIC ID.
const DESTINATION_SHIFT: u32 = 24;

/// The vector GSI 0 arrives on. The vectors up to the spurious one, which
/// is the last, are the lines'.
pub const VECTOR_BASE: u32 = 0x40;
const VECTOR_END: u32 = 0xff;

struct Chip {
    gsis: Range<u32>,
    /// The select register, through the physical-memory mapping. An access
    /// writes it, then reads or writes the window, so the lock covers both.
    select: Lock<VirtAddr, X86_64>,
}

impl Chip {
    fn lines(&self) -> u32 {
        self.gsis.end - self.gsis.start
    }

    fn read(&self, register: u32) -> u32 {
        // A trap that masks a level line takes the lock too.
        X86_64::without_interrupts(|| {
            let guard = self.select.lock();
            let window = choose(*guard, register);
            // SAFETY: As in choose.
            unsafe { window.read_volatile() }
        })
    }

    fn write(&self, register: u32, value: u32) {
        X86_64::without_interrupts(|| {
            let guard = self.select.lock();
            let window = choose(*guard, register);
            // SAFETY: As in choose.
            unsafe { window.write_volatile(value) };
        });
    }

    /// Writes `f` of `register`'s value to it, with no other access in
    /// between, and returns the value it had.
    fn update(&self, register: u32, f: impl FnOnce(u32) -> u32) -> u32 {
        X86_64::without_interrupts(|| {
            let guard = self.select.lock();
            let window = choose(*guard, register);
            // SAFETY: As in choose.
            let old = unsafe { window.read_volatile() };
            // SAFETY: As in choose.
            unsafe { window.write_volatile(f(old)) };
            old
        })
    }

    fn masked(&self, line: u32) -> bool {
        self.read(REDIRECTION + 2 * line) & MASKED != 0
    }
}

/// Writes `register` to the select register at `select` and returns the
/// window, which then reads and writes it. The caller holds the chip's lock
/// until it is done with the window.
fn choose(select: VirtAddr, register: u32) -> *mut u32 {
    let select = select.as_mut_ptr::<u32>();
    // SAFETY: start checked that the MTRRs make the chip's frame UC, and
    // the physical-memory mapping covers it, the window included, 16 bytes
    // on. Register access touches no memory the kernel uses.
    unsafe { select.write_volatile(register) };
    select.wrapping_add(WINDOW)
}

/// What `start` found.
struct State {
    chips: [Option<Chip>; MAX_CHIPS],
    /// Each ISA IRQ's route, by IRQ.
    routes: [Option<Route>; 16],
    /// The boot CPU's APIC ID, where every line goes.
    boot_cpu: u8,
}

impl State {
    /// The chip that takes `gsi`, and its line number there.
    fn chip(&self, gsi: u32) -> Option<(&Chip, u32)> {
        let chip = self
            .chips
            .iter()
            .flatten()
            .find(|c| c.gsis.contains(&gsi))?;
        Some((chip, gsi - chip.gsis.start))
    }

    /// The chip that takes `gsi` and its line number there. Panics if no
    /// chip does, which callers only allow for a line they opened.
    fn open_chip(&self, gsi: u32) -> (&Chip, u32) {
        let Some(found) = self.chip(gsi) else {
            panic!("no IOAPIC takes GSI {gsi}");
        };
        found
    }
}

static STATE: Once<State> = Once::new();

/// Finds the IOAPICs, masks every line of each, and reports each, the
/// MADT's ISA overrides and the IRQs they leave without a route; see
/// `Platform::start_irqs`. Runs on the boot CPU.
/// Panics if the ACPI tables are malformed, if the MADT lists more than
/// [`MAX_CHIPS`], if the MTRRs leave an IOAPIC's registers cached, or if
/// two take one GSI.
pub fn start(report: &mut dyn FnMut(IrqStart)) {
    let Some(madt) = acpi::madt() else {
        return;
    };
    let mut chips = [const { None }; MAX_CHIPS];
    for (slot, entry) in madt.io_apics().enumerate() {
        assert!(
            slot < MAX_CHIPS,
            "the MADT lists more than {MAX_CHIPS} IOAPICs"
        );
        // A cached register read would return a stale line state, and a
        // cached write might never reach the chip.
        assert!(
            pat::uncached(entry.address),
            "the MTRRs leave the IOAPIC at {:#x} cached",
            entry.address
        );
        let mut chip = Chip {
            gsis: 0..0,
            select: Lock::new(Rank::IOAPIC, phys_offset() + entry.address),
        };
        let lines = (chip.read(VERSION) >> 16 & 0xff) + 1;
        let Some(end) = entry.gsi_base.checked_add(lines) else {
            panic!(
                "IOAPIC {}'s {lines} lines from GSI {} pass GSI {}",
                entry.id,
                entry.gsi_base,
                u32::MAX
            );
        };
        chip.gsis = entry.gsi_base..end;
        if let Some(other) = chips
            .iter()
            .flatten()
            .find(|c: &&Chip| c.gsis.start < end && entry.gsi_base < c.gsis.end)
        {
            panic!(
                "IOAPIC {} takes GSIs {:?}, which overlap {:?}",
                entry.id, chip.gsis, other.gsis
            );
        }
        for line in 0..lines {
            chip.write(REDIRECTION + 2 * line, MASKED);
            chip.write(REDIRECTION + 2 * line + 1, 0);
        }
        report(IrqStart::Controller {
            id: u32::from(entry.id),
            address: entry.address,
            gsis: chip.gsis.clone(),
        });
        chips[slot] = Some(chip);
    }
    for o in madt.overrides() {
        report(IrqStart::Override {
            irq: o.irq,
            gsi: o.route.gsi,
            trigger: match o.route.trigger {
                Trigger::Edge => thisos_hal::Trigger::Edge,
                Trigger::Level => thisos_hal::Trigger::Level,
            },
            polarity: match o.route.polarity {
                Polarity::High => thisos_hal::Polarity::High,
                Polarity::Low => thisos_hal::Polarity::Low,
            },
        });
    }
    for irq in madt.unusable_overrides() {
        report(IrqStart::Unusable { irq });
    }
    let mut routes = [None; 16];
    for (irq, route) in (0..).zip(&mut routes) {
        // A route to a line the kernel can't open would let
        // interrupt_create reach open's panics.
        *route = madt.isa_route(irq).filter(|route| {
            let gsis = chips.iter().flatten().map(|chip| &chip.gsis);
            let found = has_line(gsis, route.gsi);
            if !found {
                report(IrqStart::NoLine {
                    irq,
                    gsi: route.gsi,
                });
            }
            found
        });
    }
    // Compatibility-format entries name the destination in 8 bits, of
    // which 0xff is the broadcast, and a larger ID needs interrupt
    // remapping. The APIC isn't on yet.
    let id = apic::cpuid_id();
    let Some(boot_cpu) = u8::try_from(id).ok().filter(|&id| id != u8::MAX) else {
        panic!("the boot CPU's APIC ID {id} isn't one an IOAPIC entry can name");
    };
    STATE.init(State {
        chips,
        routes,
        boot_cpu,
    });
}

/// Whether one of the IOAPICs taking `gsis` takes line `gsi`, and the line
/// has a vector before the spurious one.
fn has_line<'a>(mut gsis: impl Iterator<Item = &'a Range<u32>>, gsi: u32) -> bool {
    let vector = gsi.checked_add(VECTOR_BASE);
    vector.is_some_and(|vector| vector < VECTOR_END) && gsis.any(|gsis| gsis.contains(&gsi))
}

/// Whether every line of every IOAPIC is masked; see
/// `Platform::irqs_masked`.
pub fn masked() -> bool {
    STATE
        .get()
        .into_iter()
        .flat_map(|state| state.chips.iter().flatten())
        .all(|chip| (0..chip.lines()).all(|line| chip.masked(line)))
}

/// The GSI ISA IRQ `irq` arrives on; see `Platform::isa_gsi`.
pub fn isa_gsi(irq: u8) -> Option<u32> {
    let route = (*STATE.get()?.routes.get(usize::from(irq))?)?;
    Some(route.gsi)
}

/// Opens line `gsi` to the boot CPU; see `Platform::open_irq`.
pub fn open(gsi: u32) -> bool {
    let Some(state) = STATE.get() else {
        return false;
    };
    // Only ISA's lines have a trigger mode and polarity the kernel knows;
    // the others' are in the ACPI namespace's AML.
    let Some(route) = state.routes.iter().flatten().find(|r| r.gsi == gsi) else {
        return false;
    };
    let Some((chip, line)) = state.chip(gsi) else {
        return false;
    };
    let vector = match gsi.checked_add(VECTOR_BASE) {
        Some(vector) if vector < VECTOR_END => vector,
        _ => panic!(
            "GSI {gsi} is past the {} vectors for lines",
            VECTOR_END - VECTOR_BASE
        ),
    };
    let mut low = vector;
    if route.trigger == Trigger::Level {
        low |= LEVEL;
    }
    if route.polarity == Polarity::Low {
        low |= ACTIVE_LOW;
    }
    // The destination first, so that the line opens with it in place.
    let high = u32::from(state.boot_cpu) << DESTINATION_SHIFT;
    chip.write(REDIRECTION + 2 * line + 1, high);
    chip.write(REDIRECTION + 2 * line, low);
    true
}

/// Unmasks line `gsi` after its trap masked it; see
/// `Platform::unmask_irq`.
pub fn unmask(gsi: u32) {
    let (chip, line) = open_state().open_chip(gsi);
    let old = chip.update(REDIRECTION + 2 * line, |low| {
        if low & VECTOR == 0 {
            low
        } else {
            low & !MASKED
        }
    });
    // start and close leave vector 0 in an entry, and open never writes it.
    assert_ne!(old & VECTOR, 0, "unmasking GSI {gsi}, which isn't open");
}

/// Masks line `gsi` and leaves its entry as `start` did; see
/// `Platform::close_irq`.
pub fn close(gsi: u32) {
    let (chip, line) = open_state().open_chip(gsi);
    // Vector 0 tells unmask that the line is closed, where a mask bit
    // alone would also mean a level line its trap masked.
    chip.write(REDIRECTION + 2 * line, MASKED);
}

/// The state `start` left, for a call that only an open line allows.
fn open_state() -> &'static State {
    let Some(state) = STATE.get() else {
        panic!("no IOAPIC was found, so no line is open");
    };
    state
}

/// The GSI that arrives on `vector`, or `None` if no line does.
pub fn gsi(vector: u64) -> Option<u32> {
    let vector = u32::try_from(vector).ok()?;
    (VECTOR_BASE..VECTOR_END)
        .contains(&vector)
        .then(|| vector - VECTOR_BASE)
}

/// Masks line `gsi` if it is level-triggered, then ends the interrupt it
/// raised, in that order: a level line still asserted would raise it again
/// at once.
pub fn acknowledge(gsi: u32) {
    if let Some((chip, line)) = STATE.get().and_then(|state| state.chip(gsi)) {
        chip.update(REDIRECTION + 2 * line, |low| {
            if low & LEVEL == 0 { low } else { low | MASKED }
        });
    }
    apic::eoi();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_needs_an_ioapic_and_a_vector() {
        let chips = [0..24, 24..48];
        let has = |gsi| has_line(chips.iter(), gsi);
        assert!(has(0) && has(23) && has(47));
        assert!(!has(48) && !has(u32::MAX));
        let big = [Range { start: 0, end: 240 }];
        let last = VECTOR_END - VECTOR_BASE - 1;
        assert!(has_line(big.iter(), last));
        assert!(!has_line(big.iter(), last + 1));
        assert!(!has_line([].iter(), 0));
    }
}
