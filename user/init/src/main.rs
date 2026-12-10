//! The first process. It starts a `hello` on each CPU, sends each the line
//! `CPU n` and waits for them to exit, and starts `fault` and waits for the
//! kernel to kill it. Then it starts `ping` and `pong` with the ends of one
//! channel, both on one CPU, where `ping` times every round trip; then a
//! pair for each other CPU, with `ping` on that same CPU and `pong` on the
//! other, where it times the 16-byte one. Once the last pair has ended it
//! prints every time, and reports how each program ended.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use thisos_rt::{Channel, Error, Handle, Memory, Process, Signals, println};

thisos_rt::entry!(main);

fn main(kernel: Handle<Channel>) -> u64 {
    // The kernel sends one message, already queued: the number of CPUs
    // running, a handle to init's own process, which it has no use for,
    // and one to the ramdisk.
    let mut bytes = Vec::new();
    let handles = match kernel.receive(&mut bytes) {
        Ok(handles) => handles,
        Err(e) => panic!("receiving the kernel's handles failed: {e:?}"),
    };
    drop(kernel);
    let Ok(cpus) = <[u8; 8]>::try_from(&bytes[..]) else {
        panic!("the kernel's message has {} bytes, not 8", bytes.len());
    };
    let Ok(cpus) = usize::try_from(u64::from_le_bytes(cpus)) else {
        panic!("the kernel's CPU count doesn't fit a usize");
    };
    let Ok([_process, ramdisk, _root]) = <[_; 3]>::try_from(handles) else {
        panic!("the kernel sent init a message without three handles");
    };
    let ramdisk: Handle<Memory> = ramdisk.cast();

    let hellos: Vec<_> = (0..cpus).map(|cpu| greet(&ramdisk, cpu)).collect();
    let (_to_fault, fault_end) = channel();
    let fault = start(&ramdisk, "fault", fault_end, None);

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
    // Printed only once every pair has ended, so that the kernel's lines
    // for each end don't come between them, and one screen holds them all.
    for line in lines {
        println!("init: {line}");
    }
    println!("init: {hellos}, {fault}, {}", talked(&ends));
    0
}

/// Starts a `hello` on `cpu` and sends it the line `CPU n`, and returns
/// the CPU, the line's length, and the process.
fn greet(ramdisk: &Handle<Memory>, cpu: usize) -> (usize, usize, Handle<Process>) {
    let (to_hello, hello_end) = channel();
    let hello = start(ramdisk, "hello", hello_end, Some(cpu));
    let line = format!("CPU {cpu}");
    // hello receives the queued line after this end has closed.
    if let Err((e, _)) = to_hello.send(line.as_bytes(), Vec::new()) {
        panic!("sending hello on CPU {cpu} its line failed: {e:?}");
    }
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
    let ping = start(ramdisk, "ping", init_end, Some(ping_cpu));
    let mode = [u8::from(!every_case)];
    if let Err((e, _)) = to_ping.send(&mode, vec![ping_end.into_unknown()]) {
        panic!("sending ping its endpoint failed: {e:?}");
    }
    let pong = start(ramdisk, "pong", pong_end, Some(pong_cpu));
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

fn start(
    ramdisk: &Handle<Memory>,
    name: &str,
    handle: Handle<Channel>,
    cpu: Option<usize>,
) -> Handle<Process> {
    match thisos_loader::load(ramdisk, name).and_then(|loaded| loaded.start(handle, cpu)) {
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
