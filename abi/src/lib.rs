//! What ThisOS's kernel and user code agree on: syscall numbers, errors,
//! rights and signals. How they pass through the registers is ADR 0007's
//! on x86_64 and ADR 0010's on aarch64.

#![no_std]
#![forbid(unsafe_code)]

use core::ops::BitOr;

/// The most bytes one [`Syscall::Write`] takes.
pub const MAX_WRITE: usize = 1024;

/// The most bytes a channel message holds.
pub const MAX_MESSAGE_BYTES: usize = 64 << 10;

/// The most handles a channel message holds.
pub const MAX_MESSAGE_HANDLES: usize = 64;

/// The most messages a channel queues toward one endpoint.
pub const MAX_QUEUED: usize = 64;

/// The most items one [`Syscall::Wait`] takes.
pub const MAX_WAIT_ITEMS: usize = 64;

/// The bytes of one [`Syscall::Wait`] item: three little-endian `u32`s,
/// the handle, the wanted [`Signals`] and the observed ones.
pub const WAIT_ITEM_SIZE: usize = 12;

/// The end of the addresses user code may map, where a loader puts a new
/// program's stack: below the last page of x86_64's lower half, since
/// SYSRET can't return past it (ADR 0007). aarch64's user space ends there
/// too.
pub const USER_SPACE_END: u64 = 0x7fff_ffff_f000;

/// Declares a fieldless enum whose variants each have a number, a const
/// fn `$to` that gives a variant's number, and a const fn `$from` that
/// gives the variant with a number, or `None`. Both come from the one list,
/// so they can't disagree; a number given twice is an unreachable pattern.
macro_rules! numbered {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $($(#[$variant_meta:meta])* $variant:ident = $number:literal,)*
        }

        $(#[$to_meta:meta])*
        pub const fn $to:ident;
        $(#[$from_meta:meta])*
        $from_vis:vis const fn $from:ident;
    ) => {
        $(#[$meta])*
        pub enum $name {
            $($(#[$variant_meta])* $variant,)*
        }

        impl $name {
            $(#[$to_meta])*
            pub const fn $to(self) -> u64 {
                match self {
                    $($name::$variant => $number,)*
                }
            }

            $(#[$from_meta])*
            $from_vis const fn $from(number: u64) -> Option<$name> {
                match number {
                    $($number => Some($name::$variant),)*
                    _ => None,
                }
            }
        }
    };
}

numbered! {
    /// A syscall, by its number in RAX on x86_64 and x8 on aarch64.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Syscall {
        /// Ends the calling process, with its first argument as the process's
        /// exit status. It never returns.
        Exit = 0,
        /// Logs the UTF-8 text at its first argument, as long as its second,
        /// at most [`MAX_WRITE`] bytes, in the kernel's log, one record per
        /// line. A newline at its end is dropped, and other control characters
        /// show as escapes such as `\u{1b}`. A zero-length write reads nothing,
        /// checks no address and logs one empty line. It waits while the log
        /// has no room for all its lines. Its value is the length. It fails,
        /// writing nothing, with [`Error::TooLong`], [`Error::BadAddress`] or
        /// [`Error::NotUtf8`], or with [`Error::NoMemory`] when the kernel has
        /// no room to note that it waits.
        Write = 1,
        /// Closes the handle in its first argument. Fails with
        /// [`Error::BadHandle`].
        Close = 2,
        /// Makes a new handle to the object of the handle in its first
        /// argument, with the [`Rights`] in its second, which must be ones the
        /// handle has. Its value is the new handle. Fails with
        /// [`Error::BadHandle`], with [`Error::AccessDenied`] if the handle
        /// lacks [`Rights::DUPLICATE`], with [`Error::BadRights`],
        /// [`Error::NoHandles`] or [`Error::NoMemory`].
        Duplicate = 3,
        /// Leaves the handle in its first argument with only the [`Rights`] in
        /// its second, which must be ones it has. Fails with
        /// [`Error::BadHandle`] or [`Error::BadRights`], and then changes
        /// nothing.
        Restrict = 4,
        /// Makes a memory object of as many zeroed bytes as its first
        /// argument, a multiple of 4096. Its value is a handle to it with
        /// [`Rights::ALL`]. Fails with [`Error::OutOfRange`] for a size that
        /// is 0 or not a multiple, with [`Error::NoMemory`], or with
        /// [`Error::NoHandles`].
        MemoryCreate = 5,
        /// Maps the memory object of the handle in its first argument into the
        /// calling process: as many bytes as its third argument, from the
        /// object's byte offset in its second, at the address in its fourth,
        /// with the [`Rights`] in its fifth: [`Rights::READ`], with
        /// [`Rights::WRITE`] or [`Rights::EXECUTE`] or neither. The handle
        /// must have those rights. The length and offset are multiples of
        /// 4096, and so is the address. The mapping holds the object until it
        /// is unmapped, closing the handle or not. No object is mapped writable
        /// and executable at once, nor executable while a
        /// [`Syscall::MemoryWrite`] into it runs. Fails with
        /// [`Error::BadHandle`],
        /// [`Error::WrongType`], [`Error::BadRights`],
        /// [`Error::AccessDenied`], with [`Error::BadAddress`] for an offset or
        /// address not a multiple of 4096 or a range outside user space, with
        /// [`Error::OutOfRange`] for a length that is 0 or not a multiple, or a
        /// range past the object's end, with [`Error::AddressInUse`],
        /// [`Error::Conflict`] or [`Error::NoMemory`], and then maps nothing.
        Map = 6,
        /// Unmaps the mapping that starts at the address in its first
        /// argument, all of it. Fails with [`Error::BadAddress`] if no mapping
        /// starts there.
        Unmap = 7,
        /// Makes a channel: two endpoints, each with [`Rights::READ`],
        /// [`Rights::WRITE`] and [`Rights::TRANSFER`], where what is sent on
        /// one is received on the other. Its value holds one endpoint's handle
        /// in its low 32 bits and the other's in its high 32. Fails with
        /// [`Error::NoMemory`] or [`Error::NoHandles`].
        ChannelCreate = 8,
        /// Sends a message on the channel endpoint of the handle in its first
        /// argument, which needs [`Rights::WRITE`]: as many bytes as its third
        /// argument, at most [`MAX_MESSAGE_BYTES`], from the address in its
        /// second, and as many handles as its fifth, at most
        /// [`MAX_MESSAGE_HANDLES`], from the array of `u32`s at its fourth.
        /// Each handle needs [`Rights::TRANSFER`] and moves out of the
        /// caller's table, keeping its rights. Fails with
        /// [`Error::BadHandle`], also for a handle named twice,
        /// [`Error::WrongType`], [`Error::AccessDenied`], [`Error::TooLong`],
        /// [`Error::BadAddress`], with [`Error::Cycle`] if the message carries
        /// either endpoint of the channel or an endpoint at which a message
        /// carrying an endpoint waits, with [`Error::PeerClosed`], with
        /// [`Error::ShouldWait`] if [`MAX_QUEUED`] messages wait at the other
        /// endpoint already, or with [`Error::NoMemory`], and then sends
        /// nothing and moves no handle.
        Send = 9,
        /// Receives the oldest message waiting at the channel endpoint of the
        /// handle in its first argument, which needs [`Rights::READ`]: writes
        /// its bytes at the address in its second argument, which has room for
        /// as many as its third, and its handles, as `u32`s, at the address in
        /// its fourth, which has room for as many as its fifth. Its value holds
        /// the number of bytes in its low 32 bits and the number of handles in
        /// its high 32. Fails with [`Error::BadHandle`], [`Error::WrongType`],
        /// [`Error::AccessDenied`], with [`Error::ShouldWait`] if no message
        /// waits, with [`Error::PeerClosed`] if none waits and the other
        /// endpoint is closed, with [`Error::BufferTooSmall`], whose value
        /// holds the message's byte and handle counts as a success's does,
        /// [`Error::BadAddress`], [`Error::NoHandles`] or [`Error::NoMemory`],
        /// and then leaves the message waiting. Every other failure's value is
        /// 0.
        Receive = 10,
        /// Waits until an object of one of the items at the address in its
        /// first argument, as many as its second, at most [`MAX_WAIT_ITEMS`],
        /// has one of the item's wanted [`Signals`], or until as many
        /// nanoseconds as its third have passed, rounded up to the scheduler's
        /// ticks: 0 only checks, and `u64::MAX` waits for good. Each item is
        /// [`WAIT_ITEM_SIZE`] bytes: a handle, which needs [`Rights::READ`],
        /// the signals it waits for, and a field the call writes the object's
        /// signals into when it succeeds, for every item. Its value is the
        /// number of items with a wanted signal. A handle may be in more than
        /// one item. With no items it waits out the time, which can't be for
        /// good. Fails with [`Error::TooLong`], with [`Error::BadAddress`]
        /// before it waits for items it can't read and write,
        /// [`Error::BadHandle`], [`Error::WrongType`] for an object that has
        /// no signals, [`Error::AccessDenied`], with [`Error::BadSignals`] for
        /// an item that wants no signal, or one its object doesn't have
        /// ([`Signals::ENDPOINT`], [`Signals::PROCESS`],
        /// [`Signals::INTERRUPT`]), or for no items and a timeout of
        /// `u64::MAX`, [`Error::NoMemory`], or with [`Error::TimedOut`] once
        /// the time has passed with no wanted signal.
        Wait = 11,
        /// Makes a process with an empty address space and no thread. Its
        /// value is a handle to it with [`Rights::READ`], [`Rights::WRITE`],
        /// [`Rights::DUPLICATE`] and [`Rights::TRANSFER`]. Fails with
        /// [`Error::NoMemory`] or [`Error::NoHandles`].
        ProcessCreate = 12,
        /// Maps a memory object into the space of the process of the handle in
        /// its first argument, which needs [`Rights::WRITE`], before that
        /// process starts: the rest of its arguments are [`Syscall::Map`]'s,
        /// the memory object's handle, offset, length, address and rights.
        /// Fails as map does, and with [`Error::Started`] once the process has
        /// started.
        MapInto = 13,
        /// Starts the process of the handle in its first argument, which needs
        /// [`Rights::WRITE`], with one thread at the address in its second
        /// argument and the stack pointer in its third, both in its user
        /// space; the stack pointer may be at its end. The handle in its fourth
        /// argument, which needs [`Rights::TRANSFER`], moves into the new
        /// process's table with its rights, and the thread gets that handle in
        /// its first argument register. The thread runs for life on the CPU
        /// whose index is in its fifth argument, or, for `u64::MAX`, on the
        /// CPU with the fewest threads. Fails with [`Error::BadHandle`],
        /// [`Error::WrongType`] if the first isn't a process,
        /// [`Error::AccessDenied`], [`Error::BadAddress`],
        /// [`Error::OutOfRange`] for an index of a CPU that isn't running,
        /// [`Error::Started`] if the process has started already,
        /// [`Error::NoHandles`] or [`Error::NoMemory`], and then starts
        /// nothing and moves no handle.
        ProcessStart = 14,
        /// The exit status of the process of the handle in its first argument,
        /// which needs [`Rights::READ`], once it has [`Signals::ENDED`]. Fails
        /// with [`Error::BadHandle`], [`Error::WrongType`],
        /// [`Error::AccessDenied`], with [`Error::ShouldWait`] if it hasn't
        /// ended, or with [`Error::Killed`] if a trap ended it.
        ProcessEnd = 15,
        /// Copies as many bytes as its fourth argument from the memory object
        /// of the handle in its first argument, which needs [`Rights::READ`],
        /// from the byte offset in its second, to the address in its third.
        /// Offset and length may be any bytes in the object. Fails with
        /// [`Error::BadHandle`], [`Error::WrongType`], which a framebuffer
        /// object gives too, [`Error::AccessDenied`],
        /// with [`Error::OutOfRange`] for a range past the object's end, or
        /// with [`Error::BadAddress`], having written the pages before the bad
        /// one.
        MemoryRead = 16,
        /// Copies as many bytes as its fourth argument from the address in its
        /// third into the memory object of the handle in its first argument,
        /// which needs [`Rights::WRITE`], from the byte offset in its second.
        /// Offset and length may be any bytes in the object. Fails with
        /// [`Error::BadHandle`], [`Error::WrongType`], which a framebuffer
        /// object gives too, [`Error::AccessDenied`],
        /// with [`Error::OutOfRange`] for a range past the object's end, with
        /// [`Error::Conflict`] while the object is mapped executable anywhere,
        /// so that writing can't get around W^X, or with
        /// [`Error::BadAddress`], having written the object's bytes before the
        /// bad page.
        MemoryWrite = 17,
        /// Makes a port range: as many I/O ports as its third argument from
        /// the port in its second, cut from the root resource of the handle in
        /// its first argument, which needs [`Rights::WRITE`], with the
        /// [`Rights`] in its fourth, which must be ones that handle has. Its
        /// value is a handle to the range. No other cut overlaps the range
        /// while a handle names it. Fails with [`Error::BadHandle`],
        /// [`Error::WrongType`], [`Error::BadRights`], with
        /// [`Error::AccessDenied`] if the handle lacks [`Rights::WRITE`] or
        /// for a range holding a port the root resource never grants, with
        /// [`Error::OutOfRange`] for a count of 0 or a range past port
        /// 0xffff, with [`Error::Conflict`] for one that
        /// overlaps a range still named, [`Error::NoHandles`] or
        /// [`Error::NoMemory`].
        PortRangeCreate = 18,
        /// Reads as many bytes as its first argument, 1, 2 or 4, from the port
        /// at the offset in its third argument in the port range of the handle
        /// in its second, which needs [`Rights::READ`]. Offset 0 is the
        /// range's first port. Its value is what it read. Fails with
        /// [`Error::BadHandle`], [`Error::WrongType`], [`Error::AccessDenied`],
        /// or with [`Error::OutOfRange`] for another width or an access past
        /// the range's end.
        PortRead = 19,
        /// Writes the value in its fourth argument, as many bytes as its first,
        /// 1, 2 or 4, to the port at the offset in its third argument in the
        /// port range of the handle in its second, which needs
        /// [`Rights::WRITE`]. Offset 0 is the range's first port. Fails with
        /// [`Error::BadHandle`], [`Error::WrongType`], [`Error::AccessDenied`],
        /// or with [`Error::OutOfRange`] for another width, a value that
        /// doesn't fit it, or an access past the range's end, and then writes
        /// nothing.
        PortWrite = 20,
        /// Makes an interrupt object for the ISA IRQ in its second argument,
        /// cut from the root resource of the handle in its first argument,
        /// which needs [`Rights::WRITE`], with the [`Rights`] in its third,
        /// which must be ones that handle has. Its value is a handle to the
        /// object. While a handle names it, the IRQ's line is open and no
        /// other object has it, and each time the line signals, the object
        /// gets [`Signals::TRIGGERED`] until [`Syscall::InterruptAck`]. Fails
        /// with [`Error::BadHandle`], [`Error::WrongType`],
        /// [`Error::BadRights`], with [`Error::AccessDenied`] if the handle
        /// lacks [`Rights::WRITE`] or for an IRQ the root resource never
        /// grants, with [`Error::OutOfRange`] for an IRQ above 15 or one with
        /// no line on this machine, with [`Error::Conflict`] for an IRQ
        /// another object still has, [`Error::NoHandles`] or
        /// [`Error::NoMemory`].
        InterruptCreate = 21,
        /// Acknowledges the interrupt of the interrupt object of the handle
        /// in its first argument, which needs [`Rights::WRITE`]: clears
        /// [`Signals::TRIGGERED`] and unmasks the line, which a
        /// level-triggered line's interrupt masked. If the line signalled
        /// again while the signal was set, the signal stays, and the next
        /// acknowledgement clears it. Without the signal it does nothing.
        /// Fails with [`Error::BadHandle`], [`Error::WrongType`] or
        /// [`Error::AccessDenied`].
        InterruptAck = 22,
        /// Makes a memory object of the framebuffer's pages below the
        /// kernel's log, cut from the root resource of the handle in its first
        /// argument, which needs [`Rights::WRITE`], with the [`Rights`] in its
        /// second, which must be ones that handle has. Its value is a handle to
        /// the object, which maps as any memory object does. The log keeps to
        /// the rows above while a handle or mapping holds the object, and
        /// takes the whole screen back after. Fails with
        /// [`Error::BadHandle`], [`Error::WrongType`], [`Error::BadRights`],
        /// with [`Error::AccessDenied`] if the handle lacks
        /// [`Rights::WRITE`] or there is no framebuffer that the root resource
        /// grants, with [`Error::Conflict`] while another object holds the
        /// framebuffer, [`Error::NoHandles`] or [`Error::NoMemory`].
        FramebufferCreate = 23,
        /// Writes the [`FramebufferInfo`] of the framebuffer object of the
        /// handle in its first argument, which needs [`Rights::READ`], to the
        /// address in its second, as [`FramebufferInfo::to_bytes`] lays it out.
        /// Fails with [`Error::BadHandle`], with [`Error::WrongType`] for any
        /// other object, memory objects of RAM included,
        /// [`Error::AccessDenied`] or [`Error::BadAddress`].
        FramebufferInfo = 24,
    }

    /// The syscall's number.
    pub const fn number;
    /// The syscall with `number`, or `None` if none has it.
    const fn from_number;
}

impl TryFrom<u64> for Syscall {
    type Error = Error;

    fn try_from(number: u64) -> Result<Syscall, Error> {
        Syscall::from_number(number).ok_or(Error::UnknownSyscall)
    }
}

numbered! {
    /// Why a syscall failed, by its code in RAX on x86_64 and x0 on
    /// aarch64. A syscall that succeeds returns 0 there.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Error {
        /// No syscall has the number given.
        UnknownSyscall = 1,
        /// A buffer isn't all in pages mapped for user code.
        BadAddress = 2,
        /// Text isn't UTF-8.
        NotUtf8 = 3,
        /// A buffer is longer than the syscall takes, or a message has more
        /// handles than one holds.
        TooLong = 4,
        /// A handle doesn't name an object in the calling process's table:
        /// it was never made, or was closed.
        BadHandle = 5,
        /// The calling process's handle table is full.
        NoHandles = 6,
        /// Rights aren't a subset of the handle's, or have bits that no right
        /// has.
        BadRights = 7,
        /// A handle lacks a right the syscall needs, or a resource asked for
        /// is one the root resource never grants.
        AccessDenied = 8,
        /// No free memory is left for the request.
        NoMemory = 9,
        /// An address range overlaps a mapping.
        AddressInUse = 10,
        /// A size or length is 0 or not a multiple of 4096, a range runs
        /// past the end of its object, or an IRQ has no line.
        OutOfRange = 11,
        /// The object's other mappings forbid this one, since no object is
        /// mapped writable and executable at once, or another object holds a
        /// port, an IRQ or the framebuffer, asked for.
        Conflict = 12,
        /// A handle names an object of another type than the syscall takes.
        WrongType = 13,
        /// The call would have to wait: a channel is full, or has no message.
        ShouldWait = 14,
        /// The other endpoint of a channel is closed.
        PeerClosed = 15,
        /// A buffer is too small for what the syscall would write there.
        BufferTooSmall = 16,
        /// A message carries an endpoint of the channel it is sent on, or
        /// one at which a message carrying an endpoint waits; either could
        /// queue endpoints in a cycle that nothing frees. The second refuses
        /// sends that couldn't close one too, so receive what waits at an
        /// endpoint before passing it on.
        Cycle = 17,
        /// A wait's time passed with no wanted signal.
        TimedOut = 18,
        /// Wanted signals are none, or have a bit that no signal has, or one
        /// the object never has, or a wait for good has no items.
        BadSignals = 19,
        /// The process has started, and the call works only before that.
        Started = 20,
        /// The process was ended by a trap its code raised, so it has no exit
        /// status.
        Killed = 21,
    }

    /// The error's code.
    pub const fn code;
    /// The error with `code`, or `None` if no error has it.
    pub const fn from_code;
}
/// The byte order of a framebuffer pixel, whose fourth byte is unused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// Red, green, blue.
    Rgb,
    /// Blue, green, red.
    Bgr,
}

/// What a framebuffer object holds: rows of 4-byte pixels, from the first
/// whole one in the object on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FramebufferInfo {
    /// Visible pixels per row.
    pub width: u32,
    /// Rows.
    pub height: u32,
    /// Pixels from the start of one row to the start of the next.
    pub stride: u32,
    /// Where the first row starts in the object, in bytes.
    pub offset: u32,
    /// The object's size in bytes.
    pub len: u32,
    /// The order of the color bytes in each pixel.
    pub format: PixelFormat,
}

impl FramebufferInfo {
    /// The bytes [`Syscall::FramebufferInfo`] writes: the fields in order,
    /// each a little-endian `u32`, with 0 for [`PixelFormat::Rgb`] and 1 for
    /// [`PixelFormat::Bgr`].
    pub fn to_bytes(self) -> [u8; 24] {
        let format = match self.format {
            PixelFormat::Rgb => 0,
            PixelFormat::Bgr => 1,
        };
        let words = [
            self.width,
            self.height,
            self.stride,
            self.offset,
            self.len,
            format,
        ];
        let mut bytes = [0; 24];
        for (to, word) in bytes.as_chunks_mut().0.iter_mut().zip(words) {
            *to = word.to_le_bytes();
        }
        bytes
    }

    /// The info whose [`FramebufferInfo::to_bytes`] is `bytes`, or `None`
    /// if no format has the number they give.
    pub fn from_bytes(bytes: &[u8; 24]) -> Option<FramebufferInfo> {
        let mut words = [0; 6];
        for (word, from) in words.iter_mut().zip(bytes.as_chunks().0) {
            *word = u32::from_le_bytes(*from);
        }
        let [width, height, stride, offset, len, format] = words;
        let format = match format {
            0 => PixelFormat::Rgb,
            1 => PixelFormat::Bgr,
            _ => return None,
        };
        Some(FramebufferInfo {
            width,
            height,
            stride,
            offset,
            len,
            format,
        })
    }
}

/// What a handle lets its process do with its object. Rights can be
/// removed from a handle and never added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rights(u32);

impl Rights {
    /// No rights.
    pub const NONE: Rights = Rights(0);
    /// Reading the object's state.
    pub const READ: Rights = Rights(1 << 0);
    /// Changing the object's state.
    pub const WRITE: Rights = Rights(1 << 1);
    /// Mapping a memory object executable.
    pub const EXECUTE: Rights = Rights(1 << 2);
    /// Making another handle to the object.
    pub const DUPLICATE: Rights = Rights(1 << 3);
    /// Sending the handle over a channel.
    pub const TRANSFER: Rights = Rights(1 << 4);
    /// Every right.
    pub const ALL: Rights = Rights((1 << 5) - 1);

    /// The rights with these bits, or `None` if a bit has no right.
    pub const fn from_bits(bits: u32) -> Option<Rights> {
        if bits & !Rights::ALL.0 == 0 {
            Some(Rights(bits))
        } else {
            None
        }
    }

    /// The rights' bits.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// These rights and `other`'s, for constants, where `|` can't run.
    #[must_use]
    pub const fn union(self, other: Rights) -> Rights {
        Rights(self.0 | other.0)
    }

    /// Whether these rights include every one of `other`.
    pub const fn contains(self, other: Rights) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for Rights {
    type Output = Rights;

    fn bitor(self, other: Rights) -> Rights {
        self.union(other)
    }
}

/// What [`Syscall::Wait`] waits for: states of an object that can come and
/// go. Channel endpoints, processes and interrupt objects have signals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Signals(u32);

impl Signals {
    /// No signals.
    pub const NONE: Signals = Signals(0);
    /// A message waits at the endpoint.
    pub const READABLE: Signals = Signals(1 << 0);
    /// The other endpoint is open and has room for a message.
    pub const WRITABLE: Signals = Signals(1 << 1);
    /// The other endpoint is closed.
    pub const PEER_CLOSED: Signals = Signals(1 << 2);
    /// The process has ended, and its handles are closed and its memory
    /// freed. It stays set.
    pub const ENDED: Signals = Signals(1 << 3);
    /// The interrupt object's line signalled, and the interrupt hasn't
    /// been acknowledged.
    pub const TRIGGERED: Signals = Signals(1 << 4);
    /// Every signal.
    pub const ALL: Signals = Signals((1 << 5) - 1);
    /// The signals a channel endpoint has.
    pub const ENDPOINT: Signals = Signals::READABLE
        .union(Signals::WRITABLE)
        .union(Signals::PEER_CLOSED);
    /// The signals a process has.
    pub const PROCESS: Signals = Signals::ENDED;
    /// The signals an interrupt object has.
    pub const INTERRUPT: Signals = Signals::TRIGGERED;

    /// The signals with these bits, or `None` if a bit has no signal.
    pub const fn from_bits(bits: u32) -> Option<Signals> {
        if bits & !Signals::ALL.0 == 0 {
            Some(Signals(bits))
        } else {
            None
        }
    }

    /// The signals' bits.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// These signals and `other`'s, for constants, where `|` can't run.
    #[must_use]
    pub const fn union(self, other: Signals) -> Signals {
        Signals(self.0 | other.0)
    }

    /// Whether these signals include every one of `other`.
    pub const fn contains(self, other: Signals) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether these signals and `other` share one.
    pub const fn intersects(self, other: Signals) -> bool {
        self.0 & other.0 != 0
    }
}

impl BitOr for Signals {
    type Output = Signals;

    fn bitor(self, other: Signals) -> Signals {
        self.union(other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // numbered! writes both directions from one list, but a hand edit to
    // either would still compile.
    #[test]
    fn every_syscall_number_maps_back_to_itself() {
        for number in 0..=255 {
            if let Ok(syscall) = Syscall::try_from(number) {
                assert_eq!(syscall.number(), number, "{syscall:?}");
            }
        }
    }

    #[test]
    fn framebuffer_info_survives_its_bytes() {
        let mut info = FramebufferInfo {
            width: 1,
            height: 2,
            stride: 3,
            offset: 4,
            len: 0x0102_0304,
            format: PixelFormat::Bgr,
        };
        let mut bytes = info.to_bytes();
        assert_eq!(bytes[..8], [1, 0, 0, 0, 2, 0, 0, 0]);
        assert_eq!(bytes[16..], [4, 3, 2, 1, 1, 0, 0, 0]);
        assert_eq!(FramebufferInfo::from_bytes(&bytes), Some(info));
        info.format = PixelFormat::Rgb;
        assert_eq!(FramebufferInfo::from_bytes(&info.to_bytes()), Some(info));
        bytes[20] = 2;
        assert_eq!(FramebufferInfo::from_bytes(&bytes), None);
    }

    #[test]
    fn every_error_code_maps_back_to_itself_and_none_is_0() {
        assert_eq!(Error::from_code(0), None);
        for code in 1..=255 {
            if let Some(error) = Error::from_code(code) {
                assert_eq!(error.code(), code, "{error:?}");
            }
        }
    }
}
