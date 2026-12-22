mod banned;
mod build;
mod ci;
mod clean;
mod cmd;
mod commits;
mod flash;
mod font;
mod limine;
mod lsblk;
mod qemu;
mod qmp;
mod ramdisk;
mod scope;
mod stress;
mod test;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};
use thisos_report::{self as report, Mode, Name, Settings};

use crate::build::{Arch, Kernel};
use crate::scope::Scope;

/// Build, run and test tasks for ThisOS.
#[derive(Parser)]
#[command(bin_name = "cargo xtask")]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// Who the output is for: spinners, bars and colors for someone at a
    /// terminal, or ASCII lines for CI and scripts. Interactive when
    /// standard error is a terminal and CI isn't set.
    #[arg(long, global = true, value_enum)]
    output: Option<Output>,
    /// The characters interactive mode draws with, overriding
    /// THISOS_GLYPHS and the guess from the locale and terminal.
    #[arg(long, global = true, value_enum)]
    glyphs: Option<Glyphs>,
}

#[derive(Clone, Copy, ValueEnum)]
enum Output {
    Interactive,
    Machine,
}

#[derive(Clone, Copy, ValueEnum)]
enum Glyphs {
    Unicode,
    Ascii,
}

#[derive(Subcommand)]
enum Command {
    /// Build the kernel and write target/thisos.img, then print its path and
    /// build ID.
    Build {
        /// The architecture to build for.
        #[arg(long, value_enum, default_value = "x86_64")]
        arch: Arch,
        /// Use the release profile.
        #[arg(long)]
        release: bool,
        #[command(flatten)]
        tests: Tests,
    },
    /// Build, then boot the image in QEMU.
    Run {
        /// The architecture to build for.
        #[arg(long, value_enum, default_value = "x86_64")]
        arch: Arch,
        /// Use the release profile.
        #[arg(long)]
        release: bool,
        /// Start QEMU's gdb stub on TCP port 1234, with the CPU paused.
        #[arg(long)]
        gdb: bool,
        /// How many CPUs QEMU gives the machine; aarch64 runs on one.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=64))]
        cpus: u32,
    },
    /// Build, then write the image to a USB stick, verify it and power the
    /// stick off.
    Flash {
        /// Use the release profile.
        #[arg(long)]
        release: bool,
        /// The stick to write, when more than one USB disk is plugged in.
        #[arg(long, value_name = "PATH")]
        device: Option<String>,
        #[command(flatten)]
        tests: Tests,
    },
    /// Run the host tests, then the kernel's tests in QEMU.
    Test {
        /// The architecture to build for.
        #[arg(long, value_enum, default_value = "x86_64")]
        arch: Arch,
        /// How many CPUs QEMU gives the machine; aarch64 runs on one.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=64))]
        cpus: u32,
        /// Use TCG even where KVM is usable.
        #[arg(long)]
        tcg: bool,
    },
    /// Run the x86_64 kernel tests in QEMU again and again, at each CPU
    /// count in turn, until one fails.
    Stress {
        /// The CPU counts to cycle through.
        #[arg(
            long,
            value_delimiter = ',',
            default_values_t = [2, 4, 18],
            value_parser = clap::value_parser!(u32).range(1..=64)
        )]
        cpus: Vec<u32>,
        /// How many times to run at each CPU count.
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..))]
        runs: u32,
        /// Use TCG even where KVM is usable.
        #[arg(long)]
        tcg: bool,
    },
    /// Run locally what CI runs on a branch: the checks that the changes
    /// since the base need, committed or not.
    Ci {
        /// The changes since where HEAD forks from this are checked.
        #[arg(long, default_value = "origin/main")]
        base: String,
        /// Run every check, whatever changed, as CI's scheduled runs do.
        #[arg(long, conflicts_with = "base")]
        full: bool,
    },
    /// Check each commit after the base on its own with the faster half of
    /// the checks its changes need, then the tip with all the checks the
    /// branch's changes need, and record the tip as passed for the pre-push
    /// hook.
    Commits {
        /// The commit the branch starts from; the ones after it are checked.
        #[arg(long, default_value = "origin/main")]
        base: String,
    },
    /// Install the pre-push hook, which refuses to push a branch unless
    /// `commits` passed its tip.
    Hooks,
    /// Empty cargo's target directories, the root workspace's and
    /// xtask's, but for the OVMF and Limine downloads, and forget the tips
    /// `commits` passed.
    Clean {
        /// Remove the OVMF and Limine downloads too.
        #[arg(long)]
        all: bool,
        /// Give only the total freed, on the summary line.
        #[arg(short, long)]
        summary: bool,
    },
    /// Rasterize the console font into lib/console/src/font.
    Font,
    /// Check the commit checked out; what `commits` runs on each commit,
    /// and with `--base` on the tip.
    #[command(hide = true)]
    CommitCheck {
        /// Run all of `ci` that the changes since this need, not only the
        /// faster half that the commit's own changes need.
        #[arg(long)]
        base: Option<String>,
    },
    /// Boot a kernel test ELF in QEMU; cargo's runner for `xtask test`.
    #[command(hide = true)]
    QemuTest {
        #[arg(long, value_enum)]
        arch: Arch,
        #[arg(long)]
        ramdisk: Option<PathBuf>,
        #[arg(long, default_value_t = 1)]
        cpus: u32,
        #[arg(long)]
        tcg: bool,
        elf: PathBuf,
    },
}

/// Whether an image boots the kernel's tests in place of the kernel.
#[derive(Args)]
struct Tests {
    /// Build the kernel library's test binary, which holds every kernel
    /// test, into target/thisos-tests.img instead.
    #[arg(long)]
    tests: bool,
}

impl Tests {
    fn kernel(&self) -> Kernel {
        if self.tests {
            Kernel::Tests
        } else {
            Kernel::Main
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // The runner cargo starts for each kernel test binary: its output is
    // the output of the step that runs `cargo test`.
    if let Command::QemuTest {
        arch,
        ramdisk,
        cpus,
        tcg,
        elf,
    } = &cli.command
    {
        return thisos_report::finish(&qemu::test(*arch, ramdisk.as_deref(), *cpus, *tcg, elf));
    }
    let mode = cli.output.map(|output| match output {
        Output::Interactive => Mode::Interactive,
        Output::Machine => Mode::Machine,
    });
    let glyphs = cli.glyphs.map(|glyphs| match glyphs {
        Glyphs::Unicode => report::Glyphs::Unicode,
        Glyphs::Ascii => report::Glyphs::Ascii,
    });
    let result = Settings::detect(mode, glyphs)
        .and_then(report::init)
        .and_then(|()| run(cli.command));
    report::finish(&result)
}

fn run(command: Command) -> Result<()> {
    let logs = build::target_dir()?.join("xtask-logs");
    match command {
        Command::Build {
            arch,
            release,
            tests,
        } => {
            report::start(
                &format!("build {}", arch.name()),
                names(build::steps(tests.kernel())),
                &logs,
            )?;
            let image = build::build(arch, release, tests.kernel())?;
            report::suspend(|| println!("{}\n{}", image.path.display(), image.id));
            Ok(())
        }
        Command::Run {
            arch,
            release,
            gdb,
            cpus,
        } => {
            report::start(&format!("run {}", arch.name()), names(qemu::steps()), &logs)?;
            qemu::run(arch, release, gdb, cpus)
        }
        Command::Flash {
            release,
            device,
            tests,
        } => {
            report::start("flash", names(flash::STEPS), &logs)?;
            flash::flash(release, tests.kernel(), device.as_deref())
        }
        Command::Test { arch, cpus, tcg } => {
            let steps = test::steps(arch, cpus, tcg)?;
            let plan = steps.iter().map(|step| step.name.clone()).collect();
            report::start(&format!("test {}", arch.name()), plan, &logs)?;
            report::all(steps)
        }
        Command::Stress { cpus, runs, tcg } => {
            let steps = stress::steps(&cpus, runs, tcg)?;
            let plan = steps.iter().map(|step| step.name.clone()).collect();
            report::start("stress", plan, &logs)?;
            report::all(steps)
        }
        Command::Ci { base, full } => {
            let scope = if full {
                Scope::full()
            } else {
                Scope::since(&base)?
            };
            let steps = ci::steps(&scope)?;
            let plan = steps.iter().map(|step| step.name.clone()).collect();
            report::start("ci", plan, &logs)?;
            report::println(scope.summary());
            report::all(steps)
        }
        Command::Commits { base } => {
            let steps = commits::steps(&base)?;
            let plan = steps.iter().map(|step| step.name.clone()).collect();
            report::start("commits", plan, &logs)?;
            report::all(steps)
        }
        Command::Hooks => {
            report::start("hooks", names(["pre-push hook"]), &logs)?;
            report::step("pre-push hook", commits::install_hook)
        }
        // Not in xtask-logs, which `commits` is writing to meanwhile.
        Command::CommitCheck { base } => {
            let (scope, steps) = match base {
                Some(base) => {
                    let scope = Scope::since(&base)?;
                    let steps = ci::steps(&scope)?;
                    (scope, steps)
                }
                None => {
                    let scope = Scope::since("HEAD^")?;
                    let steps = commits::commit_steps(&scope)?;
                    (scope, steps)
                }
            };
            let plan = steps.iter().map(|step| step.name.clone()).collect();
            let title = format!("commit {}", commits::head()?);
            report::start(&title, plan, &logs.with_file_name("xtask-commit-logs"))?;
            report::println(scope.summary());
            report::all(steps)
        }
        Command::Clean { all, summary } => {
            let dirs = clean::dirs()?;
            let mut plan = names(dirs.iter().map(|(name, _)| name.clone()));
            plan.push("pass records".into());
            report::start("clean", plan, &logs)?;
            clean::clean(&dirs, all, summary)?;
            report::step("pass records", commits::forget)
        }
        Command::Font => {
            report::start("font", names(font::steps()), &logs)?;
            font::font()
        }
        Command::QemuTest { .. } => unreachable!("main runs qemu-test itself"),
    }
}

/// The plan of a command whose steps aren't grouped.
fn names<S: Into<Name>>(steps: impl IntoIterator<Item = S>) -> Vec<Name> {
    steps.into_iter().map(Into::into).collect()
}

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives one level below the repository root")
}
