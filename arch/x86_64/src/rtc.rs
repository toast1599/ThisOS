//! The CMOS RTC's periodic interrupt, which tests use as a device that
//! interrupts through the IOAPIC on every PC, the test laptop included.

use thisos_hal::Cpu;
use x86_64::instructions::port::Port;

use crate::X86_64;

const INDEX: u16 = 0x70;
const DATA: u16 = 0x71;
const A: u8 = 0x0a;
const B: u8 = 0x0b;
/// Reading C clears the pending interrupt, and the RTC raises no other
/// until it is clear.
const C: u8 = 0x0c;
/// Register A's rate select for 1024 Hz, the power-on rate.
const RATE_1024_HZ: u8 = 6;
/// Register B's periodic interrupt enable.
const PERIODIC: u8 = 1 << 6;

/// Turns the periodic interrupt on at 1024 Hz or off, and clears the
/// pending one; see `Platform::rtc_periodic`.
pub fn periodic(on: bool) {
    // A trap between an index write and its data access could move the
    // index.
    X86_64::without_interrupts(|| {
        if on {
            write(A, read(A) & 0xf0 | RATE_1024_HZ);
        }
        let b = read(B);
        write(B, if on { b | PERIODIC } else { b & !PERIODIC });
        read(C);
    });
}

fn read(register: u8) -> u8 {
    select(register);
    // SAFETY: As in select.
    unsafe { Port::<u8>::new(DATA).read() }
}

fn write(register: u8, value: u8) {
    select(register);
    // SAFETY: As in select.
    unsafe { Port::<u8>::new(DATA).write(value) };
}

/// Points the data port at `register`. Bit 7 stays clear, which leaves
/// NMIs enabled.
fn select(register: u8) {
    // SAFETY: Ports 0x70 and 0x71 are the RTC's index and data ports, which
    // nothing else in the kernel uses, and registers A to C hold no time.
    // Port I/O touches no memory.
    unsafe { Port::<u8>::new(INDEX).write(register) };
}
