//! The ThisOS kernel. It is generic: it reaches the hardware only through
//! `thisos-hal`'s traits, and never names an architecture's types. The
//! kernel binary and the library's test binary are its entry points.

#![no_std]
#![cfg_attr(test, no_main)]
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used)]
#![feature(allocator_ext)]
#![feature(custom_test_frameworks)]
#![test_runner(crate::testing::run)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

mod channel;
mod cpu;
mod framebuffer;
mod frames;
mod heap;
mod interrupt;
mod logger;
mod memory;
mod paging;
mod panic;
mod process;
mod resource;
mod status;
#[cfg(test)]
mod testing;
mod thread;
mod timer;
mod trap;
mod user;
mod wait;

use alloc::string::String;
use core::fmt::Write as _;

#[cfg(test)]
use thisos_hal::Cpu;
use thisos_hal::{BootInfo, IrqStart, Platform as _, Polarity, Trigger};

pub use trap::trap;

/// The architecture the kernel is built for.
#[cfg(target_arch = "x86_64")]
pub type Arch = thisos_arch_x86_64::X86_64;

#[cfg(target_arch = "x86_64")]
pub use thisos_arch_x86_64::entry;

/// The architecture the kernel is built for.
#[cfg(target_arch = "aarch64")]
pub type Arch = thisos_arch_aarch64::Aarch64;

#[cfg(target_arch = "aarch64")]
pub use thisos_arch_aarch64::entry;

/// The kernel's lock: ranked, and limited in how long anyone spins for it
/// (`thisos-locks`).
type Lock<T> = thisos_locks::Lock<T, Arch>;

#[cfg(test)]
entry!(test_kmain, trap);

/// The commit, profile and build time, which `cargo xtask build` passes in.
const BUILD: &str = match option_env!("THISOS_BUILD") {
    Some(build) => build,
    None => "unknown build",
};

/// The build ID, as the first log record and the screen's first row show
/// it: the name, the version and [`BUILD`].
struct BuildId;

impl core::fmt::Display for BuildId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "ThisOS {} {BUILD}", env!("CARGO_PKG_VERSION"))
    }
}

/// Starts logging to the devices in `boot`, and logs the build ID first.
/// Ends by starting the timer, with interrupts on, then the logger's
/// drainer, then the other CPUs, which park. Every entry point calls this
/// once, first.
fn init(boot: BootInfo<Arch>) {
    let has_framebuffer = boot.framebuffer.is_some();
    logger::init(boot.serial, boot.framebuffer);
    log::info!("{BuildId}");
    if !has_framebuffer {
        log::warn!("no framebuffer in a format the console draws; logging to serial only");
    } else if boot.framebuffer_write_combining {
        log::info!("framebuffer is write-combining");
    } else {
        log::warn!("framebuffer isn't write-combining, so the console may be slow");
    }
    match <Arch as thisos_locks::Platform>::counter_hz() {
        Some(hz) => log::info!("lock spins panic after 1 s of a {hz} Hz counter"),
        None => log::warn!("the counter's frequency is unknown, so lock spins have no limit"),
    }
    frames::init(boot.memory);
    paging::init();
    trap::init();
    heap::init();
    // Copying the ramdisk takes frames and the heap.
    user::init(boot.ramdisk);
    thread::init();
    // Before the timer turns interrupts on, so a line firmware left open
    // can't fire.
    start_irqs();
    timer::init();
    logger::start();
    // After the drainer, so that each CPU's line shows before the next
    // one's wait.
    cpu::start();
}

/// Masks every device line, and logs each interrupt controller, on one
/// line the ISA IRQs that arrive elsewhere than their own line, and each
/// ISA IRQ left without one.
fn start_irqs() {
    let mut overrides = String::new();
    Arch::start_irqs(&mut |found| match found {
        IrqStart::Controller { id, address, gsis } => log::info!(
            "interrupt controller {id} at {address:#x}: GSI {}-{}",
            gsis.start,
            gsis.end - 1
        ),
        IrqStart::Override {
            irq,
            gsi,
            trigger,
            polarity,
        } => {
            let mode = match (trigger, polarity) {
                (Trigger::Edge, Polarity::High) => "",
                (Trigger::Edge, Polarity::Low) => " edge low",
                (Trigger::Level, Polarity::High) => " level high",
                (Trigger::Level, Polarity::Low) => " level low",
            };
            let comma = if overrides.is_empty() { "" } else { ", " };
            // Writing to a String can't fail.
            let _ = write!(overrides, "{comma}irq {irq} -> gsi {gsi}{mode}");
        }
        IrqStart::Unusable { irq } => {
            log::warn!("isa irq {irq}: its overrides are unusable, it has no line");
        }
        IrqStart::NoLine { irq, gsi } => {
            log::warn!("isa irq {irq}: gsi {gsi} has no IOAPIC line or vector, it has no line");
        }
    });
    if !overrides.is_empty() {
        log::info!("isa overrides: {overrides}");
    }
}

/// The kernel binary's main function.
pub fn kmain(boot: BootInfo<Arch>) -> ! {
    init(boot);
    user::start_init();
    thread::exit()
}

#[cfg(test)]
fn test_kmain(boot: BootInfo<Arch>) -> ! {
    init(boot);
    test_main();
    Arch::halt()
}
