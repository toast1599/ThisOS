//! The first process. It starts a `hello` on each CPU with the argument
//! `CPU n` and waits for them to exit, and starts `fault` and waits for the
//! kernel to kill it. Then it starts `ping` and `pong` with the ends of one
//! channel, both on one CPU, where `ping` times every round trip; then a
//! pair for each other CPU, with `ping` on that same CPU and `pong` on the
//! other, where it times the 16-byte one. Once the last pair has ended it
//! starts `i8042`, says whether the keyboard works and ends it, and then
//! starts `serial` on COM2, writes every time and how each program ended
//! to it, and waits for it to end; then it prints them.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use thisos_rt::{
    Channel, Error, Handle, Memory, Process, Resource, Rights, Signals, Start, Unknown, println,
};

thisos_rt::entry!(main);

/// COM2's first port and its ISA IRQ.
const COM2: u16 = 0x2f8;
const COM2_IRQ: u8 = 3;

/// The i8042's data port, its status and command port, and its keyboard's
/// ISA IRQ. The kernel keeps ports between the two.
const I8042_DATA: u16 = 0x60;
const I8042_CONTROL: u16 = 0x64;
const KEYBOARD_IRQ: u8 = 1;

fn main(Start { args, handles }: Start) -> u64 {
    // The kernel's arguments are init's name and the number of CPUs
    // running, and its handles are init's own process, which it has no use
    // for, the ramdisk and the root resource.
    let [_, cpus] = &args[..] else {
        panic!("the kernel started init with arguments {args:?}");
    };
    let Ok(cpus) = cpus.parse::<usize>() else {
        panic!("the kernel's CPU count {cpus:?} isn't a number");
    };
    let Ok([_process, ramdisk, root]) = <[_; 3]>::try_from(handles) else {
        panic!("the kernel started init without three handles");
    };
    let ramdisk: Handle<Memory> = ramdisk.cast();
    let root: Handle<Resource> = root.cast();

    let hellos: Vec<_> = (0..cpus).map(|cpu| greet(&ramdisk, cpu)).collect();
    let fault = start(&ramdisk, &["fault"], Vec::new(), None);

    let hellos = hellos_ended(hellos);
    let fault = match end(&fault) {
        Ok(status) => format!("fault exited with status {status:#x}"),
        Err(Error::Killed) => String::from("fault was killed"),
        Err(e) => panic!("fault's status: {e:?}"),
    };
    // The boot CPU runs the kernel's own threads, so ping stays off it
    // where there is another CPU.
    let home = usize::from(cpus > 1);
    let mut lines = vec![format!("ping and pong on CPU {home}:")];
    let mut ends = Vec::new();
    for cpu in core::iter::once(home).chain((0..cpus).filter(|&cpu| cpu != home)) {
        ends.push((cpu, talk(&ramdisk, home, cpu, &mut lines)));
    }
    lines.push(format!("{hellos}, {fault}, {}", talked(&ends)));
    check_keyboard(&ramdisk, &root);
    // Printed only once every pair and serial have ended, so that the
    // kernel's lines for each end don't come between them, one screen
    // holds them all, and the summary is the last.
    write_com2(&ramdisk, &root, &lines);
    for line in &lines {
        println!("init: {line}");
    }
    0
}

/// Starts `i8042`, waits until the keyboard is set up or the driver has
/// given up, closes init's end, which ends the driver, and prints how it
/// went. Where the root resource grants no ports, as on aarch64, it says so
/// and does nothing else.
fn check_keyboard(ramdisk: &Handle<Memory>, root: &Handle<Resource>) {
    let rights = Rights::READ | Rights::WRITE | Rights::TRANSFER;
    let mut handles = Vec::new();
    for port in [I8042_DATA, I8042_CONTROL] {
        match root.ports(port, 1, rights) {
            Ok(ports) => handles.push(ports.into_unknown()),
            Err(Error::AccessDenied) => {
                println!("init: i8042: cutting port {port:#x} failed: AccessDenied");
                return;
            }
            Err(e) => panic!("cutting port {port:#x} failed: {e:?}"),
        }
    }
    match root.interrupt(KEYBOARD_IRQ, rights) {
        Ok(irq) => handles.push(irq.into_unknown()),
        Err(e) => {
            println!("init: i8042: cutting IRQ {KEYBOARD_IRQ} failed: {e:?}");
            return;
        }
    }
    let (keys, client) = channel();
    handles.push(client.into_unknown());
    let driver = start(ramdisk, &["i8042"], handles, None);
    if let Err(e) = keys.wait(Signals::READABLE | Signals::PEER_CLOSED, None) {
        panic!("waiting for i8042 failed: {e:?}");
    }
    drop(keys);
    match end(&driver) {
        Ok(0) => println!("init: i8042: the keyboard is ready"),
        Ok(1) => println!("init: i8042: no controller at {I8042_CONTROL:#x}"),
        Ok(2) => println!("init: i8042: setting up the keyboard failed"),
        Ok(status) => println!("init: i8042 exited with status {status:#x}"),
        Err(e) => panic!("i8042's status: {e:?}"),
    }
}

/// Starts `serial` with COM2's ports and IRQ, sends it `lines`, each after
/// `init: ` and before CRLF, closes init's end and waits for the driver to
/// end, which it does once they are in the UART, at once if there is no
/// UART, or after a second without its interrupt. Where the root resource
/// grants no ports, as on aarch64, it says so and does nothing else.
fn write_com2(ramdisk: &Handle<Memory>, root: &Handle<Resource>, lines: &[String]) {
    let rights = Rights::READ | Rights::WRITE | Rights::TRANSFER;
    let ports = match root.ports(COM2, 8, rights) {
        Ok(ports) => ports,
        // Printed on aarch64 too, so that a denied cut on x86_64, where
        // the ports exist, can't pass for it.
        Err(Error::AccessDenied) => {
            println!("init: serial: cutting COM2's ports failed: AccessDenied");
            return;
        }
        Err(e) => panic!("cutting COM2's ports failed: {e:?}"),
    };
    // A machine whose IOAPIC has no line for IRQ 3 still boots.
    let irq = match root.interrupt(COM2_IRQ, rights) {
        Ok(irq) => irq,
        Err(e) => {
            println!("init: serial: cutting IRQ {COM2_IRQ} failed: {e:?}");
            return;
        }
    };
    let (com2, client) = channel();
    let handles = vec![
        ports.into_unknown(),
        irq.into_unknown(),
        client.into_unknown(),
    ];
    let serial = start(ramdisk, &["serial"], handles, None);
    let mut text = String::new();
    for line in lines {
        text.push_str("init: ");
        text.push_str(line);
        text.push_str("\r\n");
    }
    // A driver that found no UART has already closed its end.
    match com2.send(text.as_bytes(), Vec::new()) {
        Ok(()) | Err((Error::PeerClosed, _)) => {}
        Err((e, _)) => panic!("sending serial init's lines failed: {e:?}"),
    }
    drop(com2);
    match end(&serial) {
        Ok(0) => {}
        Ok(1) => println!("init: serial: no UART at {COM2:#x}"),
        Ok(2) => println!("init: serial: no interrupt from the UART at {COM2:#x}"),
        Ok(status) => println!("init: serial exited with status {status:#x}"),
        Err(e) => panic!("serial's status: {e:?}"),
    }
}

/// Starts a `hello` on `cpu` with the argument `CPU n`, and returns the
/// CPU, the argument's length, and the process.
fn greet(ramdisk: &Handle<Memory>, cpu: usize) -> (usize, usize, Handle<Process>) {
    let line = format!("CPU {cpu}");
    let hello = start(ramdisk, &["hello", &line], Vec::new(), Some(cpu));
    (cpu, line.len(), hello)
}

/// Waits for every `hello` to end, and describes how they ended.
fn hellos_ended(hellos: Vec<(usize, usize, Handle<Process>)>) -> String {
    let count = hellos.len();
    let odd: Vec<String> = hellos
        .into_iter()
        .filter_map(|(cpu, len, hello)| match end(&hello) {
            Ok(status) if usize::try_from(status) == Ok(len) => None,
            Ok(status) => Some(format!("hello on CPU {cpu} exited with status {status:#x}")),
            Err(e) => panic!("hello on CPU {cpu}'s status: {e:?}"),
        })
        .collect();
    if odd.is_empty() && count == 1 {
        String::from("1 hello exited with its line's length")
    } else if odd.is_empty() {
        format!("{count} hellos exited with their lines' lengths")
    } else {
        odd.join(", ")
    }
}

/// Runs `ping` on `ping_cpu` and `pong` on `pong_cpu` until both have
/// ended, adds a line to `lines` for each case `ping` timed, and returns
/// both exit statuses. Where they share a CPU `ping` times every case, and
/// otherwise only the 16-byte round trip.
#[expect(clippy::similar_names, reason = "the programs are named ping and pong")]
fn talk(
    ramdisk: &Handle<Memory>,
    ping_cpu: usize,
    pong_cpu: usize,
    lines: &mut Vec<String>,
) -> (u64, u64) {
    let every_case = ping_cpu == pong_cpu;
    let (ping_end, pong_end) = channel();
    let (to_ping, init_end) = channel();
    let args: &[&str] = if every_case {
        &["ping"]
    } else {
        &["ping", "16"]
    };
    let handles = vec![ping_end.into_unknown(), init_end.into_unknown()];
    let ping = start(ramdisk, args, handles, Some(ping_cpu));
    let pong = start(
        ramdisk,
        &["pong"],
        vec![pong_end.into_unknown()],
        Some(pong_cpu),
    );
    round_trips(&to_ping, every_case, pong_cpu, lines);
    match (end(&ping), end(&pong)) {
        (Ok(ping), Ok(pong)) => (ping, pong),
        (ping, pong) => panic!("ping's and pong's statuses: {ping:?}, {pong:?}"),
    }
}

/// Describes how each pair of `ping` and `pong`, named by `pong`'s CPU,
/// ended.
fn talked(ends: &[(usize, (u64, u64))]) -> String {
    let [(_, (first, _)), ..] = ends else {
        unreachable!("there is a pair on ping's own CPU");
    };
    if ends
        .iter()
        .all(|(_, statuses)| *statuses == (*first, *first))
    {
        return match ends.len() {
            1 => format!("1 pair of ping and pong exited with status {first:#x}"),
            n => format!("{n} pairs of ping and pong exited with status {first:#x}"),
        };
    }
    let each: Vec<String> = ends
        .iter()
        .map(|(cpu, (ping, pong))| {
            format!("with pong on CPU {cpu} ping exited with status {ping:#x}, pong {pong:#x}")
        })
        .collect();
    each.join(", ")
}

/// Receives ping's results, laid out as ping's documentation says, and
/// adds a line to `lines` for each case. Without `every_case` there is no
/// syscall timing, and each line names `pong_cpu`.
fn round_trips(ping: &Handle<Channel>, every_case: bool, pong_cpu: usize, lines: &mut Vec<String>) {
    if let Err(e) = ping.wait(Signals::READABLE | Signals::PEER_CLOSED, None) {
        panic!("waiting for ping's results failed: {e:?}");
    }
    let mut bytes = Vec::new();
    if let Err(e) = ping.receive(&mut bytes) {
        panic!("receiving ping's results failed: {e:?}");
    }
    let (numbers, []) = bytes.as_chunks::<8>() else {
        panic!("ping's results aren't whole u64s");
    };
    let numbers: Vec<u64> = numbers.iter().map(|n| u64::from_le_bytes(*n)).collect();
    let Some((&hz, mut trips)) = numbers.split_first() else {
        panic!("ping's results are empty");
    };
    if every_case {
        let Some((syscall, rest)) = trips.split_first_chunk::<3>() else {
            panic!("ping's results have no syscall timing");
        };
        lines.push(format!("null syscall: {}", spread(hz, *syscall)));
        trips = rest;
    }
    let (trips, []) = trips.as_chunks::<5>() else {
        panic!("ping's results end in part of a round trip");
    };
    for &[len, count, min, median, max] in trips {
        let carrying = match count {
            0 => String::new(),
            1 => String::from(" and 1 handle"),
            n => format!(" and {n} handles"),
        };
        let to = if every_case {
            String::new()
        } else {
            format!(" to pong on CPU {pong_cpu}")
        };
        lines.push(format!(
            "round trip of {len} bytes{carrying}{to}: {}",
            spread(hz, [min, median, max])
        ));
    }
}

/// Min, median and max in cycles, and in nanoseconds unless the TSC's
/// frequency `hz` is 0, which stands for unknown.
fn spread(hz: u64, [min, median, max]: [u64; 3]) -> String {
    let cycles = format!("min {min}, median {median}, max {max} cycles");
    if hz == 0 {
        return cycles;
    }
    let ns = |n: u64| u128::from(n) * 1_000_000_000 / u128::from(hz);
    format!("{cycles}; {}, {}, {} ns", ns(min), ns(median), ns(max))
}

fn channel() -> (Handle<Channel>, Handle<Channel>) {
    match Handle::<Channel>::create() {
        Ok(endpoints) => endpoints,
        Err(e) => panic!("creating a channel failed: {e:?}"),
    }
}

/// Starts the program `args[0]` from `ramdisk` on `cpu`, with `args` and
/// `handles`, and returns its process.
fn start(
    ramdisk: &Handle<Memory>,
    args: &[&str],
    handles: Vec<Handle<Unknown>>,
    cpu: Option<usize>,
) -> Handle<Process> {
    let [name, ..] = args else {
        unreachable!("every program init starts has a name");
    };
    match thisos_loader::load(ramdisk, name).and_then(|loaded| loaded.start(args, handles, cpu)) {
        Ok(process) => process,
        Err(e) => panic!("starting {name} failed: {e}"),
    }
}

/// Waits for `process` to end, and returns its exit status.
fn end(process: &Handle<Process>) -> Result<u64, Error> {
    if let Err(e) = process.wait(Signals::ENDED, None) {
        panic!("waiting for a process to end failed: {e:?}");
    }
    process.exit_status()
}
