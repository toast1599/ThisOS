# 0015. A program starts with one message of arguments and handles

- **Status:** Accepted
- **Date:** 2026-12-10

## Context

A process starts with one handle ([0009](0009-process-building.md)), by convention a channel endpoint over which its creator sends the rest. Until now each program read its own message layout from that channel: `init` the kernel's CPU count and three handles, `hello` its line, `ping` one byte and an endpoint. The shell needs to run any program with arguments, and init needs to start drivers with the device handles it cuts for them ([0013](0013-device-resources.md), [0014](0014-interrupt-objects.md)). The choices were these:

- What the message holds, and who reads it.
- Whether handles are found by position or by a tag.
- Whether the start channel stays open after the message.
- Whether a driver gets its device handles or the root to cut them from.

## Decision

- **One start message, read by `thisos-rt`.** The start handle is a channel endpoint with one message queued on it. Its bytes are the arguments, UTF-8, each followed by a NUL; the first is the program's name. rt receives it before `main`, closes the endpoint, and hands `main` a `Start` with `args: Vec<String>` and `handles: Vec<Handle<Unknown>>`.
- **The creator queues the message before `process_start`** and then closes its end. rt receives once and doesn't wait: no message, no arguments, or bytes that aren't UTF-8 or that don't end in a NUL make it panic before `main`, which exits with status 101.
- **Handles are positional.** Each program documents the order of its handles. A terminal client's are the terminal channel, then its own process handle; the drivers' and the console server's are their own. Any later talk goes over a channel in that list, not over the start channel.
- **The starter cuts device handles.** `init` cuts a driver's port ranges and interrupt objects and passes them; no driver holds the root resource.
- **The kernel starts `init` the same way.** Its arguments are `init` and the number of CPUs running in decimal, and its handles are its process, the ramdisk and the root resource.
- **The loader builds the message.** `thisos-loader`'s `load` makes the process unstarted, so the caller can duplicate its handle into the list, and `Loaded::start` takes the arguments and handles, queues the message and starts the thread. It encodes the arguments with `thisos_rt::encode_args`, so an empty list or an argument holding a NUL fails there.

## Consequences

- Arguments and handles together fit one message: 64 KiB and 64 handles. A start past either fails with `Error::TooLong`.
- A program that gets the wrong handle in a position finds out at its first use, as `Error::WrongType`.
- Every start costs a channel, one send and one receive beyond `process_start`.
- No syscall changes: the format is a convention between creators and rt, so code that doesn't link rt, such as the kernel's tests' `UserProgram`s, still gets the bare handle.
