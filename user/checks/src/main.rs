//! Checks the process-building, memory-copy, send, receive, wait, port,
//! interrupt and framebuffer syscalls and `Mapping` from Rust, what they do
//! and how they fail, and that the loader refuses a file past the ramdisk's
//! end. A
//! kernel test runs it as the kernel runs init, and a check that fails
//! panics, which exits with status 101 after logging where. A normal boot
//! never runs it.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use thisos_rt::{
    Channel, Error, Handle, Mapping, Memory, Process, ReadOnly, ReadWrite, ReceiveError, Resource,
    Rights, Signals, Start, USER_SPACE_END,
};
use thisos_ustar::BLOCK;

thisos_rt::entry!(main);

/// Where the children's code goes, lld's default base, as for programs.
const CODE: u64 = 0x20_0000;

/// Code that exits with its argument, the handle it started with, through
/// syscall 0: `xor eax, eax; syscall` on x86_64.
#[cfg(target_arch = "x86_64")]
const EXIT_WITH_ARG: &[u8] = &[0x31, 0xc0, 0x0f, 0x05];
/// `mov x8, #0; svc #0` on aarch64.
#[cfg(target_arch = "aarch64")]
const EXIT_WITH_ARG: &[u8] = &[0x08, 0x00, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4];

/// Code that raises an undefined-instruction exception: `ud2` on x86_64.
#[cfg(target_arch = "x86_64")]
const INVALID: &[u8] = &[0x0f, 0x0b];
/// `udf #0` on aarch64.
#[cfg(target_arch = "aarch64")]
const INVALID: &[u8] = &[0x00, 0x00, 0x00, 0x00];

/// The handle a new process's one handle gets: the first slot of an empty
/// table, at generation 1.
const FIRST_HANDLE: u64 = 1 << 16;

fn main(Start { handles, .. }: Start) -> u64 {
    let Ok([_process, ramdisk, root]) = <[_; 3]>::try_from(handles) else {
        panic!("the kernel started checks without three handles");
    };
    memory_copies();
    mappings();
    the_ramdisk_is_read_only(&ramdisk.cast());
    the_loader_refuses_a_file_past_the_ramdisk();
    building_a_process();
    starting_a_process();
    process_ends();
    waits_ask_for_signals_their_objects_have();
    short_receives_give_the_message_size();
    no_send_closes_a_cycle_of_endpoints();
    let root = root.cast();
    port_ranges(&root);
    interrupts(&root);
    the_framebuffer(&root);
    0
}

fn ok<T>(result: Result<T, Error>) -> T {
    match result {
        Ok(value) => value,
        Err(e) => panic!("{e:?}"),
    }
}

fn memory(size: usize) -> Handle<Memory> {
    ok(Handle::<Memory>::create(size))
}

fn channel() -> (Handle<Channel>, Handle<Channel>) {
    ok(Handle::<Channel>::create())
}

/// A process with `code` mapped at [`CODE`], not started.
fn process_with(code: &[u8]) -> (Handle<Process>, Handle<Memory>) {
    let process = ok(Handle::<Process>::create());
    let memory = memory(4096);
    ok(memory.write(0, code));
    ok(process.map_into(&memory, 0, 4096, CODE, Rights::READ | Rights::EXECUTE));
    (process, memory)
}

fn memory_copies() {
    let object = memory(8192);
    ok(object.write(4094, b"abcd"));
    let mut buf = [0xff; 6];
    ok(object.read(4093, &mut buf));
    assert_eq!(&buf, b"\0abcd\0", "a copy across frames");
    let mut stack = [0; 8192];
    let start = stack.as_ptr().addr();
    let edge = (start + 3).next_multiple_of(4096) - start;
    let across = &mut stack[edge - 3..edge + 3];
    across.copy_from_slice(b"ghijkl");
    ok(object.write(100, across));
    across.fill(0);
    ok(object.read(100, across));
    assert_eq!(&*across, b"ghijkl", "copies across stack pages");
    ok(object.read(8192, &mut []));
    assert_eq!(object.write(8190, b"abc"), Err(Error::OutOfRange));
    assert_eq!(object.read(8193, &mut []), Err(Error::OutOfRange));
    assert_eq!(object.read(usize::MAX, &mut [0]), Err(Error::OutOfRange));

    let read_only = ok(object.duplicate(Rights::READ));
    assert_eq!(read_only.write(0, b"a"), Err(Error::AccessDenied));
    let write_only = ok(object.duplicate(Rights::WRITE));
    assert_eq!(write_only.read(0, &mut [0]), Err(Error::AccessDenied));
    let (endpoint, _) = channel();
    let endpoint: Handle<Memory> = endpoint.into_unknown().cast();
    assert_eq!(endpoint.read(0, &mut [0]), Err(Error::WrongType));
}

fn mappings() {
    let object = memory(8192);
    let whole = ok(Mapping::<ReadWrite>::new(&object, 0, 8192));
    // Mapped twice at once, the second time from its second page.
    let second = ok(Mapping::<ReadOnly>::new(&object, 4096, 4096));
    whole.write_u32(4096, 0x0403_0201);
    whole.write_u8(4100, 5);
    assert_eq!(second.read_u8(1), 2, "a byte of a u32");
    assert_eq!(second.read_u64(0), 0x05_0403_0201, "a u32 and a byte");
    whole.write_u64(8184, u64::MAX);
    assert_eq!(second.read_u32(4092), u32::MAX, "the last 4 bytes");
    let mut buf = [0; 5];
    ok(object.read(4096, &mut buf));
    assert_eq!(buf, [1, 2, 3, 4, 5], "what a mapping wrote");
    ok(object.write(0, b"abcd"));
    assert_eq!(whole.read_u32(0), u32::from_le_bytes(*b"abcd"));

    let map = |offset, len| Mapping::<ReadOnly>::new(&object, offset, len).err();
    assert_eq!(map(1, 4096), Some(Error::BadAddress), "from byte 1");
    assert_eq!(map(0, 0), Some(Error::OutOfRange), "no bytes");
    assert_eq!(map(4096, 8192), Some(Error::OutOfRange), "past the end");
    let read_only = ok(object.duplicate(Rights::READ));
    let writable = Mapping::<ReadWrite>::new(&read_only, 0, 4096).err();
    assert_eq!(writable, Some(Error::AccessDenied), "a read-only handle");

    // A mapping outlives its handles, and a dropped one is unmapped: until
    // then W^X keeps the object from being mapped executable.
    let process = ok(Handle::<Process>::create());
    let execute = Rights::READ | Rights::EXECUTE;
    let run = || process.map_into(&object, 0, 4096, CODE, execute);
    assert_eq!(run(), Err(Error::Conflict), "code mapped writable");
    drop(whole);
    ok(run());
    let writable = Mapping::<ReadWrite>::new(&object, 0, 4096).err();
    assert_eq!(writable, Some(Error::Conflict), "writable code");
    drop((process, object, read_only));
    assert_eq!(second.read_u8(4), 5, "a mapping without a handle");
}

fn the_ramdisk_is_read_only(ramdisk: &Handle<Memory>) {
    let mut magic = [0; 6];
    ok(ramdisk.read(257, &mut magic));
    assert_eq!(&magic, b"ustar\0", "the ramdisk's first header");
    assert_eq!(ramdisk.write(0, b"x"), Err(Error::AccessDenied));
}

fn the_loader_refuses_a_file_past_the_ramdisk() {
    let mut header = [0; BLOCK];
    header[..3].copy_from_slice(b"big");
    // The size field: 8 GiB - 1, far more than QEMU's memory.
    header[124..136].copy_from_slice(b"77777777777\0");
    header[156] = b'0';
    header[257..265].copy_from_slice(b"ustar\x0000");
    header[148..156].fill(b' ');
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    let ramdisk = memory(4096);
    ok(ramdisk.write(0, &header));
    assert!(
        matches!(
            thisos_loader::load(&ramdisk, "big"),
            Err(thisos_loader::Error::Ramdisk(
                thisos_ustar::Error::Truncated
            ))
        ),
        "the loader took a file past the ramdisk's end"
    );
}

fn building_a_process() {
    let (process, code) = process_with(EXIT_WITH_ARG);
    let map = |memory: &Handle<Memory>, offset, len, addr, rights| {
        process.map_into(memory, offset, len, addr, rights)
    };
    assert_eq!(
        map(&code, 0, 4096, CODE, Rights::READ),
        Err(Error::AddressInUse)
    );
    assert_eq!(
        map(&code, 4096, 4096, 0x30_0000, Rights::READ),
        Err(Error::OutOfRange)
    );
    assert_eq!(
        map(&code, 0, 4096, CODE + 1, Rights::READ),
        Err(Error::BadAddress)
    );
    assert_eq!(
        map(&code, 0, 4096, 0x30_0000, Rights::READ | Rights::WRITE),
        Err(Error::Conflict),
        "W^X across processes"
    );
    // Writing code that runs would get around W^X as a writable mapping
    // would.
    assert_eq!(code.write(0, INVALID), Err(Error::Conflict));
    let no_execute = ok(code.duplicate(Rights::READ | Rights::DUPLICATE));
    assert_eq!(
        map(
            &no_execute,
            0,
            4096,
            0x30_0000,
            Rights::READ | Rights::EXECUTE
        ),
        Err(Error::AccessDenied)
    );

    let reader = ok(process.duplicate(Rights::READ));
    assert_eq!(
        reader.map_into(&code, 0, 4096, 0x30_0000, Rights::READ),
        Err(Error::AccessDenied)
    );
    let (endpoint, _) = channel();
    let endpoint: Handle<Process> = endpoint.into_unknown().cast();
    assert_eq!(
        endpoint.map_into(&code, 0, 4096, 0x30_0000, Rights::READ),
        Err(Error::WrongType)
    );
    assert_eq!(process.exit_status(), Err(Error::ShouldWait));

    // A process that never starts frees its space with its last handle,
    // and its mappings with it, so the code may be written again.
    drop((process, reader));
    ok(code.write(0, INVALID));
}

fn starting_a_process() {
    let (process, _code) = process_with(EXIT_WITH_ARG);
    let (end, _) = channel();
    let (e, end) = process.start(0, USER_SPACE_END, end, None).unwrap_err();
    assert_eq!(e, Error::BadAddress, "an entry outside user space");
    let (e, end) = process
        .start(CODE, USER_SPACE_END + 1, end, None)
        .unwrap_err();
    assert_eq!(e, Error::BadAddress, "a stack outside user space");
    let mut end = end;
    ok(end.restrict(Rights::READ | Rights::WRITE));
    let (e, end) = process.start(CODE, USER_SPACE_END, end, None).unwrap_err();
    assert_eq!(e, Error::AccessDenied, "a start handle without transfer");
    // It came back, and is still this process's.
    drop(end);
    let reader = ok(process.duplicate(Rights::READ));
    let (end, _) = channel();
    let (e, end) = reader.start(CODE, USER_SPACE_END, end, None).unwrap_err();
    assert_eq!(e, Error::AccessDenied, "a process handle without write");
    let (e, end) = process
        .start(CODE, USER_SPACE_END, end, Some(1 << 20))
        .unwrap_err();
    assert_eq!(e, Error::OutOfRange, "a CPU that isn't running");

    ok(process
        .start(CODE, USER_SPACE_END, end, None)
        .map_err(|(e, _)| e));
    let (another, _) = channel();
    let (e, _) = process
        .start(CODE, USER_SPACE_END, another, None)
        .unwrap_err();
    assert_eq!(e, Error::Started);
    let other = memory(4096);
    assert_eq!(
        process.map_into(&other, 0, 4096, 0x30_0000, Rights::READ),
        Err(Error::Started)
    );
    assert_eq!(ok(process.wait(Signals::ENDED, None)), Signals::ENDED);
    assert_eq!(
        process.exit_status(),
        Ok(FIRST_HANDLE),
        "it exits with its handle"
    );
}

fn process_ends() {
    let (process, _code) = process_with(INVALID);
    let (end, _) = channel();
    ok(process
        .start(CODE, USER_SPACE_END, end, None)
        .map_err(|(e, _)| e));
    let writer = ok(process.duplicate(Rights::WRITE));
    assert_eq!(writer.exit_status(), Err(Error::AccessDenied));
    assert_eq!(writer.wait(Signals::ENDED, None), Err(Error::AccessDenied));
    assert_eq!(ok(process.wait(Signals::ENDED, None)), Signals::ENDED);
    assert_eq!(process.exit_status(), Err(Error::Killed));
    // ENDED stays.
    assert_eq!(
        ok(process.wait(Signals::ENDED, Some(core::time::Duration::ZERO))),
        Signals::ENDED
    );
}

// A signal the object can never have would leave the wait to its timeout,
// and with none, waiting for good.
fn waits_ask_for_signals_their_objects_have() {
    let now = Some(core::time::Duration::ZERO);
    let (endpoint, _peer) = channel();
    let process = ok(Handle::<Process>::create());
    for (wanted, what) in [
        (Signals::NONE, "no signal on an endpoint"),
        (Signals::ENDED, "ENDED on an endpoint"),
        (
            Signals::READABLE | Signals::ENDED,
            "an endpoint signal and ENDED on an endpoint",
        ),
    ] {
        assert_eq!(endpoint.wait(wanted, now), Err(Error::BadSignals), "{what}");
    }
    for (wanted, what) in [
        (Signals::NONE, "no signal on a process"),
        (Signals::READABLE, "READABLE on a process"),
    ] {
        assert_eq!(process.wait(wanted, now), Err(Error::BadSignals), "{what}");
    }
    // Nothing could end it, so it fails at once rather than block for good.
    assert_eq!(
        thisos_rt::wait(&mut [], None),
        Err(Error::BadSignals),
        "no items, for good"
    );
    let ten_ms = Some(core::time::Duration::from_millis(10));
    assert_eq!(
        thisos_rt::wait(&mut [], ten_ms),
        Err(Error::TimedOut),
        "no items for 10 ms"
    );
}

fn short_receives_give_the_message_size() {
    let (first, second) = channel();
    let (carried, _peer) = channel();
    ok(first
        .send(b"hello", vec![carried.into_unknown()])
        .map_err(|(e, _)| e));
    let short = second.receive_into(&mut [0; 2]).map(|_| ());
    let sizes = ReceiveError::TooSmall {
        bytes: 5,
        handles: 1,
    };
    assert_eq!(short, Err(sizes), "a receive into 2 bytes");
    // An empty Vec has room for nothing, so this takes receive's retry.
    let mut bytes = Vec::new();
    let handles = ok(second.receive(&mut bytes));
    assert_eq!(&bytes, b"hello", "the message after a short receive");
    assert_eq!(handles.len(), 1, "its handles");
}

/// An endpoint at which an endpoint waits can't be sent until that one is
/// received, so no two endpoints end up queued at each other with nothing
/// left to free them. Other handles waiting don't count.
fn no_send_closes_a_cycle_of_endpoints() {
    let (a, to_a) = channel();
    let (b, to_b) = channel();
    ok(to_a.send(b"", vec![b.into_unknown()]).map_err(|(e, _)| e));
    let Err((e, mut back)) = to_b.send(b"", vec![a.into_unknown()]) else {
        panic!("sent an endpoint while an endpoint waited at it");
    };
    assert_eq!(e, Error::Cycle, "an endpoint with an endpoint waiting");
    let Some(a) = back.pop() else {
        panic!("the refused handle didn't come back");
    };
    let a: Handle<Channel> = a.cast();
    let mut bytes = Vec::new();
    let waiting = ok(a.receive(&mut bytes));
    assert_eq!(waiting.len(), 1, "the endpoint that waited");
    ok(to_b.send(b"", vec![a.into_unknown()]).map_err(|(e, _)| e));
    let (c, to_c) = channel();
    ok(to_c
        .send(b"", vec![memory(4096).into_unknown()])
        .map_err(|(e, _)| e));
    ok(to_b.send(b"", vec![c.into_unknown()]).map_err(|(e, _)| e));
}

/// PCI's `CONFIG_ADDRESS`, which reads back what a 4-byte write left in it,
/// but for reserved bits, and which the kernel doesn't use.
const CONFIG_ADDRESS: u16 = 0xcf8;

#[cfg(target_arch = "aarch64")]
fn port_ranges(root: &Handle<Resource>) {
    let cut = root.ports(CONFIG_ADDRESS, 4, Rights::READ).map(|_| ());
    assert_eq!(cut, Err(Error::AccessDenied), "a port on aarch64");
}

#[cfg(target_arch = "x86_64")]
fn port_ranges(root: &Handle<Resource>) {
    let rights = Rights::READ | Rights::WRITE | Rights::DUPLICATE;
    let cut = |first, count, rights| root.ports(first, count, rights).map(|_| ());
    assert_eq!(cut(0x3f8, 8, rights), Err(Error::AccessDenied), "COM1");
    assert_eq!(cut(0x3f0, 0, rights), Err(Error::OutOfRange), "no ports");
    assert_eq!(
        cut(0xfff0, 0x11, rights),
        Err(Error::OutOfRange),
        "past 0xffff"
    );
    let all = rights | Rights::EXECUTE;
    assert_eq!(
        cut(CONFIG_ADDRESS, 4, all),
        Err(Error::BadRights),
        "execute"
    );
    let write_root = ok(root.duplicate(Rights::WRITE));
    let cut = write_root
        .ports(CONFIG_ADDRESS, 4, Rights::READ)
        .map(|_| ());
    assert_eq!(cut, Err(Error::BadRights), "read from a write-only root");
    let read_root = ok(root.duplicate(Rights::READ));
    let cut = read_root.ports(CONFIG_ADDRESS, 4, Rights::READ).map(|_| ());
    assert_eq!(cut, Err(Error::AccessDenied), "a cut from a read-only root");
    let wrong: Handle<Resource> = memory(4096).into_unknown().cast();
    let cut = wrong.ports(CONFIG_ADDRESS, 4, Rights::READ).map(|_| ());
    assert_eq!(
        cut,
        Err(Error::WrongType),
        "a memory object cut as the root"
    );
    let wrong: Handle<thisos_rt::Ports> = memory(4096).into_unknown().cast();
    assert_eq!(
        wrong.read_u8(0),
        Err(Error::WrongType),
        "a memory object read"
    );

    let config = ok(root.ports(CONFIG_ADDRESS, 4, rights));
    let overlap = root.ports(CONFIG_ADDRESS + 3, 1, rights).map(|_| ());
    assert_eq!(overlap, Err(Error::Conflict), "a port of a live range");
    assert_eq!(config.read_u32(1), Err(Error::OutOfRange), "4 bytes at 1");
    assert_eq!(config.read_u8(4), Err(Error::OutOfRange), "a byte at 4");
    let old = ok(config.read_u32(0));
    let value = 0x8000_0010;
    ok(config.write_u32(0, value));
    assert_eq!(config.read_u32(0), Ok(value), "CONFIG_ADDRESS read back");
    ok(config.write_u32(0, old));
    let read_only = ok(config.duplicate(Rights::READ));
    assert_eq!(read_only.read_u32(0), Ok(old), "through a read-only handle");
    assert_eq!(
        read_only.write_u32(0, 0),
        Err(Error::AccessDenied),
        "a write"
    );
    let write_only = ok(config.duplicate(Rights::WRITE));
    assert_eq!(write_only.read_u32(0), Err(Error::AccessDenied), "a read");
    drop((config, read_only));
    let held = root.ports(CONFIG_ADDRESS, 4, rights).map(|_| ());
    assert_eq!(held, Err(Error::Conflict), "a range one handle still holds");
    drop(write_only);
    ok(root.ports(CONFIG_ADDRESS, 4, rights));
}

/// COM2's IRQ, which no device on QEMU or the test laptop raises: neither
/// has a COM2.
const COM2_IRQ: u8 = 3;

#[cfg(target_arch = "aarch64")]
fn interrupts(root: &Handle<Resource>) {
    let cut = root.interrupt(COM2_IRQ, Rights::READ).map(|_| ());
    assert_eq!(cut, Err(Error::AccessDenied), "an IRQ on aarch64");
    let cut = root.interrupt(16, Rights::READ).map(|_| ());
    assert_eq!(cut, Err(Error::OutOfRange), "IRQ 16 on aarch64");
}

#[cfg(target_arch = "x86_64")]
fn interrupts(root: &Handle<Resource>) {
    let rights = Rights::READ | Rights::WRITE | Rights::DUPLICATE;
    let cut = |irq, rights| root.interrupt(irq, rights).map(|_| ());
    for (irq, what) in [(0, "the PIT's"), (4, "COM1's"), (8, "the RTC's")] {
        assert_eq!(cut(irq, rights), Err(Error::AccessDenied), "{what} IRQ");
    }
    assert_eq!(cut(16, rights), Err(Error::OutOfRange), "IRQ 16");
    // IRQ 0 takes IRQ 2's line on QEMU and the test laptop.
    assert_eq!(cut(2, rights), Err(Error::OutOfRange), "IRQ 2");
    assert_eq!(
        cut(COM2_IRQ, rights | Rights::EXECUTE),
        Err(Error::BadRights),
        "execute"
    );
    let read_root = ok(root.duplicate(Rights::READ));
    let cut_read = read_root.interrupt(COM2_IRQ, Rights::READ).map(|_| ());
    assert_eq!(
        cut_read,
        Err(Error::AccessDenied),
        "a cut from a read-only root"
    );
    let wrong: Handle<thisos_rt::Interrupt> = memory(4096).into_unknown().cast();
    assert_eq!(wrong.ack(), Err(Error::WrongType), "a memory object acked");

    let now = Some(core::time::Duration::ZERO);
    let com2 = ok(root.interrupt(COM2_IRQ, rights));
    assert_eq!(cut(COM2_IRQ, rights), Err(Error::Conflict), "a held IRQ");
    assert_eq!(
        com2.wait(Signals::TRIGGERED, now),
        Err(Error::TimedOut),
        "a line with no device"
    );
    assert_eq!(
        com2.wait(Signals::READABLE, now),
        Err(Error::BadSignals),
        "READABLE on an interrupt"
    );
    assert_eq!(com2.ack(), Ok(()), "an ack with no signal");
    assert_eq!(
        com2.wait(Signals::TRIGGERED, now),
        Err(Error::TimedOut),
        "a line acked with no signal"
    );
    let read_only = ok(com2.duplicate(Rights::READ));
    assert_eq!(read_only.ack(), Err(Error::AccessDenied), "an ack");
    let write_only = ok(com2.duplicate(Rights::WRITE));
    assert_eq!(
        write_only.wait(Signals::TRIGGERED, now),
        Err(Error::AccessDenied),
        "a wait"
    );
    drop((com2, read_only));
    assert_eq!(
        cut(COM2_IRQ, rights),
        Err(Error::Conflict),
        "an IRQ one handle still holds"
    );
    drop(write_only);
    ok(root.interrupt(COM2_IRQ, rights));
}

#[cfg(target_arch = "aarch64")]
fn the_framebuffer(root: &Handle<Resource>) {
    let cut = root.framebuffer(Rights::READ).map(|_| ());
    assert_eq!(cut, Err(Error::AccessDenied), "the framebuffer on aarch64");
}

#[cfg(target_arch = "x86_64")]
fn the_framebuffer(root: &Handle<Resource>) {
    let rights = Rights::READ | Rights::WRITE | Rights::DUPLICATE;
    let cut = |rights| root.framebuffer(rights).map(|_| ());
    assert_eq!(cut(rights | Rights::EXECUTE), Err(Error::BadRights));
    let read_root = ok(root.duplicate(Rights::READ));
    let refused = read_root.framebuffer(Rights::READ).map(|_| ());
    assert_eq!(refused, Err(Error::AccessDenied), "from a read-only root");
    let wrong: Handle<Resource> = memory(4096).into_unknown().cast();
    let refused = wrong.framebuffer(Rights::READ).map(|_| ());
    assert_eq!(refused, Err(Error::WrongType), "from a memory object");
    let ram = memory(4096);
    assert_eq!(ram.framebuffer_info(), Err(Error::WrongType), "RAM's info");

    let screen = ok(root.framebuffer(rights));
    assert_eq!(cut(rights), Err(Error::Conflict), "a second cut");
    let info = ok(screen.framebuffer_info());
    let size = |value| ok(usize::try_from(value).map_err(|_| Error::OutOfRange));
    let (width, height) = (size(info.width), size(info.height));
    let (line, offset, len) = (4 * size(info.stride), size(info.offset), size(info.len));
    assert!(width > 0 && height > 0 && 4 * width <= line, "{info:?}");
    assert!(offset < line && offset + height * line <= len, "{info:?}");
    let write_only = ok(screen.duplicate(Rights::WRITE));
    assert_eq!(write_only.framebuffer_info(), Err(Error::AccessDenied));
    assert_eq!(screen.read(0, &mut [0]), Err(Error::WrongType), "a copy");
    assert_eq!(screen.write(0, &[0]), Err(Error::WrongType), "a copy in");
    let process = ok(Handle::<Process>::create());
    let executable = process.map_into(&screen, 0, 4096, CODE, Rights::READ | Rights::EXECUTE);
    assert_eq!(executable, Err(Error::AccessDenied), "executable pixels");
    let past = Mapping::<ReadOnly>::new(&screen, len, 4096).err();
    assert_eq!(past, Some(Error::OutOfRange), "past the last page");

    let pixels = ok(Mapping::<ReadWrite>::new(&screen, 0, len));
    let corners = [
        offset,
        offset + 4 * (width - 1),
        offset + (height - 1) * line,
        offset + (height - 1) * line + 4 * (width - 1),
    ];
    for (at, color) in corners
        .into_iter()
        .zip([0x00ff_0000, 0xff00, 0xff, 0x00ff_ffff])
    {
        assert_eq!(pixels.read_u32(at), 0, "the pixel at {at} isn't cleared");
        pixels.write_u32(at, color);
        assert_eq!(pixels.read_u32(at), color, "the pixel at {at}");
    }
    drop((screen, write_only));
    assert_eq!(
        cut(rights),
        Err(Error::Conflict),
        "a cut while it is mapped"
    );
    drop(pixels);
    let again = ok(root.framebuffer(rights));
    let pixels = ok(Mapping::<ReadOnly>::new(&again, 0, len));
    assert_eq!(pixels.read_u32(corners[3]), 0, "the last picture shows");
}
