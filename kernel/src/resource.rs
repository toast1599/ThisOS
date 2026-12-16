//! The root resource, which `init` holds, and the port ranges cut from it
//! (ADR 0013). The root has no state: a handle to it is the right to cut.
//! A port range holds its ports until it drops, and no other range may
//! hold them meanwhile.

use alloc::vec::Vec;
use core::ops::Range;

use thisos_abi::{Error, Rights};
use thisos_hal::{Platform as _, PortWidth};
use thisos_locks::Rank;

use crate::{Arch, Lock};

/// The rights of `init`'s handle to the root resource.
pub const ROOT_RIGHTS: Rights = Rights::READ
    .union(Rights::WRITE)
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);

/// One past the last I/O port.
const PORTS_END: u32 = 0x1_0000;

/// The ports each live port range holds. Taken with interrupts on.
static HELD: Lock<Vec<Range<u32>>> = Lock::new(Rank::PORTS, Vec::new());

/// I/O ports cut from the root resource.
pub struct PortRange {
    ports: Range<u32>,
}

impl PortRange {
    /// Cuts `count` ports from `first`, as the port-range-create syscall
    /// does. Fails with [`Error::OutOfRange`] for a count of 0 or a range
    /// past the last port, [`Error::AccessDenied`] for one holding a port
    /// the kernel withholds, [`Error::Conflict`] for one that overlaps a
    /// live range, or [`Error::NoMemory`].
    pub fn cut(first: u64, count: u64) -> Result<Self, Error> {
        let (Ok(first), Ok(count)) = (u32::try_from(first), u32::try_from(count)) else {
            return Err(Error::OutOfRange);
        };
        let ports = match first.checked_add(count) {
            Some(end) if count != 0 && end <= PORTS_END => first..end,
            _ => return Err(Error::OutOfRange),
        };
        if Arch::withheld_ports().iter().any(|w| overlap(w, &ports)) {
            return Err(Error::AccessDenied);
        }
        let mut held = HELD.lock();
        if held.iter().any(|h| overlap(h, &ports)) {
            return Err(Error::Conflict);
        }
        held.try_reserve(1).map_err(|_| Error::NoMemory)?;
        held.push(ports.clone());
        Ok(Self { ports })
    }

    /// Reads `width` at `offset` in the range, as the port-read syscall
    /// does. Fails with [`Error::OutOfRange`] for an access past the
    /// range's end.
    pub fn read(&self, offset: u64, width: PortWidth) -> Result<u32, Error> {
        Ok(Arch::port_read(self.port(offset, width)?, width))
    }

    /// Writes `value` as `width` at `offset` in the range, as the
    /// port-write syscall does. Fails with [`Error::OutOfRange`], writing
    /// nothing, for a value that doesn't fit `width` or an access past the
    /// range's end.
    pub fn write(&self, offset: u64, width: PortWidth, value: u64) -> Result<(), Error> {
        let port = self.port(offset, width)?;
        let fits = value >> (8 * u32::from(width.bytes())) == 0;
        let (true, Ok(value)) = (fits, u32::try_from(value)) else {
            return Err(Error::OutOfRange);
        };
        Arch::port_write(port, width, value);
        Ok(())
    }

    /// The range's first port, for tests that watch what a driver writes.
    #[cfg(all(test, target_arch = "x86_64"))]
    pub fn first(&self) -> u32 {
        self.ports.start
    }

    /// The port at `offset`, if a `width` access there stays in the range.
    fn port(&self, offset: u64, width: PortWidth) -> Result<u16, Error> {
        let len = self.ports.end - self.ports.start;
        let offset = u32::try_from(offset).map_err(|_| Error::OutOfRange)?;
        if offset
            .checked_add(u32::from(width.bytes()))
            .is_none_or(|end| end > len)
        {
            return Err(Error::OutOfRange);
        }
        let at = self.ports.start + offset;
        // cut keeps the range below PORTS_END.
        let Ok(port) = u16::try_from(at) else {
            panic!("port {at:#x} is in a range");
        };
        Ok(port)
    }
}

impl Drop for PortRange {
    fn drop(&mut self) {
        HELD.lock().retain(|h| *h != self.ports);
    }
}

/// The width a port syscall's first argument names, in bytes: 1, 2 or 4.
/// Fails with [`Error::OutOfRange`] for any other.
pub fn width(arg: u64) -> Result<PortWidth, Error> {
    match arg {
        1 => Ok(PortWidth::U8),
        2 => Ok(PortWidth::U16),
        4 => Ok(PortWidth::U32),
        _ => Err(Error::OutOfRange),
    }
}

fn overlap(a: &Range<u32>, b: &Range<u32>) -> bool {
    a.start < b.end && b.start < a.end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_arch = "x86_64")]
    fn cut(first: u64, count: u64) -> PortRange {
        match PortRange::cut(first, count) {
            Ok(range) => range,
            Err(e) => panic!("cutting {count} ports from {first:#x} failed: {e:?}"),
        }
    }

    #[test_case]
    fn a_cut_stays_inside_the_ports_and_away_from_the_kernels() {
        for (first, count) in [
            (0x100, 0),
            (0xffff, 2),
            (0x1_0000, 1),
            (u64::from(u32::MAX), 1),
            (0x100, 1 << 32),
        ] {
            let error = PortRange::cut(first, count).err();
            assert_eq!(error, Some(Error::OutOfRange), "{count} from {first:#x}");
        }
        // Every architecture withholds COM1.
        for (first, count) in [(0x3f8, 1), (0x3f0, 9), (0x3ff, 1), (0, 0x1_0000)] {
            let error = PortRange::cut(first, count).err();
            assert_eq!(error, Some(Error::AccessDenied), "{count} from {first:#x}");
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn aarch64_grants_no_port() {
        let error = PortRange::cut(0xcf8, 4).err();
        assert_eq!(error, Some(Error::AccessDenied));
    }

    #[cfg(target_arch = "x86_64")]
    #[test_case]
    fn x86_64_withholds_each_of_the_kernels_ports() {
        for port in [
            0x20, 0x21, 0x40, 0x43, 0x61, 0x70, 0x71, 0x80, 0xa1, 0xf4, 0xf7,
        ] {
            let error = PortRange::cut(port, 1).err();
            assert_eq!(error, Some(Error::AccessDenied), "port {port:#x}");
        }
        drop((
            cut(0x22, 2),
            cut(0x26, 2),
            cut(0x2e, 2),
            cut(0x3f0, 8),
            cut(0xf8, 1),
            cut(0x400, 1),
        ));
    }

    // Intel's PCHs decode these as aliases of the 8259s, the 8254, port B
    // and the RTC, so a driver granted one drives a device the kernel does.
    #[cfg(target_arch = "x86_64")]
    #[test_case]
    fn x86_64_withholds_the_aliases_of_the_kernels_ports() {
        let pics = (0x24..0x40).chain(0xa4..0xc0).filter(|port| port % 4 < 2);
        let others = [0x50, 0x52, 0x53, 0x63, 0x65, 0x67, 0x74, 0x75, 0x76, 0x77];
        for port in pics.chain(others) {
            let error = PortRange::cut(port, 1).err();
            assert_eq!(error, Some(Error::AccessDenied), "port {port:#x}");
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test_case]
    fn live_ranges_dont_overlap_and_free_their_ports_when_dropped() {
        let range = cut(0xcf8, 4);
        for (first, count) in [(0xcf8, 4), (0xcf0, 9), (0xcfb, 1), (0xcf9, 1)] {
            let error = PortRange::cut(first, count).err();
            assert_eq!(error, Some(Error::Conflict), "{count} from {first:#x}");
        }
        let neighbours = (cut(0xcf0, 8), cut(0xcfc, 4));
        drop(range);
        drop((neighbours, cut(0xcf8, 4)));
    }

    #[cfg(target_arch = "x86_64")]
    #[test_case]
    fn an_access_stays_inside_its_range() {
        let range = cut(0xcf8, 4);
        assert_eq!(range.port(0, PortWidth::U32), Ok(0xcf8));
        assert_eq!(range.port(2, PortWidth::U16), Ok(0xcfa));
        assert_eq!(range.port(3, PortWidth::U8), Ok(0xcfb));
        for (offset, width) in [
            (1, PortWidth::U32),
            (3, PortWidth::U16),
            (4, PortWidth::U8),
            (u64::from(u32::MAX), PortWidth::U8),
            (u64::MAX, PortWidth::U8),
        ] {
            let error = range.port(offset, width).err();
            assert_eq!(error, Some(Error::OutOfRange), "{width:?} at {offset}");
        }
        // These fail before they reach the port.
        for (width, value) in [
            (PortWidth::U8, 0x100),
            (PortWidth::U16, 0x1_0000),
            (PortWidth::U32, 1 << 32),
        ] {
            let error = range.write(0, width, value).err();
            assert_eq!(error, Some(Error::OutOfRange), "{value:#x} as {width:?}");
        }
    }

    #[test_case]
    fn port_syscalls_take_widths_of_1_2_and_4() {
        assert_eq!(width(1), Ok(PortWidth::U8));
        assert_eq!(width(2), Ok(PortWidth::U16));
        assert_eq!(width(4), Ok(PortWidth::U32));
        for arg in [0, 3, 8, u64::MAX] {
            assert_eq!(width(arg), Err(Error::OutOfRange), "width {arg}");
        }
    }
}
