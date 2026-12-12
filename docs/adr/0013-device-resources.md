# 0013. Devices are reached through handles cut from one root resource

- **Status:** Accepted
- **Date:** 2026-12-07, updated 2026-12-15

## Context

Milestone 5 moves drivers to user space, and design.md's User-space drivers section says they hold no unsafe code. A driver needs I/O ports now, interrupts next, and MMIO ranges in milestone 6, and something has to decide which process gets which. The choices were these:

- Whether a driver reaches ports through the TSS's I/O permission bitmap, so that it runs `in` and `out` itself, or through a syscall on a handle.
- Who hands out device resources: the kernel by some policy, or a process holding a handle that grants them.
- Whether two handles may grant the same port, and whether a handle to a port range can be cut into smaller ones.
- How the kernel keeps the ports it uses itself.

## Decision

- **One root resource.** The root resource is a kind of kernel object with no state, and the kernel gives a handle to it only to `init` with read, write, duplicate and transfer rights, as the third handle in the kernel's message to it. Every device resource is cut from it: port ranges here, interrupts and MMIO ranges by later records. Handing a device to a driver is sending it a handle cut from the root.
- **Port I/O is a syscall.** `port_range_create(root, first, count, rights)` cuts a range of `count` ports from `first`, with rights the root handle has, and needs write on the root handle. `port_read(width, range, offset)` and `port_write(width, range, offset, value)` do one access of 1, 2 or 4 bytes at a port named by its offset in the range, and need read and write. There is no I/O bitmap, and IOPL stays 0.
- **Ranges are exclusive.** The kernel tracks the ranges that a handle still names, and a cut that overlaps one fails with `Error::Conflict`. A range is free again when its last handle closes. Only the root cuts; a port range can't be cut further, only duplicated with fewer rights.
- **The kernel withholds its own ports.** The root never grants a port the kernel uses: COM1 at 0x3f8-0x3ff, the PICs at 0x20-0x21 and 0xa0-0xa1, the PIT at 0x40-0x43 and 0x61, the RTC at 0x70-0x71, the POST port 0x80, and 0xf4-0xf7, which the kernel's 4-byte write to QEMU's debug exit device takes. Nor does it grant the aliases Intel's PCHs decode to those PICs, PIT, port B and RTC, which reach the same devices: 0x24-0x3d and 0xa4-0xbd, the first two ports of every four, 0x50-0x53, 0x63, 0x65, 0x67 and 0x74-0x77. A cut holding one fails with `Error::AccessDenied`. A port the kernel starts to use later joins the list.
- **aarch64 has no ports.** Its kernel still gives `init` a root, which grants no port, so every cut fails with `Error::AccessDenied`.

## Consequences

- Each port access costs a syscall. A driver that moves bulk data through ports, such as a PIO disk, would want a batched call, which would be a new syscall and needs no new record.
- Policy is `init`'s: the kernel checks rights and overlaps, and `init`, or a resource server it delegates to, decides which driver gets which ports.
- A driver that dies frees its ports when its handles close, so a restarted driver can cut them again; until then a second driver can't reach them.
- Withholding the kernel's ports doesn't keep a driver from changing what the kernel relies on. PCI configuration space at 0xcf8-0xcff can move a device's BAR, such as the framebuffer's, or turn its decoding off; chipset registers reached through it can move or disable the IOAPIC and HPET; ACPI's fixed-hardware ports can put the machine to sleep or reset it; and a device programmed for DMA can reach any memory. A driver holding such ports is trusted with the whole machine, and `init` decides who gets them.
- Two drivers can't share a port, so devices that share one, such as the i8042's keyboard and mouse, which share 0x60 and 0x64, have one driver.
- design.md's Handles and User-space drivers sections have the syscalls and their errors.
