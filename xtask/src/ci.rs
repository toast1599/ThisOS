//! Running locally everything CI runs.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use thisos_report::{Name, Stdout, Step};

use crate::build::{self, Arch, Kernel};
use crate::cmd::{cargo, exec, on_host, output, show};
use crate::scope::{KERNEL, Scope};
use crate::{banned, ramdisk, test};

/// The checks in CI's order that `scope` needs, a step each, which stop at
/// the first that fails.
pub fn steps(scope: &Scope) -> Result<Vec<Step>> {
    let mut steps = Vec::new();
    // Checked first, so a missing tool fails before minutes of other checks.
    if scope.deny_root() || scope.deny_xtask() {
        steps.push(Step::new("cargo deny installed", || {
            ensure!(
                cargo()
                    .args(["deny", "--version"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success()),
                "cargo deny isn't installed; install it with `cargo install cargo-deny --locked`"
            );
            Ok(())
        }));
    }
    if scope.root() || scope.xtask() {
        steps.push(Step::new("banned patterns", banned::check));
    }
    if scope.root() {
        steps.push(Step::new(Name::grouped("rustfmt", "root"), || {
            exec(cargo().args(["fmt", "--all", "--check"]))
        }));
    }
    if scope.xtask() {
        steps.push(Step::new(Name::grouped("rustfmt", "xtask"), || {
            exec(cargo().args([
                "fmt",
                "--manifest-path",
                "xtask/Cargo.toml",
                "--all",
                "--check",
            ]))
        }));
    }
    // The aarch64 arch crate's assembly doesn't build for x86_64; it gets
    // its own passes below.
    let x86_64: Option<Vec<String>> = scope.packages().map(|names| {
        names
            .filter(|&name| name != "thisos-arch-aarch64")
            .map(|name| format!("--package={name}"))
            .collect()
    });
    if x86_64.as_ref().is_none_or(|packages| !packages.is_empty()) {
        steps.push(Step::new(Name::grouped("clippy", "x86_64"), move || {
            let mut x86_64_clippy = cargo();
            x86_64_clippy.arg("clippy");
            match x86_64 {
                Some(packages) => x86_64_clippy.args(packages),
                None => x86_64_clippy.args(["--workspace", "--exclude", "thisos-arch-aarch64"]),
            };
            clippy(&mut x86_64_clippy)
        }));
    }
    // Not --workspace --all-targets: that builds thisos-console's tests,
    // which need std, for x86_64-unknown-none.
    if scope.has(KERNEL) {
        steps.push(Step::new(
            Name::grouped("clippy", "x86_64 kernel tests"),
            || clippy(cargo().args(["clippy", "-p", KERNEL, "--tests"])),
        ));
    }
    // The user crates have aarch64-only code too, which the x86_64 pass
    // above never compiles.
    let aarch64: Vec<&str> = [
        KERNEL,
        "thisos-arch-aarch64",
        "thisos-rt",
        "thisos-loader",
        "thisos-io",
    ]
    .into_iter()
    .chain(ramdisk::PROGRAMS)
    .filter(|name| scope.has(name))
    .collect();
    if !aarch64.is_empty() {
        steps.push(Step::new(Name::grouped("clippy", "aarch64"), move || {
            let mut aarch64_clippy = cargo();
            aarch64_clippy.arg("clippy");
            for package in aarch64 {
                aarch64_clippy.args(["-p", package]);
            }
            clippy(aarch64_clippy.args(["--target", Arch::Aarch64.target()]))
        }));
    }
    if scope.has(KERNEL) {
        steps.push(Step::new(
            Name::grouped("clippy", "aarch64 kernel tests"),
            || {
                clippy(cargo().args([
                    "clippy",
                    "-p",
                    KERNEL,
                    "--tests",
                    "--target",
                    Arch::Aarch64.target(),
                ]))
            },
        ));
    }
    let libs: Vec<PathBuf> = test::libs()?
        .into_iter()
        .filter(|manifest| scope.has_manifest(manifest))
        .collect();
    for manifest in &libs {
        let manifest = manifest.clone();
        steps.push(Step::new(
            Name::grouped("clippy", test::crate_dir(&manifest)),
            move || {
                clippy(
                    on_host(cargo().arg("clippy").arg("--manifest-path").arg(&manifest))
                        .arg("--tests"),
                )
            },
        ));
    }
    if scope.xtask() {
        steps.push(Step::new(Name::grouped("clippy", "xtask"), || {
            clippy(
                on_host(cargo().args(["clippy", "--manifest-path", "xtask/Cargo.toml"]))
                    .args(["--workspace", "--all-targets"]),
            )
        }));
        steps.push(Step::new(Name::grouped("host tests", "xtask"), || {
            exec(on_host(cargo().args([
                "test",
                "--manifest-path",
                "xtask/Cargo.toml",
                "--workspace",
            ])))
        }));
    }
    for manifest in &libs {
        steps.push(test::host_step(manifest.clone()));
    }

    if scope.boots() {
        steps.push(test::qemu_step(Arch::X86_64, 1, false));
        steps.push(test::qemu_step(Arch::X86_64, 4, false));
        // The host tests just ran; aarch64 adds only its kernel's.
        steps.push(test::qemu_step(Arch::Aarch64, 1, false));
    }
    // cargo miri takes host-tuple as a target name and fails to build a
    // sysroot for it, so it gets the host's actual tuple.
    let host = output(Command::new("rustc").args(["--print", "host-tuple"]))?;
    let host = host.trim().to_owned();
    for manifest in libs {
        let host = host.clone();
        steps.push(Step::new(
            Name::grouped("miri", test::crate_dir(&manifest)),
            move || {
                let mut miri = cargo();
                // The arch crates reach their page tables, in tests a
                // buffer, by turning physical addresses into pointers, as
                // the kernel does through the physical-memory mapping. That
                // needs exposed provenance, which Miri allows only in
                // permissive mode. There an access must still land inside an
                // allocation whose address was exposed, though not
                // necessarily the buffer. Strict mode would need the tables
                // to carry a pointer in place of the mapping's offset.
                if manifest.ends_with(test::ARCH_X86_64) || manifest.ends_with(test::ARCH_AARCH64) {
                    miri.env("MIRIFLAGS", "-Zmiri-permissive-provenance");
                }
                exec(
                    miri.args(["miri", "test", "--target", &host, "--manifest-path"])
                        .arg(&manifest),
                )
            },
        ));
    }

    for (name, manifest, needed) in [
        ("root", "Cargo.toml", scope.deny_root()),
        ("xtask", "xtask/Cargo.toml", scope.deny_xtask()),
    ] {
        if needed {
            steps.push(Step::new(Name::grouped("cargo deny", name), move || {
                exec(cargo().args([
                    "deny",
                    "--manifest-path",
                    manifest,
                    "--config",
                    "deny.toml",
                    "check",
                ]))
            }));
        }
    }

    // Clippy stops before codegen, so only the second assembles and links
    // the aarch64 kernel.
    if scope.boots() {
        for arch in [Arch::X86_64, Arch::Aarch64] {
            steps.push(Step::new(Name::grouped("build", arch.name()), move || {
                build::build(arch, false, Kernel::Main).map(|_| ())
            }));
        }
    }
    Ok(steps)
}

/// Runs `cargo_clippy`, a cargo clippy command, with `-D warnings`, and fails
/// if it fails or reports any warning. `-D warnings` turns every lint into an
/// error, but not warnings that aren't lints, such as a `clippy.toml` path
/// that names nothing.
fn clippy(cargo_clippy: &mut Command) -> Result<()> {
    let format = if thisos_report::color() {
        "--message-format=json-diagnostic-rendered-ansi"
    } else {
        "--message-format=json"
    };
    let out = thisos_report::run(
        cargo_clippy.args([format, "--", "-D", "warnings"]),
        Stdout::Keep,
    )
    .with_context(|| format!("running {}", show(cargo_clippy)))?;
    let messages = String::from_utf8(out.stdout).context("cargo's JSON messages")?;
    let (rendered, warnings) = diagnostics(&messages)?;
    thisos_report::log(&rendered);
    ensure!(
        out.status.success(),
        "{} failed: {}",
        show(cargo_clippy),
        out.status
    );
    ensure!(
        warnings == 0,
        "{} passed but reported warnings that aren't lints, {warnings} in all",
        show(cargo_clippy)
    );
    Ok(())
}

/// The rendered diagnostics in `messages`, cargo's JSON messages, and how
/// many of them are warnings.
fn diagnostics(messages: &str) -> Result<(String, usize)> {
    let mut rendered = String::new();
    let mut warnings = 0;
    for line in messages.lines() {
        let message: Value =
            serde_json::from_str(line).with_context(|| format!("cargo message {line:?}"))?;
        if message["reason"] != "compiler-message" {
            continue;
        }
        let diagnostic = &message["message"];
        if diagnostic["level"] == "warning" {
            warnings += 1;
        }
        if let Some(text) = diagnostic["rendered"].as_str() {
            rendered.push_str(text);
        }
    }
    Ok((rendered, warnings))
}

#[cfg(test)]
mod tests {
    use super::{diagnostics, steps};
    use crate::scope::Scope;

    fn names(paths: &[&str]) -> Vec<String> {
        steps(&Scope::touching(paths).unwrap())
            .unwrap()
            .iter()
            .map(|step| step.name.full())
            .collect()
    }

    #[test]
    fn a_change_gets_only_the_checks_it_reaches() {
        assert_eq!(
            names(&["README.md", "docs/design.md"]),
            Vec::<String>::new()
        );

        let elf = names(&["lib/elf/src/lib.rs"]);
        for wanted in [
            "host tests lib/elf",
            "miri lib/elf",
            "miri arch/x86_64",
            "clippy aarch64 kernel tests",
            "QEMU tests aarch64, 1 CPU",
            "build x86_64",
        ] {
            assert!(elf.iter().any(|name| name == wanted), "{wanted} missing");
        }
        for unneeded in ["miri lib/acpi", "clippy xtask", "cargo deny root"] {
            assert!(
                !elf.iter().any(|name| name == unneeded),
                "{unneeded} included"
            );
        }

        let xtask = names(&["xtask/src/commits.rs"]);
        for wanted in [
            "clippy xtask",
            "host tests xtask",
            "QEMU tests x86_64, 4 CPUs",
            "build aarch64",
        ] {
            assert!(xtask.iter().any(|name| name == wanted), "{wanted} missing");
        }
        for unneeded in ["clippy x86_64", "rustfmt root", "miri", "cargo deny"] {
            assert!(
                !xtask.iter().any(|name| name.starts_with(unneeded)),
                "{unneeded} included"
            );
        }
    }

    /// Clippy's messages on nightly-2026-11-04 for `thisos-abi` with
    /// `-D warnings`, when `clippy.toml` named `core::mem::nonexistent_fn`.
    /// Paths shortened to `/src/thisos`.
    const BAD_PATH: &str = r#"{"reason":"compiler-message","package_id":"path+file:///src/thisos/abi#thisos-abi@0.0.0","manifest_path":"/src/thisos/abi/Cargo.toml","target":{"kind":["lib"],"crate_types":["lib"],"name":"thisos_abi","src_path":"/src/thisos/abi/src/lib.rs","edition":"2024","doc":true,"doctest":false,"test":false},"message":{"rendered":"warning: `core::mem::nonexistent_fn` does not refer to a reachable function\n  --> /src/thisos/clippy.toml:22:14\n   |\n22 |     { path = \"core::mem::nonexistent_fn\", reason = \"probe\" },\n   |              ^^^^^^^^^^^^^^^^^^^^^^^^^^^\n   |\n   = help: add `allow-invalid = true` to the entry to suppress this warning\n\n","$message_type":"diagnostic","children":[{"children":[],"code":null,"level":"help","message":"add `allow-invalid = true` to the entry to suppress this warning","rendered":null,"spans":[]}],"level":"warning","message":"`core::mem::nonexistent_fn` does not refer to a reachable function","spans":[{"byte_end":1889,"byte_start":1862,"column_end":41,"column_start":14,"expansion":null,"file_name":"/src/thisos/clippy.toml","is_primary":true,"label":null,"line_end":22,"line_start":22,"suggested_replacement":null,"suggestion_applicability":null,"text":[{"highlight_end":41,"highlight_start":14,"text":"    { path = \"core::mem::nonexistent_fn\", reason = \"probe\" },"}]}],"code":null}}
{"reason":"compiler-artifact","package_id":"path+file:///src/thisos/abi#thisos-abi@0.0.0","manifest_path":"/src/thisos/abi/Cargo.toml","target":{"kind":["lib"],"crate_types":["lib"],"name":"thisos_abi","src_path":"/src/thisos/abi/src/lib.rs","edition":"2024","doc":true,"doctest":false,"test":false},"profile":{"opt_level":"1","debuginfo":2,"debug_assertions":true,"overflow_checks":true,"test":false},"features":[],"filenames":["/src/thisos/target/x86_64-unknown-none/debug/build/thisos-abi/e37af892a56a34a2/out/libthisos_abi-e37af892a56a34a2.rmeta"],"executable":null,"fresh":false}
{"reason":"build-finished","success":true}"#;

    #[test]
    fn counts_a_warning_that_is_not_a_lint() {
        let (rendered, warnings) = diagnostics(BAD_PATH).unwrap();
        assert_eq!(warnings, 1);
        assert!(rendered.starts_with(
            "warning: `core::mem::nonexistent_fn` does not refer to a reachable function\n"
        ));

        let clean: String = BAD_PATH
            .lines()
            .skip(1)
            .map(|line| format!("{line}\n"))
            .collect();
        assert_eq!(diagnostics(&clean).unwrap(), (String::new(), 0));
    }
}
