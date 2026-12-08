# Contributing to ThisOS

This file covers how ThisOS code is written, tested and decided. What the system is lives in [docs/design.md](docs/design.md).

## Decisions

Every choice that has a reasonable alternative goes to the maintainer before its code is written. This covers implementation details as well as design. The answers then go to one of three places:

- Answers that change what the system is, or an interface between crates, update `docs/design.md`.
- Answers that are hard to reverse also get a record in `docs/adr/`. These are the syscall ABI, the kernel's object model, IPC semantics and policies like the ones in this file.
- Everything else is stated in the commit message.

An ADR has a status line, a date, and three sections: Context, Decision and Consequences. It is under a page long, and is numbered in sequence (`0005-short-name.md`). A provisional ADR says what will confirm it. When a later change makes part of an ADR untrue, that part is corrected in place and the date line adds `updated <date>`; Git keeps what it said before.

## Work items

Each milestone is a GitHub milestone. A work item of two or more related commits is a GitHub issue, opened when work on it starts and closed by the item's last commit; a change of one commit has no issue, so the issue count stays a count of real work items. Commits and landing below says how commits are written and how they land. What lands at once, a work item or one part of a larger one (see Commits and landing), is small enough to review in one sitting, and ends with something that builds or boots.

aarch64 runs behind x86_64 ([0006](docs/adr/0006-aarch64-behind-x86_64.md)). A work item is built and tested for x86_64. When it adds a HAL call, the aarch64 crate gets a stub that panics with `<call> isn't ported to aarch64`, and `cargo xtask ci` has to stay green, which builds and lints aarch64 too. A port to aarch64 is a work item of its own, scheduled through a decision round, and a milestone's closing notes list what aarch64 still lacks.

## Commits and landing

Every commit is one logical change that builds and passes the checks on its own, so that `git bisect` can stop anywhere in the history. A work item can take several commits, and no commit holds parts of two.

A commit message starts with a subject in the imperative that says what changed, about 60 characters and never over 72, such as `Check the ready queue before an idle CPU sleeps`, then a blank line. A body follows only when the reason isn't obvious from the subject, or to record a decision (see Decisions). Trailers come last, one per line:

- `Fixes: <SHA> ("<subject>")` when the commit that introduced the bug is known, with the first 12 hex digits of its SHA and its subject, on one line however long: `Fixes: 9a507c6e556c ("Spread init's programs over every CPU")`.
- `Refs #N` on each of work item N's commits but the last, and `Closes #N` on the last, which closes the issue when it reaches `main`. No other commit puts a closing keyword (`close`, `fix` or `resolve`, in any form) before an issue number, since GitHub would close the issue then.
- No `Co-authored-by` trailers.

Each work item gets a branch from `main` named `<issue>-<short-name>`, such as `123-practices`, which is pushed to GitHub so that CI runs on it. A change with no issue gets a branch whose name doesn't start with a digit, such as `banned-lifetime`, and its commits carry no `Refs` line and no closing keyword. An item too large to review at once lands in parts, each from a branch of its own, such as `123-release`, and only the last part's tip says `Closes #N`. A problem found in review is fixed in the commit that has it, not in a new one: `git commit --fixup=<sha>`, `git rebase --autosquash origin/main`, then `git push --force-with-lease` to the item's branch. `main` is never force-pushed.

GitHub's CI checks only the tip of each push, so a broken commit in the middle could land unseen. Before any push of a branch, `cargo xtask commits` has to pass its tip: it checks each commit's message, runs on each commit on its own the faster half of the checks that commit's changes need, and on the tip all the checks the branch's changes need (see xtask). `cargo xtask hooks`, once per clone, installs a pre-push hook that refuses to push a branch whose tip `commits` hasn't passed.

A branch lands once CI has passed on its pushed tip and the maintainer has reviewed it, by a fast-forward from the command line: `git push origin <branch>:main`. `main` then holds the exact commits CI tested, with their SHAs and signatures. If `main` has moved on since, the fast-forward is refused: the branch is rebased onto `origin/main`, pushed again, and lands once CI passes on its new tip. The repository has pull requests turned off, and nothing lands through a merge commit, which would break the linear history.

Commits and tags are signed with an SSH key, which Git 2.34 and later can sign with. The key only signs, so pushing can stay on HTTPS. Once per clone, with the key in the SSH agent if it has a passphrase:

```sh
git config gpg.format ssh
git config user.signingkey ~/.ssh/id_ed25519.pub
git config commit.gpgSign true
git config tag.gpgSign true
```

The public key goes on GitHub as a signing key, through Settings, SSH and GPG keys, New SSH key, key type Signing Key, or with `gh ssh-key add --type signing` once `gh auth refresh -s admin:ssh_signing_key` has granted the scope. GitHub then shows the commits as Verified.

When a design milestone closes, its last commit on `main` is tagged `v0.N.0` for milestone N, with an annotated, signed tag whose message is the milestone's title: `git tag -s v0.5.0 -m "M5: User-space drivers"`, then `git push origin v0.5.0`. The commit before the tag sets `version` in the root `Cargo.toml`'s `[workspace.package]` to the same `0.N.0`, so the build ID's version matches the last tag. Side milestones, such as SMP on x86_64, get no tag. Milestones 1 to 4 were tagged after the fact, at the commit `main` was on when each closed for the last time.

## Toolchain

The whole repository uses one pinned, dated nightly, set in `rust-toolchain.toml` and bumped by hand. It is the newest nightly that has rustfmt, clippy, Miri, `rust-src` and the `x86_64-unknown-none`, `x86_64-unknown-uefi` and `aarch64-unknown-none-softfloat` targets. The kernel builds for the prebuilt `x86_64-unknown-none` target, and for `aarch64-unknown-none-softfloat` on aarch64.

`rust-toolchain.toml` uses the minimal profile, and lists those components and targets explicitly.

Every crate uses the 2024 edition. Move to the 2027 edition once it is released, expected some time in 2027.

Build profiles:

- `panic = "abort"` in every profile, because the kernel can't unwind.
- Frame pointers are forced for target builds in `.cargo/config.toml`, so a panic can print a backtrace.
- Debug info is on in dev and release.
- Dev builds use `opt-level = 1`. At level 0 the kernel is slow and its stack frames are large.

There are two workspaces:

- The root workspace holds the target crates. Its `.cargo/config.toml` defaults to `x86_64-unknown-none`. Its `default-members` leave out `arch/aarch64`, whose assembly doesn't build for x86_64, so a plain `cargo build` at the root works.
- `xtask/` is its own workspace for host tooling, run as `cargo xtask`. Its own `.cargo/config.toml` sets the target to `x86_64-unknown-linux-gnu`, because cargo also reads the root one and `host-tuple` isn't accepted there; that is what lets rust-analyzer and plain `cargo` commands inside `xtask/` build for the host. Its members are xtask itself and `thisos-report` in `xtask/report/`, which draws xtask's output.

## xtask

Paths below that start with `target/` are in cargo's target directory, which is `target/` in the repository unless `CARGO_TARGET_DIR` or a cargo config moves it. xtask asks `cargo metadata` for it and keeps its images and caches there, and takes the ELF files' paths from cargo's JSON messages.

Every command but the hidden `qemu-test` runs as a list of named steps, through `thisos-report`, and stops at the first that fails; the rest show as skipped. A step captures the output of every command it runs, writes it to `target/xtask-logs/<n>-<step>.log`, which each run empties first, and shows all of it when the step fails. A step that `build`, say, opens inside one of `ci`'s steps only labels that step, so `ci`'s list has one step per command it runs. Steps of one kind that run one after another, such as the clippy pass of each crate, share a group. The output has two modes. Interactive mode, for a terminal, shows each finished step on a line with its time, the running step with a spinner and its last 5 lines of output, a percentage where its tools report one (libtest's test count, the Limine download, dd's bytes when flashing) and a bar of the steps done. A running group shows its steps under a header with a count, and folds into one line, such as `clippy  17 ok`, once they all pass; a group with a failure stays printed in full. Times sit at the terminal's right edge, the bar fills the width and long lines end in an ellipsis. Marks and times are green for a pass, red for a failure and yellow for an interrupt, and the tail colors cargo's status words, warnings and errors, and libtest's and the kernel's results. Children get `CARGO_TERM_COLOR=always`, and `NO_COLOR` turns colors off. Machine mode is ASCII lines, `[ n/N] ok|FAIL|skip|INTR  <step>  <time>`, then a summary, the error and the failed step's whole log. Under GitHub Actions each step's output is a `::group::` and a failure adds an `::error::` line, so the log follows the group instead. xtask picks interactive mode when standard error is a terminal and `CI` is unset or empty; `--output interactive|machine` overrides that. Interactive mode draws with Unicode under a UTF-8 locale and with ASCII on the Linux console or without UTF-8; `THISOS_GLYPHS=unicode|ascii` overrides that, and `--glyphs` overrides both. Everything the report shows goes to standard error, so a command's result, such as `build`'s path and ID, stays alone on standard output. `flash`'s question, sudo's password prompt and `run`'s QEMU get the terminal with the report hidden. Ctrl-C marks the running step interrupted, prints the summary and exits with status 130.

- `cargo xtask build` builds the user programs and the kernel, and writes a UEFI GPT disk image to `target/thisos.img` with `bootloader`'s `DiskImageBuilder`, then prints the image's path and its build ID. The loader's ramdisk is `target/thisos-ramdisk.tar`, a ustar archive of `init`, `hello`, `fault`, `ping`, `pong` and `checks`, each under its package's name without `thisos-`, which xtask writes with the `tar` crate with fixed owners, modes and times; every image of an architecture, test images included, carries the same one. aarch64's, built for that target, is `target/thisos-aarch64-ramdisk.tar`. It uses the dev profile; `--release` builds release. `build`, `run` and `test` take `--arch aarch64`, which builds for aarch64 and writes `target/thisos-aarch64.img` with Limine instead, which loads the ramdisk as a module: xtask downloads Limine's binary release 12.9.6 once, checks its SHA-256, caches it in `target/limine/12.9.6/`, and writes the GPT and FAT partition itself with the `gpt` and `fatfs` crates. `flash` is x86_64 only.
  The build ID is `ThisOS <version> <commit> <profile> <time>`, for example `ThisOS 0.4.0 v0.4.0-55-g77f0405-dirty debug 2026-12-05T09:35Z`: the commit is `git describe --always --dirty`, and the time is when xtask built it, in UTC. xtask passes everything after the version to the kernel build as `THISOS_BUILD`. The kernel logs the whole ID as its first line, or `unknown build` in place of the rest when built without xtask. The image holds the ID in `thisos-build.txt` at the root of its FAT partition. `--tests` builds the laptop test image instead (see below), whose ID has `tests` after the profile, as in `ThisOS 0.4.0 v0.4.0-55-g77f0405 debug tests 2026-12-05T15:00Z`. `cargo xtask test` gives the QEMU tests the same kind of ID.
- `cargo xtask run` builds, then boots the image in QEMU with a window for the framebuffer and serial output on the terminal. QEMU's monitor is on Ctrl-Alt-2 in that window. `--gdb` starts QEMU's gdb stub on TCP port 1234 and starts the CPU paused.

QEMU runs:

- the q35 machine, one CPU or as many as `--cpus N` on `run`, `test` and `stress` gives, up to 64, and 512 MiB of RAM; aarch64 takes only one (ADR 0006)
- KVM with the host's CPU when `/dev/kvm` is usable, and otherwise TCG emulation of a qemu64 CPU with x2APIC, which the kernel's timer needs, and SMEP and SMAP added; `--tcg` on `test` and `stress` uses TCG even where KVM is usable, since some races show only under its timing
- the image as USB storage on an xHCI controller, the way the laptop boots its stick
- `-no-reboot`, so a triple fault closes QEMU and doesn't loop
- for aarch64, the virt machine with `gic-version=3,acpi=off` instead, a `cortex-a76` under TCG and `-device ramfb`; without `acpi=off`, edk2 hands Limine no device tree
- `cargo xtask flash` builds, then writes the image, or with `--tests` the test image, to the USB stick for a laptop run (see below).
- `cargo xtask test` runs the host tests of every `lib/*` crate, `thisos-abi`, `thisos-rt` and both arch crates, then the QEMU tests with `cargo test -p thisos-kernel`. It is the only way to run the QEMU tests: it sets cargo's runner for the target, as `CARGO_TARGET_X86_64_UNKNOWN_NONE_RUNNER` or `CARGO_TARGET_AARCH64_UNKNOWN_NONE_SOFTFLOAT_RUNNER`, to its own hidden `qemu-test` subcommand, with the path of the ramdisk, which it builds first, because cargo starts the runner in `kernel/`, where the `xtask` alias's relative manifest path doesn't resolve. A bare `cargo test -p thisos-kernel` runs the kernel ELF on the host, which dies with SIGSEGV.
- `cargo xtask stress` builds the kernel's tests once, then runs only the x86_64 QEMU tests again and again, cycling through the CPU counts `--cpus` lists (`2,4,18` by default) for `--runs` rounds (10 by default), a step per run, and stops at the first failure, whose log is in `target/xtask-logs/`. Every run gets the build's ID, so the kernel isn't rebuilt when the minute turns. It is for races that fail one run in many, under KVM on the laptop.
- `cargo xtask ci` runs locally the checks CI runs, in CI's order, and stops at the first failure. It runs those that the changes since where `HEAD` forks from `origin/main`, or from `--base <rev>`, need, committed or not, and prints what they touch first; `--full` runs them all. All of them are: the source check for banned patterns that no lint catches (`static mut`, `&'static mut`, unchecked operations and comment lines over 80 columns, see Banned patterns); rustfmt on both workspaces; clippy with `-D warnings`, also failing on warnings that aren't lints, on the root workspace but the aarch64 crate for `x86_64-unknown-none`, on the kernel's tests for the same target, on the kernel, the aarch64 crate, `thisos-rt` and the ramdisk's programs for `aarch64-unknown-none-softfloat`, on the kernel's tests for that target, on each `lib/*` crate, `thisos-abi`, `thisos-rt` and both arch crates for the host with their tests, and on xtask's workspace with its tests; the host tests of xtask's workspace; `cargo xtask test` for x86_64; the x86_64 QEMU tests again on 4 CPUs; the aarch64 QEMU tests, without the host tests again; Miri on each `lib/*` crate, `thisos-abi`, `thisos-rt` and both arch crates, the arch crates with `-Zmiri-permissive-provenance`; `cargo deny` on both workspaces; `cargo xtask build` for both architectures. A change to a root-workspace crate reaches that crate and every crate that depends on it through a path dependency, as `cargo metadata` reports them, and those get their clippy passes, host tests and Miri. One that reaches the kernel or a ramdisk program, or touches xtask, which builds and boots the images, gets both image builds and all three QEMU runs. One that touches xtask or reaches a crate it depends on (`thisos-hal`, `thisos-ustar`, and `thisos-frames` through the first) gets xtask's rustfmt, clippy and tests. A changed `Cargo.toml` gets `cargo deny` on its workspace. Markdown at the root, `docs/` and the licenses need no check. The root `Cargo.toml`, both `Cargo.lock` files, `rust-toolchain.toml`, `.cargo/config.toml`, `clippy.toml`, `deny.toml`, anything under `.github/` and any path that no crate holds need every check. When `cargo deny` runs, it needs `cargo-deny` installed (`cargo install cargo-deny --locked`) and checks for it first.
- `cargo xtask commits` checks a branch's commits after `origin/main`, or after `--base <rev>`, before it is pushed. The base has to be in `origin/main` or a tip `commits` passed, as a branch built on another's unlanded one has, so that every commit since `origin/main` is checked. It needs a clean working tree and a branch named `<issue>-<short-name>` or, for a change with no issue, a name that doesn't start with a digit. It lints every message against Commits and landing: a subject of at most 72 characters and a blank line after it, `Fixes:` trailers in their form and no `Co-authored-by`; on an issue's branch, `Refs #N` on each commit but the last, `Refs #N` or `Closes #N` on the last and no closing keyword but the last commit's `Closes #N`; on a branch with no issue, no `Refs` line and no closing keyword. Then it runs `git rebase --reschedule-failed-exec --exec` over those commits, which runs `cargo xtask commit-check`, a hidden subcommand, on each, so that each commit is checked by its own xtask: those of `ci`'s banned-pattern, rustfmt, clippy, host-test and build steps that the commit's changes since its parent need, without the QEMU tests, Miri and `cargo deny`, with logs in `target/xtask-commit-logs/`. A commit that touches only docs gets no check. Each commit builds with the toolchain its own `rust-toolchain.toml` names. A failing commit stops the rebase there, checked out; fixing it, `git commit --amend` and `git rebase --continue` check it again and go on, and `commits` then has to run again. A rebase onto a newer `origin/main` moves the branch there. Last, it runs `cargo xtask commit-check --base <base>`, all of `ci` that the changes since the base need, on the tip with the tip's own xtask, and records the tip's SHA as a file in `xtask-commits/` in Git's common directory, `.git/` in the main worktree, which every worktree of the clone shares, so a tip passed in one worktree can be pushed from another. `clean` removes the records.
- `cargo xtask hooks` writes the pre-push hook, which refuses to push to a remote branch a commit that has no record in `xtask-commits/` in Git's common directory, which it finds when it runs, from whichever worktree is pushing. It goes by the remote branch, so `git push origin HEAD:main` and `git push origin <sha>:main` are checked too. Tags and deletions go through. It replaces a pre-push hook an older xtask wrote, and no other.
- `cargo xtask clean` empties cargo's target directory for the root workspace and for xtask's, a step each, or one step when `CARGO_TARGET_DIR` or a cargo config makes them the same. It removes the entries itself instead of running `cargo clean`, keeps `target/xtask-logs/`, which holds its own logs, and keeps the OVMF and Limine downloads in `target/ovmf/` and `target/limine/` unless given `--all`. Each step's line says how much disk space it freed and the summary gives the total; `-s` (`--summary`) leaves the sizes off the step lines. A file cargo hard-linked into several places counts once. A last step removes the pass records of `cargo xtask commits`.
- `cargo xtask font` rasterizes `xtask/assets/JetBrainsMono-Regular.ttf` (v2.304, under the SIL Open Font License in `xtask/assets/OFL.txt`) with `fontdue` into one 8-bit coverage bitmap per size in `lib/console/src/font/`, and writes the `font.rs` that embeds them. The TTF, the bitmaps and `font.rs` are committed, so ordinary builds never run the rasterizer. It prints any glyphs it had to clip to their cell.

OVMF comes from the `ovmf-prebuilt` crate at a pinned release, `edk2-stable202605-r1`, which xtask caches in `target/ovmf/`. Each run copies the firmware's variables file to `target/ovmf-vars.fd`, or `target/ovmf-vars-aarch64.fd`, so every boot starts from the same state.

## Unsafe code

`thisos-arch-x86_64`, `thisos-arch-aarch64` and `thisos-rt` are the only crates allowed unsafe code; `thisos-rt` needs it for the syscall instruction and the cycle counter, one module of them per architecture, `_start` and the symbol its `entry!` exports. Every other crate starts with `#![forbid(unsafe_code)]`, except `thisos-frames`, which has `#![deny(unsafe_code)]` and one `#[expect(unsafe_code)]`, on the declaration of `Frame::reclaim`: an unsafe function with no unsafe block, which the arch crate calls to make a `Frame` again from a page-table entry. This is an attribute and not a workspace lint, because Cargo can't combine a crate's own `[lints]` table with the workspace's. Adding a crate to the exception list, or another exception to a crate, is a decision like any other.

Neither `forbid(unsafe_code)` nor clippy's unsafe lints check code that a macro from another crate expands into, and a `macro_rules!` body is only checked where it is expanded. So unsafe code reaches the kernel through `thisos_arch_x86_64::entry!` and the `bootloader_api::entry_point!` it calls, through `thisos_arch_aarch64::entry!`, whose expansion is a `#[unsafe(no_mangle)]` function that `_start` calls, and into every program through `thisos_rt::entry!`, whose expansion is a `#[unsafe(export_name)]` function, and no lint checks the SAFETY comment inside the arch crates' `entry!`. A dependency whose macros a forbidding crate uses is reviewed as unsafe code. A macro in the arch crate or `thisos-rt` that expands to unsafe code follows the rules below as if its expansion were written in that crate.

Inside the exception list:

- Every `unsafe` block has a `// SAFETY:` comment saying which invariant holds and why.
- Every `unsafe fn` has a `# Safety` section in its docs.
- Each unsafe block does one unsafe operation.
- Each unsafe operation is wrapped once, in a type whose API is safe and whose invariants are encoded in the type. Examples: physical and virtual address newtypes, a frame that isn't `Copy`, a guard that restores interrupts when dropped, typed MMIO registers.

Tests back up a `// SAFETY:` argument; they don't replace it.

## Banned patterns

These are banned in every crate, with or without unsafe code, and the record of why is [0005](docs/adr/0005-banned-patterns.md). Each says what to do instead, and how it is caught: by a lint, by `banned::check` in `cargo xtask ci`, or only in review. Breaking one is a decision like adding a crate to the unsafe exception list.

Memory and aliasing:

- **`static mut`.** Use a static of an atomic, a write-once cell such as the arch crate's `Once`, a lock, or a wrapper over an `UnsafeCell` that encodes who uses it, as the IST stacks do. Caught by the xtask check.
- **`&'static mut`.** Reach kernel-lifetime memory through a `&'static T` with interior mutability, or through a type that wraps a raw pointer and has a safe API. The one exception is the loader's entry signature, `fn(&'static mut BootInfo) -> !`, which `bootloader_api::entry_point!` fixes: the reference goes no further than the function `entry!` generates and `boot_info`, and never leaves the arch crate. Caught by the xtask check, which allows those two lines, and in review where the lifetime is inferred.
- **References to memory the hardware or another mapping writes**: page tables, whose Accessed and Dirty bits the CPU sets; MMIO; the framebuffer; DMA buffers. Reach it through a raw pointer, one volatile or atomic access at a time, as the framebuffer's `FramebufferPixels` and the arch crate's `paging` module do. The one exception is the slice that `bootloader_api`'s `FrameBuffer::buffer_mut` returns, which is the loader's only way to give the framebuffer's address: `framebuffer()` in the arch crate takes the pointer range from it and never reads or writes through it. Caught in review.
- **Unbounded lifetimes.** A reference made from a raw pointer borrows from the value that owns the memory, or lasts one expression; never `&*ptr` or `slice::from_raw_parts` with a lifetime the caller picks freely. Caught in review.
- **Leaking to get `'static`.** No `Box::leak`, `Vec::leak`, `String::leak`, `mem::forget` or `ManuallyDrop` to make a `'static` or skip a destructor; kernel-lifetime values go in statics. Caught by `clippy::mem_forget` and `disallowed-methods` in `clippy.toml`.

Values:

- **`transmute`.** Use `From` and `TryFrom`, `to_le_bytes` and `from_le_bytes`, or a pointer's `cast()`. Caught by `disallowed-methods`.
- **Uninitialized memory.** No `mem::zeroed`, `MaybeUninit::uninit().assume_init()` or `Vec::set_len` over unwritten memory. Use const constructors, and `MaybeUninit::write` before reading. Caught by `disallowed-methods` and clippy's default `uninit_assumed_init` and `uninit_vec`.
- **Integers turned into pointers.** Pointers keep their provenance through `addr`, `with_addr` and `map_addr`. An integer becomes a pointer, through exposed provenance or the `x86_64` crate's `VirtAddr::as_ptr`, only in an arch crate, and only for an address that reaches it as an integer from the hardware or the loader, or that the arch crate maps itself: a register such as `rbp`, `x29`, CR3 or TTBR1, a `BootInfo` field, a physical address through the physical-memory mapping, device registers the aarch64 crate maps there, or a page the arch crate maps in the reserved level 4 entry (level 0 on aarch64), such as the heap's base. On aarch64 every such conversion goes through the crate's one `ptr_at`. The one exception outside the arch crates is `thisos-rt`'s heap base, memory it maps itself through the map syscall, in its one function `heap::base`. The SAFETY comment or a comment at the conversion says which. `clippy::as_conversions` already rules out `as` casts; `disallowed-methods` catches `ptr::with_exposed_provenance`, and review catches `as_ptr`.
- **Unchecked operations** such as `get_unchecked`, `unreachable_unchecked`, `unwrap_unchecked` and `str::from_utf8_unchecked`. Use the checked one; using an unchecked one needs a measurement that the check matters, and a decision. Caught by the xtask check, which fails on any name with an `unchecked` part between underscores, in every crate and in xtask, and for the seven `clippy.toml` lists also by `disallowed-methods`. The one exception is `Descriptor::tss_segment_unchecked` in the x86_64 crate's `trap.rs`: the safe `tss_segment` needs a `&'static TaskStateSegment`, which `Tss::slot`'s atomic writes would alias. The check allows that name in that file only.

Concurrency, handlers and escape hatches:

- **A lock shared with a handler.** A trap or interrupt handler never takes a lock that ordinary code holds while traps or interrupts can arrive, because the handler then spins forever. The panic path's `try_lock_unlisted` is how the trap report avoids it, and the logger holds its ring's and its sinks' locks only with interrupts off, so that interrupt handlers can log. Logging unparks the logger's drainer, which takes the scheduler's lock, so nothing logs while holding that lock. Caught in review, and in debug builds by the ranks (Locks).
- **`unsafe impl Send` or `Sync` on a type that doesn't encode the invariant.** Only a type that wraps one resource and says in its SAFETY comment why sharing or moving it is sound, like `Once`, the IST `Stack` and `FramebufferPixels`; never a plain data struct, to get it into a static. Caught in review.
- **`#[allow]`.** Silence a lint with `#[expect(lint, reason = "...")]`, so that an exception nobody needs any more fails the build. Caught by `clippy::allow_attributes` and `clippy::allow_attributes_without_reason`.
- **Unsafe attributes outside the arch crates**: `no_mangle`, `export_name`, `link_section`. They appear only in the arch crates and `thisos-rt`, or in their macros' expansions. Caught by `forbid(unsafe_code)`, which counts them as unsafe code, except inside other crates' macro expansions, as described above.

Formatting:

- **Comment lines over 80 columns.** A line that holds only a `//`, `///` or `//!` comment fits in 80 columns, indentation included; rustfmt doesn't wrap comments, so reflow the paragraph by hand when an edit lengthens it. Caught by the xtask check.

## Locks

Every lock in the kernel, and each user space's mappings lock in the arch crates, is a `thisos_locks::Lock`, which the kernel names `Lock<T>`. Four stay plain `spin::Mutex`es, each with its reason at the definition: talc's heap lock, which talc owns, the panic framebuffer handle and the panic sinks, which only the panic path takes, and the status framebuffer handle, taken once at boot.

- Every lock has a `Rank` from the table in `lib/locks`, and `lock()` takes it only when its rank is above every lock the thread holds. Debug and test builds panic otherwise, naming both. A new lock gets a rank between the locks taken around it, and two locks that nest need different ranks.
- Locks that a trap or interrupt handler takes (the scheduler, the log's sinks and ring, a process's end, an IRQ's line) rank above every lock taken with interrupts on, since the handler can arrive while any of those is held.
- `try_lock()` skips the rank check, since it can't wait, but its lock goes on the held list like any other.
- A thread holds at most 8 locks, and a ninth panics.
- `try_lock_unlisted()` is for the panic path and the test harness's handlers alone. It leaves the held list and the holder record alone, so a report never panics over them.
- Spinning more than 1 s panics in every build, naming the lock, the spinning CPU and thread, and the holder.

## Lints

Target crates (kernel, hal, arch, abi, `lib/*`, `user/*`) share `[workspace.lints]` in the root `Cargo.toml`.

These are denied:

- `unsafe_op_in_unsafe_fn`
- `clippy::undocumented_unsafe_blocks`
- `clippy::missing_safety_doc`
- `clippy::multiple_unsafe_ops_per_block`
- `clippy::cast_possible_truncation`, `clippy::cast_sign_loss` and `clippy::as_conversions`: use `From` and `TryFrom`
- `missing_docs` on public items
- `clippy::unwrap_used` and `clippy::expect_used`, in the kernel and arch crates only, through a `#![deny(...)]` attribute in each crate root
- `clippy::allow_attributes`, `clippy::allow_attributes_without_reason`, `clippy::mem_forget` and `clippy::disallowed_methods`, for the banned patterns above. `clippy.toml` lists the disallowed methods with what to use instead, and applies to xtask too

`clippy::pedantic` is on as a warning group. Four of its lints are allowed: `module_name_repetitions`, `must_use_candidate`, `missing_errors_doc` and `missing_panics_doc`. CI passes `-D warnings`, so pedantic warnings fail the build. Clippy also prints warnings that aren't lints, which `-D warnings` can't make errors, such as for a `clippy.toml` path that names nothing; `cargo xtask ci` reads clippy's JSON messages and fails on those too. Test code is linted too: the kernel's `cfg(test)` code, each `lib/*` crate's tests, `thisos-abi`'s and `thisos-rt`'s tests and xtask's tests. `clippy.toml` adds ThisOS to the identifiers that doc comments may write without backticks.
xtask uses clippy's defaults, plus its own `[lints.clippy]` table that denies the banned-pattern lints above except `disallowed_methods`, which `-D warnings` already makes an error there. Formatting is rustfmt's defaults. Identifiers, comments, docs and messages use American spelling, as in "color" and "initialize".

## Tests

- **Host tests.** Generic logic lives in `lib/*` crates and runs under `cargo test` on the host. `thisos-abi` checks there that its code tables map each number back to itself. `thisos-rt` runs its buffering tests there too, built without its entry point, panic handler and syscalls. So does each arch crate's `paging` module, over a buffer standing in for physical memory and a fake CPU, built without the global allocator; the aarch64 crate's test build has only `paging` and the heap, since the rest assembles only for aarch64. Both turn physical addresses into pointers as the kernel does, so their Miri runs use permissive provenance, which checks that each access lands inside some exposed allocation but not that it is the buffer. Every one of them also runs its tests under Miri, except tests that only count through a 16-bit range, which take Miri minutes; those carry `#[cfg_attr(miri, ignore = "...")]` with the reason.
- **QEMU tests.** In-kernel tests are `#[test_case]` functions using `custom_test_frameworks`. `cargo test` builds one kernel ELF per test binary. xtask is the cargo runner: it writes each ELF into an image next to it, `<elf>.img`, and boots it headless in QEMU with serial on standard output. The kernel logs `test <name>` before each test and `<n> tests passed` after the last, to serial and the screen, unless a test passes by panicking, which ends the boot before that line. It ends on a summary, then PASS or FAIL. On serial the summary is `summary:`, then a line per test saying `ok`, `FAILED` or `not run`; a panic outside any test puts `panic before the tests started` in place of the test lines, or `panic after the last test` after them. On the screen it is counts, such as `summary: 41 ok, 1 FAILED, 29 not run`, with the failed test's name and those two lines below, and PASS or FAIL four times the font's size, so a failure's report stays on the laptop's 54 rows above it. Then it exits QEMU through `isa-debug-exit` at port 0xf4: 0x10 for success, which QEMU turns into exit status 33, 0x11 for failure, status 35, and 0x12, status 37, for success with another panicking test left to boot for (see below). Only 33 and 37 are passes, and neither is 0, because `-no-reboot` turns a triple fault into status 0. The kernel writes the port only when CPUID reports a hypervisor, which QEMU does with KVM and with TCG; on the laptop, where nobody knows what 0xf4 decodes to, it halts after the summary. On aarch64 the kernel exits through semihosting's `SYS_EXIT_EXTENDED` with the same statuses, which xtask's `-semihosting-config enable=on,target=native` turns on for test runs, and only when the device tree's root is QEMU's virt machine; aarch64 has no serial port, so its test output is on the screen alone, and a failure in CI shows only as xtask's line with QEMU's exit status or the timeout; `cargo xtask test --arch aarch64` reproduces it with the screen. `thisos-kernel` is a library with a thin binary, and every kernel test lives in the library under `cfg(test)`, so there is one kernel test binary.
- **Failures.** A failing test's panic report is followed by `test <name> failed` and the summary, and the kernel exits QEMU with failure. The tests after it don't run.
- **Panicking tests.** A test that has to panic is a `#[test_case]` const of `testing::ExpectPanic`, naming part of the message it expects. A panic ends the boot, so each runs on a boot of its own. The first boot runs every other test and then the first `ExpectPanic` in the test list. While the kernel exits with 37, xtask boots it again with a copy of the ramdisk, `<elf>.ramdisk.tar`, that adds a file `panic-test` holding the next one's place among them from 0, in decimal, and that boot runs it alone, with every other test listed as not run. xtask takes the file's name and the statuses from `thisos-hal`, which the kernel uses too, and fails a test binary that still exits with 37 after 64 boots. The laptop image has no `panic-test`, so it runs the first. The panic handler counts it as passed only if the message contains that part and no timer tick arrives in the 2^27 spins after the report, which checks that the handler runs with interrupts off, and otherwise as failed. A test that returns without panicking fails. An `ExpectPanic` may also give an `after` check, which the panic handler runs once the report is out, and the test passes only if it holds. `logger::tests` has the first, which panics while it holds the logger's sinks, with a record still in the ring, and checks that the report reaches the panic sinks after that record. `panic::tests` has one that panics with interrupts on, for that tick check, and `testing::tests` has one whose `after` check holds only if no other test ran in its boot.
- **Trapping tests.** A test that has to trap is an ordinary `#[test_case]` that runs a `thisos_hal::Probe` through `testing::expect_trap(|trap| ..., probe)`, or `testing::expect_timeout(seconds, probe)` for the watchdog. The probe is code the arch crate writes in assembly: reading the guard page, pushing until the stack overflows into it, which runs with interrupts off so that no interrupt handler overflows the stack in its place, spinning, writing back a read-only byte, calling a `ret` in a no-execute page, or reading or calling a fixed user address, which SMAP and SMEP have to stop, or PAN and PXN on aarch64. The last four use targets the arch crate owns, which `Platform::probe_target` names, so kernel code can't aim a write or a call at other memory. Four more probes: one opens user access, as a user copy does, and spins, so that a test can check that the timer handler which stops it finds access blocked; one reads a kernel address the test gives, so that a test can check that an unmap drops the page from the CPU's TLB; and one, on x86_64 only, makes user code's GS base the active one, as on a SYSCALL's first instruction, and sends its own CPU an NMI, so that a test can check that the NMI's path gives that base back; and one, on x86_64 only for now, turns interrupts on and spins, so that a device interrupt a test set off with interrupts off traps inside the probe rather than before it. `Cpu::catch` saves the registers before it runs the probe. When the kernel's trap handler sees the trap the test expects, `TrapFrame::abandon` points the frame back at them, so the CPU returns into the test, which passes, and the run goes on; that works after a double fault too. Any other trap fails the test as usual. The probes are assembly because returning this way skips the frames in between without running their destructors, which Rust allows only for frames that have none.
- **User-mode tests.** A test that needs code in ring 3 with exact registers maps one of the arch crate's `thisos_hal::UserProgram`s, which `Platform::write_user_program` writes into a frame, in a new process with a stack page, and starts it with `Process::start_with`. A test that can go through `thisos-rt` runs a program from the ramdisk as the kernel runs `init`: `checks` tests the process-building, memory-copy and wait syscalls with `assert!`, whose panic exits with status 101 after logging where, and nothing but its test runs it. Other tests start `hello` or `ping` with an endpoint of their own, which closes with nothing sent, or for `ping`'s pong once its first message arrives, and check that the program panics at that wait with `PeerClosed`. Each program ends by the exit syscall or by a trap that kills its thread, and `user::tests::finish` waits for its process to have `ENDED`, checks that its threads' stacks and every frame of its space came back, and returns how it ended.
- **Hangs.** A watchdog on the LAPIC timer stops a test that runs longer than 10 s. Its report reads like a trap's: `test <name> timed out after 10 s`, the interrupted code's registers and a backtrace from its instruction, then the summary with that test FAILED. Ticks that come while interrupts are off count as one, so a test that logs a lot gets somewhat more than 10 s. xtask still kills QEMU after 60 s per boot and fails it, for a hang with interrupts off, which the watchdog can't see.
- **Several CPUs.** The tests run in the boot thread on CPU 0; threads they start may run on the others. A test of what happens across CPUs returns early through `testing::several_cpus()` when one CPU runs, and logs that it checked nothing. After each test the runner waits, with `thread::wait_for_exits`, until every CPU has freed every thread but its idle thread, its reaper and, on CPU 0, the boot thread and the logger's drainer, so the next test's counts of free frames and heap start with the other CPUs idle; a test that leaves a thread running fails there after 2 s, by name, with a line for each CPU that still has threads. CI runs the x86_64 tests on 1 and on 4 CPUs.

## Real hardware

Anything that passes in QEMU must also pass on the test laptop described in `docs/design.md`. Laptop runs happen at every milestone and after any change to arch or driver code. A milestone isn't done until it passes there. Each run's result goes in a comment on its work item's issue, or, for a change with no issue, in its commit's body: the build ID the screen shows first, PASS or FAIL with the test that failed, and anything the run showed about the hardware. That run comes before the body is written, so its build ID names the commit as it was before the amend, or ends in `-dirty`.

`cargo xtask flash` writes the image to a USB stick, erasing it. It takes `--release`, `--tests` and `--device PATH`. It runs as you, and runs `dd` and `sgdisk` through `sudo`. It:

- only considers whole disks on USB that are removable or hotplug, and never the internal disk. With one such disk it uses it; with several, `--device` picks one.
- refuses a disk with no `/dev/disk/by-id` link, and names the disk by that link in every command after choosing it. A stick swapped while flash waits for an answer or a password takes its link with it, and `dd` runs with `conv=nocreat`, so it fails instead of writing the image to a new file at the link's path, and no other disk is written. Disks with the same model and serial share one link name, which udev points at only one of them, so flash resolves the link and refuses unless it points to the chosen disk, once when choosing it and again just before `dd`.
- shows the stick's path, by-id link, model, serial and size, and the build ID the stick holds. It reads `thisos-build.txt` from the stick's FAT partition, mounting it with `udisksctl` if it isn't mounted. Then it always asks before writing: external USB disks report hotplug too, so the question is what tells the stick from a backup drive left plugged in.
- refuses a stick smaller than the image, and unmounts the stick's partitions first.
- writes with `dd`, drops the stick's cached pages with `blockdev --flushbufs` so that the read comes from the stick, then reads the image back and compares it byte for byte.
- moves the backup GPT to the end of the stick with `sgdisk -e`, checks the table with `sgdisk -v`, and powers the stick off.

`sgdisk -e` is needed because the image is only a few MiB, so after `dd` its backup GPT sits near the start of the stick. The laptop's firmware doesn't list a stick in that state, and Linux warns about it.

Boot the stick from the laptop's F12 menu, with Secure Boot off.

A panic's backtrace lists link addresses. To name them, run `addr2line` on the kernel ELF that went into the image, with the profile it was built in:

```
addr2line -f -C -e target/x86_64-unknown-none/debug/thisos-kernel 0x28af3 0x2bc5b
```

For aarch64 the ELF is `target/aarch64-unknown-none-softfloat/debug/thisos-kernel`.

`llvm-addr2line` takes the same arguments.

`cargo xtask build --tests` writes the kernel library's test binary, which holds every kernel test, into `target/thisos-tests.img`, and `cargo xtask flash --tests` writes that to the stick, so a full laptop run is one flash and one boot. xtask builds it with `cargo test --no-run --lib` and finds it in cargo's JSON messages. The image ends on the summary screen described under Tests, with the panic report above it when a test fails, then halts.

## CI

On each push of a branch, GitHub Actions runs those of these checks that the branch's changes since it forked from `main` need (see xtask):

- the banned-pattern scan
- rustfmt
- clippy with `-D warnings`, failing on any warning that isn't a lint too
- host tests
- Miri
- the x86_64 and aarch64 QEMU tests, under TCG
- `cargo deny`
- an image build

A push to `main` runs nothing, since `main` only takes fast-forwards to tips that passed on their branch.

`.github/workflows/ci.yml` has one job on `ubuntu-26.04` that runs `cargo xtask ci`, so CI and a local run do the same checks. It runs all of them, `cargo xtask ci --full`, on `main` every Monday and Thursday at 06:00 UTC, and on `main` or the branch `--ref` names when started by hand with `gh workflow run ci.yml`. Those runs catch what changes without a commit: advisories that `cargo deny` reports, and the runner image. It checks out all of history, since the scope needs `origin/main`. It installs the toolchain from `rust-toolchain.toml` with the runner's rustup, `cargo-deny` 0.20.2 as a prebuilt binary through `taiki-e/install-action`, and QEMU from Ubuntu's `qemu-system-x86` and `qemu-system-arm` packages, which the runner image lacks; the second has `qemu-system-aarch64`. Every action is pinned to a full commit SHA, with its tag in a comment. The workflow only reads the repository, and a new push cancels a run still going on the same ref.

CI caches the cargo registry and both target directories, keyed on `rust-toolchain.toml` and both `Cargo.lock` files. The cache holds `target/ovmf/` too: fetching OVMF from GitHub can take minutes, and the cache means CI pays that only when the pinned release changes. The `cargo xtask ci` step times out after 15 minutes on an exact cache hit and 45 otherwise, and the job after 60, which also bounds the network steps before it.

## Dependencies

Dependencies come from crates.io. Each new dependency is reviewed when it is added, and adding one is a decision. Version requirements are caret ranges such as `"0.11"`. `Cargo.lock` is committed, and pins the exact versions. A `cargo update` is a change reviewed like any other. `cargo deny` checks advisories, licenses and sources against `deny.toml`, which both workspaces share. It allows exactly the licenses the dependencies use today, so a dependency with a new license fails until the license is added there, as part of that dependency's review. Unmaintained crates fail like other advisories; an ignored advisory is listed in `deny.toml` with its reason. Crates come from crates.io only, and duplicate versions are a warning. Nothing is vendored.
