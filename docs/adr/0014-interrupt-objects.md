# 0014. Interrupts reach user space as objects a driver waits on

- **Status:** Accepted
- **Date:** 2026-12-08

## Context

A driver in user space ([0013](0013-device-resources.md)) needs to know when its device interrupts. Since milestone 5's first item, the IOAPIC routes ISA lines to the boot CPU, which traps with `Trap::Irq` and the line's GSI: a level-triggered line is masked as it traps, and an edge-triggered one stays open, since a masked IOAPIC pin drops edges instead of holding them. The choices were these:

- How an interrupt reaches the driver: a signal on a kernel object, a message on a channel, or an upcall into the driver's code.
- How the driver names the line: by ISA IRQ or by GSI.
- Which lines the root resource grants, and whether two objects may share one.
- What acknowledging does, and what happens to an edge that arrives before it.
- How many threads may wait on one object.

## Decision

- **An interrupt is an object with a signal.** `interrupt_create(root, irq, rights)` cuts an interrupt object for an ISA IRQ from the root resource, as `port_range_create` cuts ports, and needs write on the root handle and rights it has. The object's one signal is `Signals::TRIGGERED`, which the driver waits for with the wait syscall, alongside its channels. `interrupt_ack(interrupt)`, which needs write, clears it and unmasks the line. Waiting needs read, as on every object.
- **An ack without the signal does nothing.** It succeeds, so acknowledging is idempotent and needs no error of its own; a driver that acks twice isn't told.
- **Lines are named by ISA IRQ.** The kernel translates the IRQ to its GSI through the MADT's overrides, which user space can't read. An IRQ above 15, or one with no line on this machine, fails with `Error::OutOfRange`. Other kinds of interrupt, such as MSI-X, need a record of their own.
- **The kernel withholds its own devices' IRQs.** The root never grants IRQ 0 (the PIT), 4 (COM1) or 8 (the RTC), whose ports it withholds; a create for one fails with `Error::AccessDenied`. The arch crate lists them, `Platform::withheld_irqs`. aarch64 has no ISA lines and withholds all 16.
- **One object per line.** While a handle names an interrupt object, its line is open and a second create for the IRQ fails with `Error::Conflict`. When the last handle closes, the kernel closes the line and the IRQ is free again.
- **Nothing allocates on the interrupt path.** The trap finds the line's state in a static table indexed by ISA IRQ, under a lock ranked above every lock taken with interrupts on and below the scheduler's, sets the signal and unparks the waiters. Their list grows in the wait syscall, outside that lock. A trap for a line no object holds, one already in flight as its object closed, is ignored.
- **An edge while triggered keeps the signal once.** A trap that comes while the signal is set marks the line as triggered again, and the next ack clears that mark instead of the signal. A driver can't lose an edge that comes between servicing the device and acknowledging, and several edges before it wakes cost at most one extra wake.
- **Any number of threads may wait** on one object, as on channels and processes.

## Consequences

- Each interrupt costs the driver a wait and an ack syscall, plus the port syscalls that service the device.
- All lines go to CPU 0 until MSI-X routing in milestone 6, so a driver's wake crosses to its own CPU with a wake IPI when it runs elsewhere.
- An interrupt in flight as its object closes can raise the next object on that line once; a driver handles it as any wake that finds its device idle.
- Lines no ISA IRQ arrives on, such as PCI's INTx lines, can't be opened: their trigger mode and polarity are in the ACPI namespace's AML, which the kernel doesn't read.
- design.md's User-space drivers section has the syscalls and their errors.
