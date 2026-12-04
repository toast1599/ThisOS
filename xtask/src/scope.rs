//! Which checks a change needs, from the paths it touches.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::cmd::{cargo, output};
use crate::{commits, ramdisk, root};

/// Files that every check reads, so that a change to one needs all of `ci`.
/// So does anything under `.github/`.
const GLOBAL: [&str; 7] = [
    "Cargo.toml",
    "Cargo.lock",
    "xtask/Cargo.lock",
    "rust-toolchain.toml",
    ".cargo/config.toml",
    "clippy.toml",
    "deny.toml",
];

/// The kernel's package, which the QEMU tests boot.
pub const KERNEL: &str = "thisos-kernel";

/// What a change needs checked.
pub struct Scope {
    /// Whether it needs all of `ci`, whatever the fields below say.
    all: bool,
    /// The root workspace's packages it reaches, by name, with their
    /// directories relative to the root: those whose files it touches, and
    /// every package that depends on one of those.
    packages: BTreeMap<String, PathBuf>,
    /// Whether it touches xtask or a package xtask depends on.
    xtask: bool,
    /// Whether it touches a manifest in the root workspace.
    root_manifests: bool,
    /// Whether it touches a manifest in xtask's workspace.
    xtask_manifests: bool,
    summary: String,
}

/// A package of the root workspace, as [`Scope`] sees it.
struct Package {
    name: String,
    /// Its directory, relative to the root.
    dir: PathBuf,
    /// The names of the root workspace's packages it depends on.
    deps: Vec<String>,
}

impl Scope {
    /// All of `ci`, for `--full`.
    pub fn full() -> Scope {
        Scope {
            all: true,
            packages: BTreeMap::new(),
            xtask: true,
            root_manifests: true,
            xtask_manifests: true,
            summary: "all of ci, as --full asks".to_owned(),
        }
    }

    /// What the changes since `base`'s fork from `HEAD` need: those
    /// committed since, those in the working tree and untracked files.
    pub fn since(base: &str) -> Result<Scope> {
        let fork = output(commits::git().args(["merge-base", base, "HEAD"]))
            .with_context(|| format!("finding where HEAD forks from {base}"))?;
        let fork = fork.trim();
        let mut paths = output(
            commits::git()
                .args(["diff", "--name-only", "--no-renames", "-z"])
                .arg(fork),
        )?;
        paths.push_str(&output(commits::git().args([
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
        ]))?);
        let paths: Vec<&str> = paths.split('\0').filter(|path| !path.is_empty()).collect();
        let mut scope = Scope::touching(&paths)?;
        let short = output(commits::git().args(["rev-parse", "--short", fork]))?;
        scope.summary = format!("changes since {}: {}", short.trim(), scope.summary);
        Ok(scope)
    }

    /// What a change to `paths`, relative to the root, needs.
    pub fn touching(paths: &[&str]) -> Result<Scope> {
        let packages = metadata(cargo().args(["metadata", "--format-version", "1", "--no-deps"]))?;
        let xtask = metadata(cargo().args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--manifest-path",
            "xtask/Cargo.toml",
        ]))?;
        let xtask_deps: BTreeSet<&str> = xtask
            .iter()
            .flat_map(|package| &package.deps)
            .map(String::as_str)
            .collect();
        Ok(Scope::of(paths, &packages, &xtask_deps))
    }

    /// What a change to `paths`, relative to the root, needs, in a root
    /// workspace of `packages` and an xtask that depends on the packages
    /// named in `xtask_deps`.
    fn of(paths: &[&str], packages: &[Package], xtask_deps: &BTreeSet<&str>) -> Scope {
        let all = |why: String| Scope {
            summary: format!("{why}; all of ci"),
            ..Scope::full()
        };
        let mut touched = BTreeSet::new();
        let mut xtask = false;
        let mut root_manifests = false;
        let mut xtask_manifests = false;
        let mut docs = false;
        for &path in paths {
            let manifest = Path::new(path).ends_with("Cargo.toml");
            if GLOBAL.contains(&path) || path.starts_with(".github/") {
                return all(format!("{path}, which every check reads"));
            }
            if path.starts_with("xtask/") {
                xtask = true;
                xtask_manifests |= manifest;
            } else if docs_only(path) {
                docs = true;
            } else if let Some(package) = packages
                .iter()
                .filter(|package| Path::new(path).starts_with(&package.dir))
                .max_by_key(|package| package.dir.as_os_str().len())
            {
                touched.insert(package.name.as_str());
                root_manifests |= manifest;
            } else {
                return all(format!("{path}, which no package holds"));
            }
        }

        let mut reached = touched.clone();
        loop {
            let before = reached.len();
            for package in packages {
                if package
                    .deps
                    .iter()
                    .any(|dep| reached.contains(dep.as_str()))
                {
                    reached.insert(&package.name);
                }
            }
            if reached.len() == before {
                break;
            }
        }
        let xtask_reached = xtask || xtask_deps.iter().any(|dep| reached.contains(dep));

        let mut parts: Vec<&str> = touched.iter().copied().collect();
        if xtask {
            parts.push("xtask");
        }
        if docs {
            parts.push("docs");
        }
        if parts.is_empty() {
            parts.push("none");
        }
        let mut summary = parts.join(", ");
        if reached.len() > touched.len() || (xtask_reached && !xtask) {
            let and_xtask = if xtask_reached { " and xtask" } else { "" };
            summary.push_str(&format!(
                "; with what depends on them, {} packages{and_xtask}",
                reached.len()
            ));
        }
        if reached.is_empty() && !xtask_reached {
            summary.push_str("; nothing to check");
        }
        Scope {
            all: false,
            packages: packages
                .iter()
                .filter(|package| reached.contains(package.name.as_str()))
                .map(|package| (package.name.clone(), package.dir.clone()))
                .collect(),
            xtask: xtask_reached,
            root_manifests,
            xtask_manifests,
            summary,
        }
    }

    /// The root workspace's packages to check by name, or `None` for all of
    /// them.
    pub fn packages(&self) -> Option<impl Iterator<Item = &str>> {
        (!self.all).then(|| self.packages.keys().map(String::as_str))
    }

    /// Whether the package named `name` needs checking.
    pub fn has(&self, name: &str) -> bool {
        self.all || self.packages.contains_key(name)
    }

    /// Whether the crate whose manifest is `manifest` needs checking.
    pub fn has_manifest(&self, manifest: &Path) -> bool {
        self.all
            || manifest
                .parent()
                .and_then(|dir| dir.strip_prefix(root()).ok())
                .is_some_and(|dir| self.packages.values().any(|package| package == dir))
    }

    /// Whether any of the root workspace needs checking.
    pub fn root(&self) -> bool {
        self.all || !self.packages.is_empty()
    }

    pub fn xtask(&self) -> bool {
        self.all || self.xtask
    }

    /// Whether the images need building and booting: the change reaches
    /// the kernel, a ramdisk program or xtask, which builds and runs them.
    pub fn boots(&self) -> bool {
        self.xtask() || self.has(KERNEL) || ramdisk::PROGRAMS.iter().any(|name| self.has(name))
    }

    /// Whether `cargo deny` needs to check the root workspace.
    pub fn deny_root(&self) -> bool {
        self.all || self.root_manifests
    }

    /// Whether `cargo deny` needs to check xtask's workspace.
    pub fn deny_xtask(&self) -> bool {
        self.all || self.xtask_manifests
    }

    /// What the change touches and reaches, for the user.
    pub fn summary(&self) -> &str {
        &self.summary
    }
}

/// Whether no check reads `path`: Markdown at the root, anything under
/// `docs/` and the licenses. A crate could take Markdown under its own
/// directory into its docs with `include_str!`, so only the root's counts.
fn docs_only(path: &str) -> bool {
    (!path.contains('/') && path.ends_with(".md"))
        || path.starts_with("docs/")
        || path.starts_with("LICENSE-")
}

/// The packages `cargo_metadata`, a `cargo metadata --no-deps` command,
/// reports, with only the dependencies that are paths.
fn metadata(cargo_metadata: &mut Command) -> Result<Vec<Package>> {
    let json: Value =
        serde_json::from_str(&output(cargo_metadata)?).context("cargo metadata's output")?;
    json["packages"]
        .as_array()
        .context("cargo metadata gave no packages")?
        .iter()
        .map(|package| {
            let name = package["name"]
                .as_str()
                .context("cargo metadata gave a package no name")?;
            let manifest = package["manifest_path"]
                .as_str()
                .with_context(|| format!("cargo metadata gave {name} no manifest_path"))?;
            let dir = Path::new(manifest)
                .parent()
                .and_then(|dir| dir.strip_prefix(root()).ok())
                .with_context(|| {
                    format!(
                        "{name}'s manifest {manifest} isn't under {}",
                        root().display()
                    )
                })?;
            let deps = package["dependencies"]
                .as_array()
                .with_context(|| format!("cargo metadata gave {name} no dependencies"))?
                .iter()
                .filter(|dep| dep["path"].is_string())
                .filter_map(|dep| dep["name"].as_str())
                .map(String::from)
                .collect();
            Ok(Package {
                name: name.to_owned(),
                dir: dir.to_owned(),
                deps,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use super::{KERNEL, Package, Scope};

    fn package(name: &str, dir: &str, deps: &[&str]) -> Package {
        Package {
            name: name.to_owned(),
            dir: PathBuf::from(dir),
            deps: deps.iter().map(|&dep| dep.to_owned()).collect(),
        }
    }

    /// A slice of the real graph: the kernel on hal and elf, hal on frames,
    /// init on elf, and xtask on hal.
    fn scope(paths: &[&str]) -> Scope {
        let packages = [
            package(KERNEL, "kernel", &["thisos-hal", "thisos-elf"]),
            package("thisos-hal", "hal", &["thisos-frames"]),
            package("thisos-frames", "lib/frames", &[]),
            package("thisos-elf", "lib/elf", &[]),
            package("thisos-init", "user/init", &["thisos-elf"]),
            package("thisos-acpi", "lib/acpi", &[]),
        ];
        Scope::of(paths, &packages, &BTreeSet::from(["thisos-hal"]))
    }

    fn names(scope: &Scope) -> Vec<&str> {
        scope.packages().map(Iterator::collect).unwrap_or_default()
    }

    #[test]
    fn docs_need_nothing() {
        let scope = scope(&["README.md", "docs/design.md", "LICENSE-MIT"]);
        assert_eq!(names(&scope), Vec::<&str>::new());
        assert!(!scope.root() && !scope.xtask() && !scope.boots());
        assert!(!scope.deny_root() && !scope.deny_xtask());
        assert_eq!(scope.summary(), "docs; nothing to check");
    }

    #[test]
    fn a_crate_reaches_what_depends_on_it() {
        let scope = scope(&["lib/elf/src/lib.rs"]);
        assert_eq!(names(&scope), ["thisos-elf", "thisos-init", KERNEL]);
        assert!(scope.boots() && !scope.xtask() && !scope.deny_root());

        let scope = self::scope(&["lib/frames/Cargo.toml"]);
        assert_eq!(names(&scope), ["thisos-frames", "thisos-hal", KERNEL]);
        assert!(scope.xtask() && scope.deny_root() && !scope.deny_xtask());

        let scope = self::scope(&["lib/acpi/data/83da.madt"]);
        assert_eq!(names(&scope), ["thisos-acpi"]);
        assert!(!scope.boots());
    }

    #[test]
    fn xtask_builds_and_boots_but_reaches_no_crate() {
        let scope = scope(&["xtask/src/commits.rs", "xtask/report/Cargo.toml"]);
        assert_eq!(names(&scope), Vec::<&str>::new());
        assert!(scope.xtask() && scope.boots() && !scope.has(KERNEL));
        assert!(scope.deny_xtask() && !scope.deny_root());
    }

    #[test]
    fn workspace_files_and_strays_need_everything() {
        for path in [
            "Cargo.lock",
            "xtask/Cargo.lock",
            ".github/workflows/ci.yml",
            "lib/README.md",
            "tools/new.sh",
        ] {
            let scope = scope(&["docs/design.md", path]);
            assert!(scope.packages().is_none(), "{path}");
            assert!(scope.has("thisos-anything") && scope.deny_root(), "{path}");
        }
    }
}
