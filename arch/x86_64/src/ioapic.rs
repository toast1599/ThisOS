//! The IOAPICs, which take device interrupt lines and send each to a CPU as
//! a vector. The MADT lists them, each with the first GSI its lines take.
//! `start` masks every line, since firmware may leave some open.

use core::ops::Range;

use thisos_acpi::{Polarity, Trigger};
use thisos_hal::{Cpu, IrqStart};
use thisos_locks::{Lock, Rank};
use x86_64::VirtAddr;

use crate::once::Once;
use crate::{X86_64, acpi, pat, phys_offset};

/// How many IOAPICs `start` takes: a PC has one, a large server a few.
const MAX_CHIPS: usize = 8;
/// The window register's offset from the select register, in `u32`s.
const WINDOW: usize = 4;
const VERSION: u32 = 0x01;
/// Line `n`'s redirection entry is the register pair from `0x10 + 2n`, its
/// low half first.
const REDIRECTION: u32 = 0x10;
const MASKED: u32 = 1 << 16;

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

static CHIPS: Once<[Option<Chip>; MAX_CHIPS]> = Once::new();

/// Finds the IOAPICs, masks every line of each, and reports each and the
/// MADT's ISA overrides; see `Platform::start_irqs`. Panics if the ACPI
/// tables are malformed, if the MADT lists more than [`MAX_CHIPS`], if the
/// MTRRs leave an IOAPIC's registers cached, or if two take one GSI.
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
    CHIPS.init(chips);
}

/// Whether every line of every IOAPIC is masked; see
/// `Platform::irqs_masked`.
pub fn masked() -> bool {
    CHIPS
        .get()
        .into_iter()
        .flatten()
        .flatten()
        .all(|chip| (0..chip.lines()).all(|line| chip.masked(line)))
}
