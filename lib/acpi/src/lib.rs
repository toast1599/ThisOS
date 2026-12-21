//! A reader for the ACPI tables that list a machine's CPUs and interrupt
//! controllers: the RSDP, the XSDT it points to, and the MADT. Each table
//! arrives as a byte slice that the caller read from physical memory, sized
//! by [`table_size`] for the XSDT and the MADT, and is checked whole when it
//! is made, so walking it afterwards can't fail.

#![no_std]
#![forbid(unsafe_code)]

/// The size of the RSDP from ACPI 2.0 on, the first with the XSDT.
pub const RSDP_SIZE: usize = 36;

/// The size of every other table's header, which [`table_size`] reads the
/// table's size from.
pub const HEADER_SIZE: usize = 36;

const RSDP_SIGNATURE: &[u8; 8] = b"RSD PTR ";
/// The ACPI 1.0 RSDP's size, which its own checksum covers.
const RSDP_V1_SIZE: usize = 20;
/// The MADT's header, then the local APIC's address and the flags.
const MADT_ENTRIES: usize = HEADER_SIZE + 8;

const LOCAL_APIC: u8 = 0;
const IO_APIC: u8 = 1;
const OVERRIDE: u8 = 2;
const LOCAL_X2APIC: u8 = 9;
const ENABLED: u32 = 1 << 0;
const ONLINE_CAPABLE: u32 = 1 << 1;
/// ISA has IRQs 0 to 15.
const ISA_IRQS: u8 = 16;

/// What is wrong with a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The slice is shorter than the table's header or than its length.
    Truncated,
    /// The table's signature isn't the one expected.
    BadSignature,
    /// The table's bytes don't sum to zero.
    BadChecksum,
    /// The RSDP's revision, older than 2, which has no XSDT.
    Unsupported(u8),
    /// The table's entries are malformed at this offset into the table.
    Malformed(usize),
    /// Two MADT entries that may be started give this APIC ID.
    DuplicateId(u32),
}

fn le16(bytes: &[u8], at: usize) -> Option<u16> {
    let half = bytes.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([half[0], half[1]]))
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    let word = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
}

fn le64(bytes: &[u8], at: usize) -> Option<u64> {
    let low = le32(bytes, at)?;
    let high = le32(bytes, at.checked_add(4)?)?;
    Some(u64::from(high) << 32 | u64::from(low))
}

fn length(bytes: &[u8], at: usize) -> Result<usize, Error> {
    let field = le32(bytes, at).ok_or(Error::Truncated)?;
    usize::try_from(field).map_err(|_| Error::Truncated)
}

fn sums_to_zero(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)) == 0
}

/// The XSDT's physical address, from the RSDP at the start of `rsdp`,
/// after checking its signature, both its checksums and its revision.
pub fn xsdt_address(rsdp: &[u8]) -> Result<u64, Error> {
    let v1 = rsdp.get(..RSDP_V1_SIZE).ok_or(Error::Truncated)?;
    if !v1.starts_with(RSDP_SIGNATURE) {
        return Err(Error::BadSignature);
    }
    if !sums_to_zero(v1) {
        return Err(Error::BadChecksum);
    }
    let revision = v1[15];
    if revision < 2 {
        return Err(Error::Unsupported(revision));
    }
    let size = length(rsdp, 20)?;
    if size < RSDP_SIZE {
        return Err(Error::Truncated);
    }
    let whole = rsdp.get(..size).ok_or(Error::Truncated)?;
    if !sums_to_zero(whole) {
        return Err(Error::BadChecksum);
    }
    le64(whole, 24).ok_or(Error::Truncated)
}

/// The table's size, from the first [`HEADER_SIZE`] bytes of it, for a
/// table that arrives as a physical address.
pub fn table_size(header: &[u8]) -> Result<usize, Error> {
    if header.len() < HEADER_SIZE {
        return Err(Error::Truncated);
    }
    let size = length(header, 4)?;
    if size < HEADER_SIZE {
        return Err(Error::Truncated);
    }
    Ok(size)
}

/// The table's signature, from its header.
pub fn signature(header: &[u8]) -> Option<[u8; 4]> {
    header.get(..4)?.try_into().ok()
}

/// The table at the start of `bytes`, after checking its signature, its
/// length and its checksum.
fn table(bytes: &[u8], expected: [u8; 4]) -> Result<&[u8], Error> {
    let size = table_size(bytes)?;
    let table = bytes.get(..size).ok_or(Error::Truncated)?;
    if signature(table) != Some(expected) {
        return Err(Error::BadSignature);
    }
    if !sums_to_zero(table) {
        return Err(Error::BadChecksum);
    }
    Ok(table)
}

/// A checked XSDT.
#[derive(Clone, Copy, Debug)]
pub struct Xsdt<'a> {
    entries: &'a [u8],
}

impl<'a> Xsdt<'a> {
    /// Checks the XSDT at the start of `bytes`.
    pub fn new(bytes: &'a [u8]) -> Result<Self, Error> {
        let entries = &table(bytes, *b"XSDT")?[HEADER_SIZE..];
        if entries.len() % 8 != 0 {
            return Err(Error::Malformed(HEADER_SIZE + entries.len() / 8 * 8));
        }
        Ok(Self { entries })
    }

    /// The physical address of every table the XSDT lists.
    pub fn tables(&self) -> impl Iterator<Item = u64> + 'a {
        let (entries, _) = self.entries.as_chunks::<8>();
        entries.iter().map(|&entry| u64::from_le_bytes(entry))
    }
}

/// Whether the OS may start a CPU, from its MADT entry's flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Ready to start.
    Enabled,
    /// Off, but may be started; firmware means it for hot-adding.
    OnlineCapable,
    /// Not to be started.
    Disabled,
}

/// A CPU as an MADT entry lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cpu {
    /// Its APIC ID: 8 bits from a Local APIC entry, 32 from a Local x2APIC
    /// one.
    pub apic_id: u32,
    /// The ACPI processor UID that ties it to the namespace.
    pub uid: u32,
    /// Whether it may be started.
    pub state: State,
}

/// An IOAPIC as an MADT entry lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoApic {
    /// Its IOAPIC ID.
    pub id: u8,
    /// The physical address of its registers.
    pub address: u64,
    /// The GSI its first input delivers; each further input delivers the
    /// next.
    pub gsi_base: u32,
}

/// When a line signals an interrupt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// On a change of level, once per change.
    Edge,
    /// For as long as the line is asserted.
    Level,
}

/// Which level asserts a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Polarity {
    /// The line is asserted high.
    High,
    /// The line is asserted low.
    Low,
}

/// Where an ISA IRQ arrives, and how its line signals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    /// The GSI it arrives on: an IOAPIC input, numbered across every
    /// IOAPIC.
    pub gsi: u32,
    /// When its line signals.
    pub trigger: Trigger,
    /// Which level asserts its line.
    pub polarity: Polarity,
}

/// An interrupt source override: ISA IRQ `irq` takes `route` rather than
/// ISA's default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Override {
    /// The ISA IRQ.
    pub irq: u8,
    /// Where it arrives instead, and how it signals.
    pub route: Route,
}

/// An override entry for an ISA IRQ, as the table gives it.
struct IsaEntry {
    irq: u8,
    gsi: u32,
    /// How the line signals, or `None` if a flag holds a reserved value.
    mode: Option<(Trigger, Polarity)>,
}

/// What an override entry says, or `None` for a bus other than ISA or an
/// IRQ ISA doesn't have. Flags that conform to the bus give ISA's edge
/// trigger and high polarity.
fn parse_override(entry: &[u8]) -> Option<IsaEntry> {
    let (&bus, &irq) = (entry.get(2)?, entry.get(3)?);
    let gsi = le32(entry, 4)?;
    let flags = le16(entry, 8)?;
    if bus != 0 || irq >= ISA_IRQS {
        return None;
    }
    let polarity = match flags & 0b11 {
        0b00 | 0b01 => Some(Polarity::High),
        0b11 => Some(Polarity::Low),
        _ => None,
    };
    let trigger = match flags >> 2 & 0b11 {
        0b00 | 0b01 => Some(Trigger::Edge),
        0b11 => Some(Trigger::Level),
        _ => None,
    };
    Some(IsaEntry {
        irq,
        gsi,
        mode: trigger.zip(polarity),
    })
}

/// What an ISA IRQ's override entries say.
enum Overridden {
    /// It has none.
    No,
    /// It has one, which routes it.
    To(Route),
    /// It has more than one, one with a reserved flag value, or one whose
    /// GSI an override entry of another IRQ, usable or not, also names.
    Unusable,
}

/// A checked MADT.
#[derive(Clone, Copy, Debug)]
pub struct Madt<'a> {
    entries: &'a [u8],
}

impl<'a> Madt<'a> {
    /// Checks the MADT at the start of `bytes`: its header, that every
    /// entry lies inside it, that each CPU, IOAPIC and override entry is
    /// long enough, and that no two CPUs that may be started share an APIC
    /// ID. An override the kernel can't use leaves its IRQ without a route
    /// rather than failing the table, which also lists the CPUs.
    pub fn new(bytes: &'a [u8]) -> Result<Self, Error> {
        let table = table(bytes, *b"APIC")?;
        let entries = table.get(MADT_ENTRIES..).ok_or(Error::Truncated)?;
        let mut at = 0;
        while at < entries.len() {
            let offset = MADT_ENTRIES + at;
            let Some(&[kind, len]) = entries.get(at..at + 2) else {
                return Err(Error::Malformed(offset));
            };
            let len = usize::from(len);
            let least = match kind {
                LOCAL_APIC => 8,
                IO_APIC => 12,
                OVERRIDE => 10,
                LOCAL_X2APIC => 16,
                _ => 2,
            };
            if len < least || at + len > entries.len() {
                return Err(Error::Malformed(offset));
            }
            at += len;
        }
        let madt = Self { entries };
        // ACPI lists an ID below 255 in a Local APIC entry only, so a
        // duplicate is a firmware bug, and starting both entries would send
        // INIT to a CPU already running the kernel under another index.
        // Disabled entries are never started, and firmware pads with them.
        let startable = |cpu: &Cpu| cpu.state != State::Disabled;
        for (i, cpu) in madt.cpus().filter(startable).enumerate() {
            if madt
                .cpus()
                .filter(startable)
                .skip(i + 1)
                .any(|c| c.apic_id == cpu.apic_id)
            {
                return Err(Error::DuplicateId(cpu.apic_id));
            }
        }
        Ok(madt)
    }

    /// Every entry's type and bytes, in the table's order.
    fn entries(&self) -> impl Iterator<Item = (u8, &'a [u8])> + 'a {
        let mut rest = self.entries;
        core::iter::from_fn(move || {
            let (&[kind, len], _) = rest.split_first_chunk()?;
            let (entry, after) = rest.split_at_checked(usize::from(len))?;
            rest = after;
            Some((kind, entry))
        })
    }

    /// Every CPU the Local APIC and Local x2APIC entries list, in the
    /// table's order. One with x2APIC ID 0xffffffff is Disabled whatever
    /// its flags.
    pub fn cpus(&self) -> impl Iterator<Item = Cpu> + 'a {
        self.entries().filter_map(|(kind, entry)| {
            let (apic_id, uid, flags) = match kind {
                LOCAL_APIC => (u32::from(entry[3]), u32::from(entry[2]), le32(entry, 4)?),
                LOCAL_X2APIC => (le32(entry, 4)?, le32(entry, 12)?, le32(entry, 8)?),
                _ => return None,
            };
            // In x2APIC physical mode that ID is the broadcast, so an INIT
            // to it would reach every CPU, the sender included.
            let state = if apic_id == u32::MAX {
                State::Disabled
            } else if flags & ENABLED != 0 {
                State::Enabled
            } else if flags & ONLINE_CAPABLE != 0 {
                State::OnlineCapable
            } else {
                State::Disabled
            };
            Some(Cpu {
                apic_id,
                uid,
                state,
            })
        })
    }

    /// Every IOAPIC the table lists, in its order.
    pub fn io_apics(&self) -> impl Iterator<Item = IoApic> + 'a {
        self.entries().filter_map(|(kind, entry)| {
            if kind != IO_APIC {
                return None;
            }
            Some(IoApic {
                id: entry[2],
                address: u64::from(le32(entry, 4)?),
                gsi_base: le32(entry, 8)?,
            })
        })
    }

    /// Every override entry for an ISA IRQ, in the table's order. Entries
    /// for other buses, or IRQs ISA doesn't have, describe nothing the
    /// kernel routes, and are left out.
    fn isa_entries(&self) -> impl Iterator<Item = IsaEntry> + 'a {
        self.entries()
            .filter(|&(kind, _)| kind == OVERRIDE)
            .filter_map(|(_, entry)| parse_override(entry))
    }

    fn overridden(&self, irq: u8) -> Overridden {
        let mut found = self.isa_entries().filter(|o| o.irq == irq);
        match (found.next(), found.next()) {
            (None, _) => Overridden::No,
            (
                Some(IsaEntry {
                    gsi,
                    mode: Some((trigger, polarity)),
                    ..
                }),
                None,
            ) if !self.isa_entries().any(|o| o.irq != irq && o.gsi == gsi) => {
                Overridden::To(Route {
                    gsi,
                    trigger,
                    polarity,
                })
            }
            _ => Overridden::Unusable,
        }
    }

    /// Every override that routes an ISA IRQ, by IRQ.
    pub fn overrides(&self) -> impl Iterator<Item = Override> + 'a {
        let madt = *self;
        (0..ISA_IRQS).filter_map(move |irq| match madt.overridden(irq) {
            Overridden::To(route) => Some(Override { irq, route }),
            Overridden::No | Overridden::Unusable => None,
        })
    }

    /// Every ISA IRQ whose overrides can't route it, by IRQ: it has more
    /// than one, one with a reserved flag value, or one whose GSI an
    /// override entry of another IRQ, usable or not, also names.
    pub fn unusable_overrides(&self) -> impl Iterator<Item = u8> + 'a {
        let madt = *self;
        (0..ISA_IRQS).filter(move |&irq| matches!(madt.overridden(irq), Overridden::Unusable))
    }

    /// Where ISA IRQ `irq` arrives and how it signals: its override's
    /// route, or else GSI `irq`, edge-triggered and active-high, as ACPI
    /// has ISA IRQs map to the first IOAPIC's inputs. `None` for an IRQ
    /// above 15, for one in [`Madt::unusable_overrides`], and for one whose
    /// GSI an override entry, usable or not, gives to another IRQ, as IRQ
    /// 0's override takes IRQ 2's GSI on most PCs.
    pub fn isa_route(&self, irq: u8) -> Option<Route> {
        if irq >= ISA_IRQS {
            return None;
        }
        match self.overridden(irq) {
            Overridden::To(route) => return Some(route),
            Overridden::Unusable => return None,
            Overridden::No => {}
        }
        let gsi = u32::from(irq);
        if self.isa_entries().any(|o| o.gsi == gsi) {
            return None;
        }
        Some(Route {
            gsi,
            trigger: Trigger::Edge,
            polarity: Polarity::High,
        })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;
    use Polarity::{High, Low};
    use Trigger::{Edge, Level};

    /// Sets the checksum byte at `at` so that `bytes` sums to zero.
    fn seal(bytes: &mut [u8], at: usize) {
        bytes[at] = 0;
        let sum = bytes.iter().fold(0u8, |s, &b| s.wrapping_add(b));
        bytes[at] = sum.wrapping_neg();
    }

    /// A table with `signature`, a header and `body`, its length and
    /// checksum filled in.
    fn table(signature: [u8; 4], body: &[u8]) -> Vec<u8> {
        let mut t = Vec::new();
        t.extend(signature);
        let len = u32::try_from(HEADER_SIZE + body.len()).unwrap();
        t.extend(len.to_le_bytes());
        t.resize(HEADER_SIZE, 0);
        t.extend(body);
        seal(&mut t, 9);
        t
    }

    fn rsdp(revision: u8, xsdt: u64) -> Vec<u8> {
        let mut r = Vec::new();
        r.extend(RSDP_SIGNATURE);
        r.resize(15, 0);
        r.push(revision);
        r.extend(0u32.to_le_bytes());
        r.extend(u32::try_from(RSDP_SIZE).unwrap().to_le_bytes());
        r.extend(xsdt.to_le_bytes());
        r.resize(RSDP_SIZE, 0);
        seal(&mut r[..RSDP_V1_SIZE], 8);
        seal(&mut r, 32);
        r
    }

    fn local_apic(uid: u8, id: u8, flags: u32) -> Vec<u8> {
        let mut e = std::vec![LOCAL_APIC, 8, uid, id];
        e.extend(flags.to_le_bytes());
        e
    }

    fn local_x2apic(id: u32, flags: u32, uid: u32) -> Vec<u8> {
        let mut e = std::vec![LOCAL_X2APIC, 16, 0, 0];
        e.extend(id.to_le_bytes());
        e.extend(flags.to_le_bytes());
        e.extend(uid.to_le_bytes());
        e
    }

    fn io_apic(id: u8, address: u32, gsi_base: u32) -> Vec<u8> {
        let mut e = std::vec![IO_APIC, 12, id, 0];
        e.extend(address.to_le_bytes());
        e.extend(gsi_base.to_le_bytes());
        e
    }

    fn source_override(irq: u8, gsi: u32, flags: u16) -> Vec<u8> {
        let mut e = std::vec![OVERRIDE, 10, 0, irq];
        e.extend(gsi.to_le_bytes());
        e.extend(flags.to_le_bytes());
        e
    }

    fn route(gsi: u32, trigger: Trigger, polarity: Polarity) -> Route {
        Route {
            gsi,
            trigger,
            polarity,
        }
    }

    fn madt(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut body = std::vec![0; MADT_ENTRIES - HEADER_SIZE];
        for e in entries {
            body.extend(e);
        }
        table(*b"APIC", &body)
    }

    #[test]
    fn rsdp_gives_the_xsdt() {
        assert_eq!(xsdt_address(&rsdp(2, 0x7fe1_4000)), Ok(0x7fe1_4000));
    }

    #[test]
    fn rsdp_checks_signature_checksums_and_revision() {
        let mut r = rsdp(2, 0x1000);
        r[0] = b'X';
        assert_eq!(xsdt_address(&r), Err(Error::BadSignature));

        let mut r = rsdp(2, 0x1000);
        r[RSDP_V1_SIZE - 1] ^= 1;
        assert_eq!(xsdt_address(&r), Err(Error::BadChecksum));

        // The extended checksum alone covers the XSDT's address.
        let mut r = rsdp(2, 0x1000);
        r[24] ^= 1;
        assert_eq!(xsdt_address(&r), Err(Error::BadChecksum));

        assert_eq!(xsdt_address(&rsdp(0, 0x1000)), Err(Error::Unsupported(0)));
        assert_eq!(xsdt_address(&rsdp(2, 0x1000)[..30]), Err(Error::Truncated));
    }

    #[test]
    fn xsdt_lists_its_tables() {
        let mut body = Vec::new();
        for addr in [0x1000u64, 0x1_2345_6000] {
            body.extend(addr.to_le_bytes());
        }
        let t = table(*b"XSDT", &body);
        let xsdt = Xsdt::new(&t).unwrap();
        assert_eq!(xsdt.tables().collect::<Vec<_>>(), [0x1000, 0x1_2345_6000]);
    }

    #[test]
    fn xsdt_rejects_a_partial_entry() {
        let t = table(*b"XSDT", &[0; 12]);
        assert_eq!(Xsdt::new(&t).err(), Some(Error::Malformed(HEADER_SIZE + 8)));
    }

    #[test]
    fn tables_check_signature_length_and_checksum() {
        let t = table(*b"FACP", &[]);
        assert_eq!(Xsdt::new(&t).err(), Some(Error::BadSignature));
        let mut t = table(*b"XSDT", &[0; 8]);
        t[HEADER_SIZE] = 1;
        assert_eq!(Xsdt::new(&t).err(), Some(Error::BadChecksum));
        let t = table(*b"XSDT", &[0; 8]);
        assert_eq!(Xsdt::new(&t[..40]).err(), Some(Error::Truncated));
        assert_eq!(table_size(&t[..20]), Err(Error::Truncated));
        assert_eq!(table_size(&t), Ok(44));
        assert_eq!(signature(&t), Some(*b"XSDT"));
    }

    #[test]
    fn madt_lists_both_kinds_of_cpu_and_skips_other_entries() {
        let io_apic = std::vec![1, 12, 0, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0];
        let t = madt(&[
            local_apic(0, 0, ENABLED),
            io_apic,
            local_apic(1, 2, ONLINE_CAPABLE),
            local_x2apic(0x100, ENABLED, 7),
            local_apic(2, 0xff, 0),
        ]);
        let cpus: Vec<_> = Madt::new(&t).unwrap().cpus().collect();
        let cpu = |apic_id, uid, state| Cpu {
            apic_id,
            uid,
            state,
        };
        assert_eq!(
            cpus,
            [
                cpu(0, 0, State::Enabled),
                cpu(2, 1, State::OnlineCapable),
                cpu(0x100, 7, State::Enabled),
                cpu(0xff, 2, State::Disabled),
            ]
        );
    }

    #[test]
    fn madt_rejects_entries_that_overrun_or_are_short() {
        let mut short = local_x2apic(1, ENABLED, 1);
        short[1] = 12;
        short.truncate(12);
        let t = madt(&[local_apic(0, 0, ENABLED), short]);
        assert_eq!(
            Madt::new(&t).err(),
            Some(Error::Malformed(MADT_ENTRIES + 8))
        );

        let mut long = local_apic(0, 0, ENABLED);
        long[1] = 9;
        let t = madt(&[long]);
        assert_eq!(Madt::new(&t).err(), Some(Error::Malformed(MADT_ENTRIES)));

        let t = madt(&[std::vec![LOCAL_APIC]]);
        assert_eq!(Madt::new(&t).err(), Some(Error::Malformed(MADT_ENTRIES)));

        let mut zero = local_apic(0, 0, ENABLED);
        zero[1] = 0;
        let t = madt(&[zero]);
        assert_eq!(Madt::new(&t).err(), Some(Error::Malformed(MADT_ENTRIES)));
    }

    #[test]
    fn madt_rejects_startable_duplicates_only() {
        let t = madt(&[
            local_apic(0, 3, ENABLED),
            local_x2apic(3, ONLINE_CAPABLE, 9),
        ]);
        assert_eq!(Madt::new(&t).err(), Some(Error::DuplicateId(3)));
        // Firmware pads the table with disabled entries that all say 0xff.
        let t = madt(&[local_apic(0, 0xff, 0), local_apic(1, 0xff, 0)]);
        assert!(Madt::new(&t).is_ok());
    }

    #[test]
    fn madt_never_offers_the_broadcast_id_to_start() {
        for flags in [ENABLED, ONLINE_CAPABLE] {
            let t = madt(&[local_apic(0, 0, ENABLED), local_x2apic(u32::MAX, flags, 1)]);
            let madt = Madt::new(&t).unwrap();
            assert!(
                madt.cpus()
                    .all(|cpu| cpu.apic_id != u32::MAX || cpu.state == State::Disabled),
                "flags {flags:#x}"
            );
        }
    }

    #[test]
    fn madt_lists_io_apics_and_overrides() {
        let t = madt(&[
            local_apic(0, 0, ENABLED),
            io_apic(2, 0xfec0_0000, 0),
            io_apic(3, 0xfec0_1000, 24),
            source_override(0, 2, 0),
            source_override(9, 9, 0b1101),
            source_override(11, 30, 0b1111),
        ]);
        let madt = Madt::new(&t).unwrap();
        let chip = |id, address, gsi_base| IoApic {
            id,
            address,
            gsi_base,
        };
        assert_eq!(
            madt.io_apics().collect::<Vec<_>>(),
            [chip(2, 0xfec0_0000, 0), chip(3, 0xfec0_1000, 24)]
        );
        let entry = |irq, route| Override { irq, route };
        assert_eq!(
            madt.overrides().collect::<Vec<_>>(),
            [
                entry(0, route(2, Edge, High)),
                entry(9, route(9, Level, High)),
                entry(11, route(30, Level, Low)),
            ]
        );
    }

    #[test]
    fn isa_irqs_keep_their_own_gsi_unless_overridden() {
        let t = madt(&[source_override(0, 2, 0), source_override(9, 9, 0b1101)]);
        let madt = Madt::new(&t).unwrap();
        assert_eq!(madt.isa_route(0), Some(route(2, Edge, High)));
        assert_eq!(madt.isa_route(1), Some(route(1, Edge, High)));
        assert_eq!(madt.isa_route(9), Some(route(9, Level, High)));
        // IRQ 0 took GSI 2.
        assert_eq!(madt.isa_route(2), None);
        assert_eq!(madt.isa_route(16), None);
    }

    #[test]
    fn madt_rejects_short_io_apics_and_overrides() {
        let mut short = io_apic(0, 0xfec0_0000, 0);
        short[1] = 11;
        short.truncate(11);
        let mut short_override = source_override(1, 1, 0);
        short_override[1] = 9;
        short_override.truncate(9);
        for entry in [short, short_override] {
            let t = madt(&[entry]);
            assert_eq!(Madt::new(&t).err(), Some(Error::Malformed(MADT_ENTRIES)));
        }
    }

    // Firmware bugs here must not stop the CPUs the same table lists from
    // starting, so they cost only the IRQs they name.
    #[test]
    fn bad_overrides_leave_their_irqs_without_a_route() {
        let mut other_bus = source_override(1, 9, 0b1111);
        other_bus[2] = 1;
        let t = madt(&[
            local_apic(0, 0, ENABLED),
            other_bus,
            source_override(16, 3, 0b1111),
            source_override(4, 5, 0b10),
            source_override(6, 6, 0b1000),
            source_override(0, 2, 0),
            source_override(0, 0, 0),
        ]);
        let madt = Madt::new(&t).unwrap();
        assert_eq!(madt.cpus().count(), 1);
        assert_eq!(madt.overrides().collect::<Vec<_>>(), []);
        assert_eq!(madt.unusable_overrides().collect::<Vec<_>>(), [0, 4, 6]);
        // Entries for another bus or IRQ 16 are ignored.
        assert_eq!(madt.isa_route(1), Some(route(1, Edge, High)));
        assert_eq!(madt.isa_route(3), Some(route(3, Edge, High)));
        // Reserved flags, and two overrides for IRQ 0.
        for irq in [4, 6, 0] {
            assert_eq!(madt.isa_route(irq), None, "IRQ {irq}");
        }
        // GSIs that unusable overrides name stay theirs.
        assert_eq!(madt.isa_route(5), None);
        assert_eq!(madt.isa_route(2), None);
    }

    #[test]
    fn overrides_that_share_a_gsi_leave_each_irq_without_a_route() {
        let t = madt(&[
            source_override(3, 10, 0b0101),
            source_override(5, 10, 0b1101),
            // IRQ 6's reserved polarity makes it unusable, but it still
            // names GSI 7.
            source_override(6, 7, 0b10),
            source_override(7, 7, 0),
        ]);
        let madt = Madt::new(&t).unwrap();
        assert_eq!(madt.overrides().collect::<Vec<_>>(), []);
        assert_eq!(madt.unusable_overrides().collect::<Vec<_>>(), [3, 5, 6, 7]);
        for irq in [3, 5, 6, 7, 10] {
            assert_eq!(madt.isa_route(irq), None, "IRQ {irq}");
        }
        assert_eq!(madt.isa_route(1), Some(route(1, Edge, High)));
    }

    #[test]
    fn qemu_q35_routes_isa_irqs_through_one_io_apic() {
        let edge = |gsi| Some(route(gsi, Edge, High));
        let level = |gsi| Some(route(gsi, Level, High));
        let madt = Madt::new(include_bytes!("../data/qemu-q35-smp4.madt")).unwrap();
        let chip = IoApic {
            id: 0,
            address: 0xfec0_0000,
            gsi_base: 0,
        };
        assert_eq!(madt.io_apics().collect::<Vec<_>>(), [chip]);
        let routes: Vec<_> = (0..16).map(|irq| madt.isa_route(irq)).collect();
        assert_eq!(
            routes,
            [
                edge(2),
                edge(1),
                None,
                edge(3),
                edge(4),
                level(5),
                edge(6),
                edge(7),
                edge(8),
                level(9),
                level(10),
                level(11),
                edge(12),
                edge(13),
                edge(14),
                edge(15),
            ]
        );
    }

    #[test]
    fn the_83da_routes_isa_irqs_through_one_io_apic() {
        let edge = |gsi| Some(route(gsi, Edge, High));
        let level = |gsi| Some(route(gsi, Level, High));
        let madt = Madt::new(include_bytes!("../data/83da.madt")).unwrap();
        let chip = IoApic {
            id: 2,
            address: 0xfec0_0000,
            gsi_base: 0,
        };
        assert_eq!(madt.io_apics().collect::<Vec<_>>(), [chip]);
        let routes: Vec<_> = (0..16).map(|irq| madt.isa_route(irq)).collect();
        let mut expected: Vec<_> = (0..16).map(edge).collect();
        expected[0] = edge(2);
        expected[2] = None;
        expected[9] = level(9);
        assert_eq!(routes, expected);
    }

    #[test]
    fn qemu_q35_lists_its_four_cpus() {
        let madt = Madt::new(include_bytes!("../data/qemu-q35-smp4.madt")).unwrap();
        let cpus: Vec<_> = madt.cpus().map(|c| (c.apic_id, c.uid, c.state)).collect();
        let enabled = |id| (id, id, State::Enabled);
        assert_eq!(cpus, [enabled(0), enabled(1), enabled(2), enabled(3)]);
    }

    #[test]
    fn the_83da_lists_18_cpus_and_30_placeholders() {
        let madt = Madt::new(include_bytes!("../data/83da.madt")).unwrap();
        let ids: Vec<_> = madt
            .cpus()
            .filter(|c| c.state == State::Enabled)
            .map(|c| c.apic_id)
            .collect();
        let expected = [
            16, 17, 24, 25, 32, 33, 40, 41, 0, 2, 4, 6, 8, 10, 12, 14, 64, 66,
        ];
        assert_eq!(ids, expected);
        let placeholders = madt
            .cpus()
            .filter(|c| c.state == State::Disabled && c.apic_id == u32::MAX)
            .count();
        assert_eq!(placeholders, 30);
    }
}
