//! Running the kernel's tests in QEMU over and over, for races that show
//! on some runs only.

use anyhow::Result;
use thisos_report::{Name, Step};

use crate::build::{self, Arch, Kernel};
use crate::test;

/// A build, then `runs` runs of the x86_64 QEMU tests at each count in
/// `cpus`, cycling through the counts, a step each, under TCG even where
/// KVM is usable if `tcg`. Every run gets the build's ID: the ID has the
/// time to the minute, and a new one would rebuild the kernel.
pub fn steps(cpus: &[u32], runs: u32, tcg: bool) -> Result<Vec<Step>> {
    let id = build::build_env(false, Kernel::Tests)?;
    let mut steps = vec![Step::new("build", {
        let id = id.clone();
        move || test::build_qemu(Arch::X86_64, &id)
    })];
    for run in 1..=runs {
        for &count in cpus {
            let id = id.clone();
            let name = format!("run {run}: {}", test::machine(Arch::X86_64, count, tcg));
            steps.push(Step::new(Name::grouped("QEMU tests", name), move || {
                test::qemu(Arch::X86_64, count, tcg, &id)
            }));
        }
    }
    Ok(steps)
}
