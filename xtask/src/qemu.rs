//! Booting images in QEMU.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use ovmf_prebuilt::{FileType, Prebuilt, Source};
use thisos_hal::{
    ECHO_MARKER, HALT_MARKER, HALT_TEST_FILE, HOLD_CPU_FILE, KEYS_MARKER, KEYS_TEST_FILE,
    PANIC_TEST_FILE, TestEnd,
};
use thisos_report as report;

use crate::build::{self, Arch, Kernel};
use crate::cmd::attached;
use crate::qmp;
use crate::ramdisk;

const OVMF: Source = Source::EDK2_STABLE202605_R1;

/// How long one boot of a test binary may run before QEMU is killed. TCG
/// on a CI runner boots OVMF in well under this.
const TEST_TIMEOUT: Duration = Duration::from_secs(60);

/// The statuses QEMU exits with when the kernel reports success, and
/// success with another panic-expecting test to boot for.
const TEST_SUCCESS: u8 = TestEnd::Passed.status();
const TEST_SUCCESS_WITH_MORE: u8 = TestEnd::PassedWithMore.status();

/// The most boots of one test binary, one per panic-expecting test, far
/// more than the kernel has. A kernel that still asks for another is
/// broken, for instance by not finding [`PANIC_TEST_FILE`], and would
/// otherwise be booted for good.
const MAX_BOOTS: u32 = 64;

/// How long [`halt_test`] waits after the kernel halts before it times
/// QEMU, for the other CPUs to stop, and how long it times it.
const HALT_SETTLE: Duration = Duration::from_millis(500);
const HALT_WINDOW: Duration = Duration::from_secs(2);

/// The steps of [`run`], for a run of it alone.
pub fn steps() -> Vec<String> {
    let mut steps = build::steps(Kernel::Main);
    steps.push("QEMU".into());
    steps
}

/// Builds, then boots the image in QEMU with a window and serial on the
/// terminal, in the steps [`steps`] names. On x86_64, COM2 is a tab of the
/// window, `serial1`.
pub fn run(arch: Arch, release: bool, gdb: bool, cpus: u32) -> Result<()> {
    let image = build::build(arch, release, Kernel::Main)?;
    report::step("QEMU", || {
        let vars = build::target_dir()?.join(format!("ovmf-vars{}.fd", arch.suffix()));
        let mut qemu = qemu(arch, &image.path, &vars, cpus, false)?;
        if arch == Arch::X86_64 {
            qemu.args(["-serial", "vc"]);
        }
        if gdb {
            qemu.args(["-s", "-S"]);
        }
        attached(&mut qemu)
    })
}

/// Boots a kernel test ELF headless, with the file at `ramdisk` as the
/// loader's ramdisk, as cargo's runner, and fails unless the kernel reports
/// success before the timeout. A kernel test runs one panic-expecting test
/// per boot, so while the kernel reports another to run, this boots it
/// again with a copy of the ramdisk that names the next. On x86_64 with
/// three or more CPUs, it then boots once more with [`HOLD_CPU_FILE`] in
/// the ramdisk. Last, it boots with [`HALT_TEST_FILE`]; see [`halt_test`].
/// On x86_64, COM2 is connected to a peer that echoes every byte after
/// [`ECHO_MARKER`], and the first boot has [`KEYS_TEST_FILE`] in the
/// ramdisk and gets [`qmp::press_keys`]'s keys. `tcg` uses TCG even where
/// KVM is usable.
pub fn test(arch: Arch, ramdisk: Option<&Path>, cpus: u32, tcg: bool, elf: &Path) -> Result<()> {
    boot_all(elf, |panic_test| {
        let number = panic_test.to_string();
        let file = if panic_test > 0 {
            Some((PANIC_TEST_FILE, number.as_bytes()))
        } else if arch == Arch::X86_64 && ramdisk.is_some() {
            Some((KEYS_TEST_FILE, &b""[..]))
        } else {
            None
        };
        boot_test(arch, ramdisk, cpus, tcg, elf, file)
    })?;
    // With one AP, none starts after the held one.
    if arch == Arch::X86_64 && cpus >= 3 {
        eprintln!(
            "booting {} again with its first AP held back",
            elf.display()
        );
        let more = boot_test(arch, ramdisk, cpus, tcg, elf, Some((HOLD_CPU_FILE, b"")))?;
        ensure!(
            !more,
            "{} asked for a panic test on the boot that held an AP back",
            elf.display()
        );
    }
    eprintln!("booting {} again to halt", elf.display());
    halt_test(arch, ramdisk, cpus, tcg, elf)
}

/// Calls `boot` for panic-expecting test 0, 1 and so on while it returns
/// that the kernel reports another to run, and fails after [`MAX_BOOTS`].
fn boot_all(elf: &Path, mut boot: impl FnMut(u32) -> Result<bool>) -> Result<()> {
    for panic_test in 0..MAX_BOOTS {
        if panic_test > 0 {
            eprintln!(
                "booting {} again for panic test {panic_test}",
                elf.display()
            );
        }
        if !boot(panic_test)? {
            return Ok(());
        }
    }
    bail!(
        "{} still asked for another panic test after {MAX_BOOTS} boots; \
         does the kernel read the {PANIC_TEST_FILE} file xtask writes?",
        elf.display()
    )
}

/// Boots a kernel test ELF with `file`, a name and its bytes, added to a
/// copy of the ramdisk, and returns whether the kernel reports another
/// panic-expecting test to run. With [`KEYS_TEST_FILE`] it presses the
/// test's keys once the kernel has written [`KEYS_MARKER`].
fn boot_test(
    arch: Arch,
    ramdisk: Option<&Path>,
    cpus: u32,
    tcg: bool,
    elf: &Path,
    file: Option<(&str, &[u8])>,
) -> Result<bool> {
    let mut qemu = test_qemu(arch, ramdisk, cpus, tcg, elf, file)?;
    let marked = if file.is_some_and(|(name, _)| name == KEYS_TEST_FILE) {
        let (marked, mark) = mpsc::channel();
        let port = qmp::press_keys(mark)?;
        qemu.arg("-chardev")
            .arg(format!("socket,id=qmp,host=127.0.0.1,port={port}"))
            .args(["-mon", "chardev=qmp,mode=control"])
            .stdout(Stdio::piped());
        Some(marked)
    } else {
        None
    };
    let mut child = qemu
        .spawn()
        .with_context(|| format!("running {}", qemu.get_program().display()))?;
    let log = marked.zip(child.stdout.take()).map(|(marked, out)| {
        thread::spawn(move || forward(out, io::stdout(), KEYS_MARKER, &marked))
    });
    let status = wait_for_end(&mut child, elf);
    // QEMU has ended, so its output has too, and the rest of the log comes
    // before what this returns.
    if let Some(log) = log {
        let _ = log.join();
    }
    let status = status?;
    match status.code().and_then(|code| u8::try_from(code).ok()) {
        Some(TEST_SUCCESS) => Ok(false),
        Some(TEST_SUCCESS_WITH_MORE) => Ok(true),
        _ => bail!(
            "{} failed: QEMU exited with {status}, and only {TEST_SUCCESS} and \
             {TEST_SUCCESS_WITH_MORE} are passes",
            elf.display()
        ),
    }
}

/// Waits until QEMU, running the test ELF `elf`, has exited, and kills it
/// after [`TEST_TIMEOUT`].
fn wait_for_end(child: &mut Child, elf: &Path) -> Result<ExitStatus> {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().context("waiting for QEMU")? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            child.kill().context("killing QEMU")?;
            child.wait().context("waiting for QEMU")?;
            bail!(
                "{} timed out after {} s",
                elf.display(),
                TEST_TIMEOUT.as_secs()
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Boots a kernel test ELF with [`HALT_TEST_FILE`] in a copy of the
/// ramdisk, which has it halt as a panic outside tests does, and fails if
/// QEMU then keeps more than half a host core busy, as a halt that spins
/// does.
fn halt_test(arch: Arch, ramdisk: Option<&Path>, cpus: u32, tcg: bool, elf: &Path) -> Result<()> {
    let mut qemu = test_qemu(arch, ramdisk, cpus, tcg, elf, Some((HALT_TEST_FILE, b"")))?;
    qemu.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = qemu
        .spawn()
        .with_context(|| format!("running {}", qemu.get_program().display()))?;
    let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
        unreachable!("QEMU's standard output and error are piped");
    };
    // Serial is on standard output, and aarch64's semihosting console,
    // which has the marker there, may be on standard error.
    let (halted, halt) = mpsc::channel();
    let also = halted.clone();
    thread::spawn(move || forward(out, io::stdout(), HALT_MARKER, &halted));
    thread::spawn(move || forward(err, io::stderr(), HALT_MARKER, &also));
    // A QEMU that exits drops the senders, so this returns then too.
    let busy = match halt.recv_timeout(TEST_TIMEOUT) {
        Ok(()) => {
            thread::sleep(HALT_SETTLE);
            busy(child.id(), HALT_WINDOW)
        }
        Err(_) => Err(anyhow!(
            "{} didn't write {HALT_MARKER:?} within {} s",
            elf.display(),
            TEST_TIMEOUT.as_secs()
        )),
    };
    child.kill().context("killing QEMU")?;
    child.wait().context("waiting for QEMU")?;
    let busy = busy?;
    ensure!(
        busy < 0.5,
        "{} kept {:.0}% of a host core busy for {} s after it halted",
        elf.display(),
        busy * 100.0,
        HALT_WINDOW.as_secs()
    );
    Ok(())
}

/// Copies QEMU's output `from` to `to` line by line, and sends on
/// `marked` for each line that has `marker`.
fn forward(from: impl Read, mut to: impl Write, marker: &str, marked: &Sender<()>) {
    for line in BufReader::new(from).split(b'\n') {
        let Ok(line) = line else {
            return;
        };
        // The copy is only for reading the log, so a failed write is
        // dropped.
        let _ = writeln!(to, "{}", String::from_utf8_lossy(&line));
        if line
            .windows(marker.len())
            .any(|window| window == marker.as_bytes())
        {
            let _ = marked.send(());
        }
    }
}

/// The share of one host core that process `pid`'s threads use over
/// `window`.
fn busy(pid: u32, window: Duration) -> Result<f64> {
    let before = cpu_time(pid)?;
    thread::sleep(window);
    // A thread that exits in between takes its time with it.
    let used = cpu_time(pid)?.saturating_sub(before);
    Ok(used.as_secs_f64() / window.as_secs_f64())
}

/// The CPU time process `pid`'s threads have used, from the first field of
/// each thread's schedstat.
fn cpu_time(pid: u32) -> Result<Duration> {
    let tasks = format!("/proc/{pid}/task");
    let mut nanos = 0;
    for task in fs::read_dir(&tasks).with_context(|| format!("listing {tasks}"))? {
        let path = task
            .with_context(|| format!("listing {tasks}"))?
            .path()
            .join("schedstat");
        // A thread can exit between the listing and the read.
        let Ok(stat) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(Ok(on_cpu)) = stat.split_whitespace().next().map(str::parse::<u64>) else {
            bail!("{} doesn't start with a number: {stat:?}", path.display());
        };
        nanos += on_cpu;
    }
    Ok(Duration::from_nanos(nanos))
}

/// The QEMU command for a boot of a kernel test ELF with `file`, a name
/// and its bytes, added to a copy of the ramdisk.
fn test_qemu(
    arch: Arch,
    ramdisk: Option<&Path>,
    cpus: u32,
    tcg: bool,
    elf: &Path,
    file: Option<(&str, &[u8])>,
) -> Result<Command> {
    let ramdisk = match (ramdisk, file) {
        (ramdisk, None) => ramdisk.map(Path::to_path_buf),
        (Some(ramdisk), Some((name, bytes))) => {
            let archive =
                fs::read(ramdisk).with_context(|| format!("reading {}", ramdisk.display()))?;
            let copy = with_extension(elf, "ramdisk.tar");
            let out =
                fs::File::create(&copy).with_context(|| format!("creating {}", copy.display()))?;
            ramdisk::with_file(&archive, name, bytes, out)?;
            Some(copy)
        }
        (None, Some((name, _))) => bail!(
            "{} needs the ramdisk file {name}, but {} images carry no ramdisk",
            elf.display(),
            arch.name()
        ),
    };
    let image = with_extension(elf, "img");
    arch.write_image(elf, ramdisk.as_deref(), None, &image)?;

    let mut qemu = qemu(arch, &image, &with_extension(elf, "vars.fd"), cpus, tcg)?;
    qemu.args(["-display", "none"]);
    match arch {
        Arch::X86_64 => {
            let port = echo_peer()?;
            qemu.arg("-chardev")
                .arg(format!("socket,id=com2,host=127.0.0.1,port={port}"))
                .args(["-serial", "chardev:com2"])
                .args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"])
        }
        // target=native lets the guest open host files too, which only our
        // own test kernels get to do.
        Arch::Aarch64 => qemu.args(["-semihosting-config", "enable=on,target=native"]),
    };
    // QEMU would otherwise put the terminal in raw mode, and a kill on
    // timeout leaves it that way.
    qemu.stdin(Stdio::null());
    Ok(qemu)
}

/// A QEMU command that boots `image` under OVMF on `cpus` CPUs, with
/// serial on standard output, under KVM where it is usable unless `tcg`.
/// The firmware writes its variables, so each boot starts from a fresh copy
/// at `vars`.
fn qemu(arch: Arch, image: &Path, vars: &Path, cpus: u32, tcg: bool) -> Result<Command> {
    ensure!(
        cpus == 1 || arch == Arch::X86_64,
        "{} runs on one CPU (ADR 0006)",
        arch.name()
    );
    let firmware = match arch {
        Arch::X86_64 => ovmf_prebuilt::Arch::X64,
        Arch::Aarch64 => ovmf_prebuilt::Arch::Aarch64,
    };
    let ovmf = report::step("OVMF", || {
        Prebuilt::fetch(OVMF, build::target_dir()?.join("ovmf")).context("fetching OVMF")
    })?;
    let code = ovmf.get_file(firmware, FileType::Code);
    fs::copy(ovmf.get_file(firmware, FileType::Vars), vars)
        .with_context(|| format!("copying OVMF vars to {}", vars.display()))?;

    let mut qemu = match arch {
        Arch::X86_64 => {
            let mut qemu = Command::new("qemu-system-x86_64");
            qemu.args(["-machine", "q35"]);
            if !tcg && kvm_usable() {
                qemu.args(["-accel", "kvm", "-cpu", "host"]);
            } else {
                // The kernel needs x2APIC, SMEP and SMAP, and uses UMIP where
                // the CPU has it, all of which TCG emulates but its default
                // qemu64 model leaves off.
                qemu.args(["-accel", "tcg", "-cpu", "qemu64,+x2apic,+smep,+smap,+umip"]);
            }
            qemu
        }
        Arch::Aarch64 => {
            // The host is x86_64, so aarch64 always runs under TCG. ramfb
            // is a plain framebuffer that edk2 hands on as GOP, with no
            // virtio. Without ACPI tables, edk2 hands Limine the device tree
            // instead, which the kernel finds its devices in.
            let mut qemu = Command::new("qemu-system-aarch64");
            qemu.args(["-machine", "virt,gic-version=3,acpi=off"])
                .args(["-cpu", "cortex-a76", "-device", "ramfb"]);
            qemu
        }
    };
    qemu.args(["-m", "512M", "-smp", &cpus.to_string()])
        .arg("-drive")
        .arg(format!(
            "if=pflash,format=raw,readonly=on,file={}",
            code.display()
        ))
        .arg("-drive")
        .arg(format!("if=pflash,format=raw,file={}", vars.display()))
        .args(["-device", "qemu-xhci,id=xhci"])
        .arg("-drive")
        .arg(format!(
            "if=none,id=stick,format=raw,file={}",
            image.display()
        ))
        .args(["-device", "usb-storage,bus=xhci.0,drive=stick"])
        .args(["-serial", "stdio", "-no-reboot"]);
    Ok(qemu)
}

/// Listens on a free local TCP port, which it returns, for QEMU's
/// connection, and once [`ECHO_MARKER`] has arrived on it, sends back
/// every byte after it until QEMU closes it, as a loopback plug on a serial
/// port does.
fn echo_peer() -> Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .context("listening for QEMU's COM2 connection")?;
    let port = listener
        .local_addr()
        .context("reading the COM2 listener's port")?
        .port();
    // QEMU connects as it starts, and the thread ends when QEMU closes the
    // connection; one that never started leaves it in accept until xtask
    // exits. An error ends the echo, and goes to the test's log, so that a
    // test that then times out waiting for the echo isn't blamed on the
    // driver.
    thread::spawn(move || {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) => {
                eprintln!("xtask: COM2 echo: accepting QEMU's connection failed: {e}");
                return;
            }
        };
        // Nagle's delay would only slow the echo, so a failure to turn it
        // off changes nothing a test checks.
        let _ = stream.set_nodelay(true);
        let mut buffer = [0; 4096];
        let mut seen = Vec::new();
        let mut echoing = false;
        loop {
            let len = match stream.read(&mut buffer) {
                Ok(0) => return,
                Ok(len) => len,
                Err(e) => {
                    eprintln!("xtask: COM2 echo: reading failed: {e}");
                    return;
                }
            };
            let echo = if echoing {
                &buffer[..len]
            } else if let Some(rest) = past_marker(&mut seen, &buffer[..len]) {
                echoing = true;
                rest
            } else {
                continue;
            };
            if let Err(e) = stream.write_all(echo) {
                eprintln!("xtask: COM2 echo: writing failed: {e}");
                return;
            }
        }
    });
    Ok(port)
}

/// Adds `bytes` to `seen`, the tail of what arrived before them, and
/// returns what follows the first [`ECHO_MARKER`] once one has arrived.
/// Otherwise it keeps in `seen` only the bytes a marker split across reads
/// could start with.
fn past_marker<'a>(seen: &'a mut Vec<u8>, bytes: &[u8]) -> Option<&'a [u8]> {
    seen.extend_from_slice(bytes);
    let Some(at) = seen
        .windows(ECHO_MARKER.len())
        .position(|window| window == ECHO_MARKER)
    else {
        let keep = seen.len().saturating_sub(ECHO_MARKER.len() - 1);
        seen.drain(..keep);
        return None;
    };
    Some(&seen[at + ECHO_MARKER.len()..])
}

fn with_extension(path: &Path, extension: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(extension);
    name.into()
}

fn kvm_usable() -> bool {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_echo_starts_after_a_marker_split_across_reads() {
        let mut seen = Vec::new();
        let (head, tail) = ECHO_MARKER.split_at(4);
        assert_eq!(past_marker(&mut seen, b"\x1b[2J firmware "), None);
        assert_eq!(past_marker(&mut seen, head), None);
        let mut rest = tail.to_vec();
        rest.extend_from_slice(b"abc");
        assert_eq!(past_marker(&mut seen, &rest), Some(&b"abc"[..]));
    }

    #[test]
    fn boots_each_panic_test_in_turn_until_none_is_left() {
        let mut booted = Vec::new();
        let result = boot_all(Path::new("kernel"), |panic_test| {
            booted.push(panic_test);
            Ok(panic_test < 2)
        });
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(booted, [0, 1, 2]);
    }

    // A kernel that never finds the file would otherwise be booted for good.
    #[test]
    fn a_kernel_that_always_asks_for_another_fails_at_the_limit() {
        let mut boots = 0;
        let result = boot_all(Path::new("kernel"), |_| {
            boots += 1;
            Ok(true)
        });
        assert!(result.is_err());
        assert_eq!(boots, MAX_BOOTS);
    }
}
