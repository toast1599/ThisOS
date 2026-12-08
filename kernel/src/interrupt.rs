//! Interrupt objects (ADR 0014), cut from the root resource for an ISA IRQ.
//! An object holds its IRQ's line open until it drops. Each IRQ's state is
//! in a static table, where the line's trap finds it without allocating:
//! the trap sets the object's signal and unparks its waiters, and an
//! acknowledgement clears the signal and unmasks the line.

use alloc::vec::Vec;
use core::mem;

use thisos_abi::{Error, Signals};
use thisos_hal::{Cpu as _, Platform as _};
use thisos_locks::Rank;

use crate::{Arch, Lock, thread};

/// The ISA IRQs.
const IRQS: u8 = 16;

/// Each ISA IRQ's line, as its object sees it, one for each of the
/// [`IRQS`]. Taken with interrupts off, since the line's trap takes it.
static LINES: [Lock<Line>; 16] = [const { Lock::new(Rank::LINES, Line::CLOSED) }; 16];

struct Line {
    /// Whether an object holds the line.
    open: bool,
    /// Whether the object has [`Signals::TRIGGERED`].
    triggered: bool,
    /// Whether the line signalled again while `triggered` was set, which
    /// keeps the signal through the next acknowledgement.
    again: bool,
    /// The ids of the threads waiting on the object. The trap only reads
    /// it; [`Interrupt::add_waiter`] grows it outside the lock.
    waiters: Vec<u64>,
}

impl Line {
    const CLOSED: Line = Line {
        open: false,
        triggered: false,
        again: false,
        waiters: Vec::new(),
    };

    fn signals(&self) -> Signals {
        if self.triggered {
            Signals::TRIGGERED
        } else {
            Signals::NONE
        }
    }
}

/// An ISA IRQ's line, held open.
pub struct Interrupt {
    irq: u8,
    gsi: u32,
}

impl Interrupt {
    /// Cuts an interrupt object for ISA IRQ `irq`, as the interrupt-create
    /// syscall does. Fails with [`Error::AccessDenied`] for an IRQ the
    /// kernel withholds, [`Error::OutOfRange`] for one above 15 or with no
    /// line, or [`Error::Conflict`] for one another object holds.
    pub fn cut(irq: u64) -> Result<Self, Error> {
        let irq = u8::try_from(irq)
            .ok()
            .filter(|&irq| irq < IRQS)
            .ok_or(Error::OutOfRange)?;
        if Arch::withheld_irqs().contains(&irq) {
            return Err(Error::AccessDenied);
        }
        Self::open(irq)
    }

    /// [`Interrupt::cut`] without the withheld check, which kernel tests
    /// skip to use the RTC's IRQ.
    fn open(irq: u8) -> Result<Self, Error> {
        let gsi = Arch::isa_gsi(irq).ok_or(Error::OutOfRange)?;
        Arch::without_interrupts(|| {
            let mut line = LINES[usize::from(irq)].lock();
            if line.open {
                return Err(Error::Conflict);
            }
            assert!(
                Arch::open_irq(gsi),
                "IRQ {irq}'s line, GSI {gsi}, didn't open"
            );
            line.open = true;
            Ok(())
        })?;
        Ok(Self { irq, gsi })
    }

    /// Clears [`Signals::TRIGGERED`], unless the line signalled again
    /// while it was set, and unmasks the line, as the interrupt-ack
    /// syscall does. Without the signal it does nothing.
    pub fn ack(&self) {
        self.with(|line| {
            if !line.triggered {
                // The trap entry masks a level line before the trap takes
                // this lock, so unmasking here could reopen a line that is
                // still asserted.
                return;
            }
            if line.again {
                line.again = false;
            } else {
                line.triggered = false;
            }
            Arch::unmask_irq(self.gsi);
        });
    }

    /// Adds the thread `id` to the object's waiters, and returns its
    /// signals. Fails with [`Error::NoMemory`] if the list can't grow.
    pub fn add_waiter(&self, id: u64) -> Result<Signals, Error> {
        loop {
            let full = self.with(|line| {
                if line.waiters.len() < line.waiters.capacity() {
                    line.waiters.push(id);
                    Ok(line.signals())
                } else {
                    Err(line.waiters.capacity())
                }
            });
            let capacity = match full {
                Ok(signals) => return Ok(signals),
                Err(capacity) => capacity,
            };
            let mut bigger = Vec::new();
            bigger
                .try_reserve_exact(capacity.saturating_mul(2).max(4))
                .map_err(|_| Error::NoMemory)?;
            // Another waiter may have grown the list meanwhile; the smaller
            // one drops after the lock, since freeing takes the heap's.
            let smaller = self.with(|line| {
                if line.waiters.capacity() >= bigger.capacity() {
                    return bigger;
                }
                bigger.extend_from_slice(&line.waiters);
                mem::replace(&mut line.waiters, bigger)
            });
            drop(smaller);
        }
    }

    /// Takes the thread `id` off the object's waiters, once, and returns
    /// its signals.
    pub fn remove_waiter(&self, id: u64) -> Signals {
        self.with(|line| {
            if let Some(i) = line.waiters.iter().position(|&waiter| waiter == id) {
                line.waiters.swap_remove(i);
            }
            line.signals()
        })
    }

    fn with<R>(&self, f: impl FnOnce(&mut Line) -> R) -> R {
        Arch::without_interrupts(|| f(&mut LINES[usize::from(self.irq)].lock()))
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        // Its waiters hold it, so none are left, but the list keeps its
        // room, which frees after the lock.
        let waiters = self.with(|line| {
            Arch::close_irq(self.gsi);
            mem::replace(line, Line::CLOSED).waiters
        });
        drop(waiters);
    }
}

/// Raises the signal of the object that holds line `gsi`, or keeps it
/// through the next acknowledgement if it is set, and unparks the
/// object's waiters. The kernel's trap handler calls this on
/// [`thisos_hal::Trap::Irq`], with interrupts off. A trap for a line no
/// object holds, one in flight as its object dropped, does nothing.
pub fn trap(gsi: u32) {
    let Some(irq) = (0..IRQS).find(|&irq| Arch::isa_gsi(irq) == Some(gsi)) else {
        panic!("an interrupt on GSI {gsi}, which no ISA IRQ arrives on");
    };
    let mut line = LINES[usize::from(irq)].lock();
    if !line.open {
        return;
    }
    if line.triggered {
        line.again = true;
    } else {
        line.triggered = true;
    }
    for &id in &line.waiters {
        thread::unpark(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn a_cut_takes_an_isa_irq_the_kernel_doesnt_withhold() {
        for irq in [16, 255, 256, u64::MAX] {
            assert_eq!(Interrupt::cut(irq).err(), Some(Error::OutOfRange), "{irq}");
        }
        for &irq in Arch::withheld_irqs() {
            let error = Interrupt::cut(u64::from(irq)).err();
            assert_eq!(error, Some(Error::AccessDenied), "IRQ {irq}");
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn aarch64_grants_no_irq() {
        assert_eq!(Arch::withheld_irqs(), (0..IRQS).collect::<Vec<_>>());
    }

    // IRQ 0 takes GSI 2 on QEMU and the test laptop, which leaves IRQ 2
    // with no line.
    #[cfg(target_arch = "x86_64")]
    #[test_case]
    fn an_irq_with_no_line_is_out_of_range() {
        assert_eq!(Arch::isa_gsi(2), None);
        assert_eq!(Interrupt::cut(2).err(), Some(Error::OutOfRange));
    }

    /// Tests on the RTC's IRQ, which the kernel withholds from user space,
    /// so they can open it.
    #[cfg(target_arch = "x86_64")]
    mod rtc {
        use alloc::sync::Arc;
        use core::sync::atomic::{AtomicBool, Ordering};

        use super::super::*;
        use crate::testing::spin_until;
        use crate::user::Big;
        use crate::wait::{self, Waitable};

        const RTC: u8 = 8;

        fn open() -> Interrupt {
            match Interrupt::open(RTC) {
                Ok(interrupt) => interrupt,
                Err(e) => panic!("opening the RTC's IRQ failed: {e:?}"),
            }
        }

        fn signals(interrupt: &Interrupt) -> Signals {
            interrupt.with(|line| line.signals())
        }

        fn trap_rtc() {
            let Some(gsi) = Arch::isa_gsi(RTC) else {
                panic!("the RTC's IRQ has no line");
            };
            Arch::without_interrupts(|| trap(gsi));
        }

        #[test_case]
        fn a_line_has_one_object_and_closes_with_it() {
            let interrupt = open();
            assert_eq!(Interrupt::open(RTC).err(), Some(Error::Conflict));
            drop(interrupt);
            assert!(Arch::irqs_masked());
            // As if it had been in flight as the object dropped.
            trap_rtc();
            assert_eq!(signals(&open()), Signals::NONE);
        }

        // The later traps stand for edges that come after the driver woke,
        // which its servicing may have missed.
        #[test_case]
        fn an_edge_while_triggered_keeps_the_signal_through_one_ack() {
            let interrupt = open();
            interrupt.ack();
            assert_eq!(signals(&interrupt), Signals::NONE);
            trap_rtc();
            assert_eq!(signals(&interrupt), Signals::TRIGGERED);
            interrupt.ack();
            assert_eq!(signals(&interrupt), Signals::NONE);
            trap_rtc();
            trap_rtc();
            trap_rtc();
            interrupt.ack();
            assert_eq!(signals(&interrupt), Signals::TRIGGERED);
            interrupt.ack();
            assert_eq!(signals(&interrupt), Signals::NONE);
        }

        #[test_case]
        fn the_waiter_list_grows_and_keeps_every_waiter() {
            let interrupt = open();
            // No thread has these ids, so the trap's unparks do nothing.
            let ids = (u64::MAX - 20)..u64::MAX;
            for id in ids.clone() {
                assert_eq!(interrupt.add_waiter(id), Ok(Signals::NONE));
            }
            trap_rtc();
            for id in ids {
                assert_eq!(interrupt.remove_waiter(id), Signals::TRIGGERED);
            }
            // Copying the list would allocate under the lock.
            assert_eq!(interrupt.with(|line| line.waiters.len()), 0);
        }

        // The RTC's periodic interrupt comes within half a second, through
        // the IOAPIC to the boot CPU, and the next half a second after that.
        #[test_case]
        fn a_waiter_wakes_when_its_line_signals() {
            static DONE: AtomicBool = AtomicBool::new(false);
            let interrupt = Arc::new(open());
            let items = [(
                Waitable::Interrupt(Arc::clone(&interrupt)),
                Signals::TRIGGERED,
            )];
            thread::spawn(move || {
                let mut observed = [Signals::NONE];
                let result = wait::wait(&items, &mut observed, None, &mut Big::none());
                assert_eq!((result, observed), (Ok(1), [Signals::TRIGGERED]));
                DONE.store(true, Ordering::Release);
            });
            // Long enough for the waiter to park first.
            thread::sleep(5);
            assert!(!DONE.load(Ordering::Acquire), "the wait returned early");
            Arch::rtc_periodic(true);
            spin_until("the waiter to wake", || DONE.load(Ordering::Acquire));
            Arch::rtc_periodic(false);
            thread::wait_for_exits();
            interrupt.ack();
            assert_eq!(signals(&interrupt), Signals::NONE);
        }
    }
}
