//! Port I/O for user space, which reaches ports through the port ranges
//! it cuts from the root resource (ADR 0013).

use core::ops::Range;

use thisos_hal::PortWidth;
use x86_64::instructions::port::Port;

/// The ports the kernel uses: the PICs, the PIT and port B, which gates
/// PIT channel 2, the RTC, the POST port, QEMU's debug exit, which the
/// kernel writes 4 bytes to, and COM1. Then the aliases Intel's PCHs
/// decode to the same PICs, PIT, port B and RTC, which reach those devices
/// as surely.
pub const WITHHELD: &[Range<u32>] = &[
    0x20..0x22,
    0x40..0x44,
    0x61..0x62,
    0x70..0x72,
    0x80..0x81,
    0xa0..0xa2,
    0xf4..0xf8,
    0x3f8..0x400,
    0x24..0x26,
    0x28..0x2a,
    0x2c..0x2e,
    0x30..0x32,
    0x34..0x36,
    0x38..0x3a,
    0x3c..0x3e,
    0xa4..0xa6,
    0xa8..0xaa,
    0xac..0xae,
    0xb0..0xb2,
    0xb4..0xb6,
    0xb8..0xba,
    0xbc..0xbe,
    0x50..0x54,
    0x63..0x64,
    0x65..0x66,
    0x67..0x68,
    0x74..0x78,
];

/// Reads `width` from `port`; see `Platform::port_read`.
pub fn read(port: u16, width: PortWidth) -> u32 {
    match width {
        PortWidth::U8 => {
            // SAFETY: Port I/O touches no memory, and the kernel never
            // passes a port in WITHHELD here, so no access reaches a device
            // the kernel drives through ports. Other ports can still change
            // what the kernel relies on: PCI configuration space can move a
            // BAR the kernel maps, such as the framebuffer's, chipset
            // registers can move or disable the IOAPIC, and DMA can reach
            // any memory. design.md's User-space drivers section trusts a
            // driver holding such ports with the whole machine.
            let value = unsafe { Port::<u8>::new(port).read() };
            u32::from(value)
        }
        PortWidth::U16 => {
            // SAFETY: As in the first arm of read.
            let value = unsafe { Port::<u16>::new(port).read() };
            u32::from(value)
        }
        // SAFETY: As in the first arm of read.
        PortWidth::U32 => unsafe { Port::<u32>::new(port).read() },
    }
}

/// Writes `value` as `width` to `port`; see `Platform::port_write`.
pub fn write(port: u16, width: PortWidth, value: u32) {
    match width {
        PortWidth::U8 => {
            let value = narrow::<u8>(value);
            // SAFETY: As in the first arm of read.
            unsafe { Port::<u8>::new(port).write(value) };
        }
        PortWidth::U16 => {
            let value = narrow::<u16>(value);
            // SAFETY: As in the first arm of read.
            unsafe { Port::<u16>::new(port).write(value) };
        }
        // SAFETY: As in the first arm of read.
        PortWidth::U32 => unsafe { Port::<u32>::new(port).write(value) },
    }
}

fn narrow<T: TryFrom<u32>>(value: u32) -> T {
    let Ok(value) = T::try_from(value) else {
        panic!(
            "{value:#x} doesn't fit a {}-byte port write",
            size_of::<T>()
        );
    };
    value
}
