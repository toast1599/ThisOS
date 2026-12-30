# 0016. The framebuffer below the kernel's log is a memory object cut from the root resource

- **Status:** Accepted
- **Date:** 2026-12-31

## Context

Milestone 5's console server draws the shell on the framebuffer, below the kernel's log, and services hold no unsafe code. By [0008](0008-memory-objects.md) every user page belongs to a memory object, whose pages are frames from the frame allocator, zeroed when it is made and freed when it goes. The framebuffer's pages are device memory that the allocator never had, and the kernel draws on them too. The choices were these:

- Whether the framebuffer is a kind of object of its own, or a memory object with other pages behind it.
- How the kernel, which has no unsafe code, names those pages without being able to name any other physical address.
- Who draws where, when the kernel's log gives rows up, and what happens to them when their holder dies.
- How the holder learns the screen's layout.
- What the kernel's own copies do on such an object.

## Decision

- **A memory object with a second backing.** `framebuffer_create(root, rights)` cuts it from the root resource, with the rules for the root handle and `rights` that [0013](0013-device-resources.md) gives port ranges. `map`, `map_into`, `unmap`, duplication and transfer work on it as on any memory object. It is never freed to the allocator, and since the root handle has no execute right, no handle to it can map it executable.
- **The architecture makes the pages.** The HAL's `FramebufferPages` is an opaque type that only `Platform::framebuffer_pages` returns, for whole pages inside the framebuffer. A `Frame` still means RAM from the allocator. The architecture maps the pages with the memory type of the kernel's own mapping, so no two mappings of them disagree.
- **The log gives up the rows when the object is cut.** Until then it uses the whole screen. A cut leaves it 10 rows, holding its newest lines, below the build line and the status cells, and clears the rest to black before the handle exists.
- **A page both would share stays the kernel's.** The object starts at the first page boundary at or after the log's last line of pixels, so user code can't touch the kernel's rows. Its first whole line of pixels may start later in the page.
- **One holder at a time.** A second cut fails with `Error::Conflict`. When the object's last handle and mapping are gone, the log takes the rows back and the framebuffer can be cut again, so a console server that dies leaves a readable log and can be restarted.
- **`framebuffer_info(h, buf)` describes it**: width, height, stride, the first line's offset, the object's length and the pixel format. Whoever is sent the handle can ask.
- **The kernel doesn't copy through it.** `memory_read` and `memory_write` fail with `Error::WrongType`, and a syscall buffer in a mapping of it fails with `Error::BadAddress`: the kernel's mapping of physical memory may leave the framebuffer out.
- **A panic takes the whole screen**, whoever holds it, once it has stopped the other CPUs.
- **aarch64 grants none yet.** A cut fails there with `Error::AccessDenied`, as it does on a machine with no framebuffer or too few rows.

## Consequences

- A few lines of pixels between the log and the object, less than a page and a line, and any after the framebuffer's last whole page stay black.
- The holder's pixels aren't kept anywhere, so whatever is on its part of the screen is lost when the log takes it back.
- A CPU that doesn't stop for a panic can still draw over the report.
- MMIO ranges, from milestone 6, need a record of their own; `Pages` in the HAL is where another kind of page would go.
- design.md's Memory objects section has the syscalls and their errors.
