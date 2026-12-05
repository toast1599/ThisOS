//! The firmware's ACPI tables, which the loader finds the RSDP of and the
//! kernel reads through the physical-memory mapping.

use thisos_acpi::{HEADER_SIZE, Madt, RSDP_SIZE, Xsdt};

use crate::once::Once;
use crate::phys_offset;

/// The RSDP's address, if the loader found one.
static RSDP: Once<Option<u64>> = Once::new();

/// Keeps the RSDP's address for [`madt`].
pub fn record(rsdp: Option<u64>) {
    RSDP.init(rsdp);
}

/// The MADT, or `None` if the loader found no RSDP or the XSDT lists no
/// MADT. Panics if a table on the way is malformed.
pub fn madt() -> Option<Madt<'static>> {
    let rsdp = (*RSDP.get()?)?;
    let xsdt = match thisos_acpi::xsdt_address(firmware_bytes(rsdp, RSDP_SIZE)) {
        Ok(addr) => addr,
        Err(e) => panic!("the RSDP at {rsdp:#x} is malformed: {e:?}"),
    };
    let table = |addr: u64| match thisos_acpi::table_size(firmware_bytes(addr, HEADER_SIZE)) {
        Ok(size) => firmware_bytes(addr, size),
        Err(e) => panic!("the ACPI table at {addr:#x} is malformed: {e:?}"),
    };
    let xsdt = match Xsdt::new(table(xsdt)) {
        Ok(xsdt) => xsdt,
        Err(e) => panic!("the XSDT at {xsdt:#x} is malformed: {e:?}"),
    };
    let addr = xsdt.tables().find(|&addr| {
        thisos_acpi::signature(firmware_bytes(addr, HEADER_SIZE)) == Some(*b"APIC")
    })?;
    match Madt::new(table(addr)) {
        Ok(madt) => Some(madt),
        Err(e) => panic!("the MADT at {addr:#x} is malformed: {e:?}"),
    }
}

/// `len` bytes of the firmware's ACPI tables at physical address `addr`.
fn firmware_bytes(addr: u64, len: usize) -> &'static [u8] {
    // A physical address from the RSDP or a table, reached through the
    // physical-memory mapping.
    let start = (phys_offset() + addr).as_ptr::<u8>();
    // SAFETY: The loader maps all physical memory at phys_offset. The ACPI
    // tables are in regions the memory map marks as firmware's, which the
    // frame allocator never hands out, and nothing writes them.
    unsafe { core::slice::from_raw_parts(start, len) }
}
