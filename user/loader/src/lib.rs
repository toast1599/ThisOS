//! The first loader (ADR 0004): starts programs from the ramdisk, a ustar
//! archive in a memory object, in processes of their own, each with a start
//! message (ADR 0015). Each segment and the stack are a memory object,
//! written through the memory-write syscall before they are mapped, so no
//! object is ever writable and executable.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt;

use thisos_elf::Elf;
use thisos_rt::{Channel, EncodeError, Handle, Memory, Process, Rights, USER_SPACE_END, Unknown};
use thisos_ustar::{BLOCK, Header};

/// The size of a program's stack, which ends where user space does.
const STACK_SIZE: usize = 64 << 10;

/// Why a program didn't start.
pub enum Error {
    /// The ramdisk isn't an archive the loader reads.
    Ramdisk(thisos_ustar::Error),
    /// The ramdisk has no file of that name.
    Missing,
    /// The file isn't an executable the loader loads.
    Elf(thisos_elf::Error),
    /// An argument holds a NUL, which ends each argument in the start
    /// message.
    Nul,
    /// There are no arguments, so no program name.
    NoName,
    /// A syscall failed.
    Syscall(thisos_rt::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Ramdisk(e) => write!(f, "the ramdisk isn't an archive the loader reads: {e:?}"),
            Error::Missing => write!(f, "the ramdisk has no such file"),
            Error::Elf(e) => write!(f, "not an executable the loader loads: {e:?}"),
            Error::Nul => write!(f, "an argument holds a NUL"),
            Error::NoName => write!(f, "the arguments have no program name"),
            Error::Syscall(e) => write!(f, "a syscall failed: {e:?}"),
        }
    }
}

impl From<thisos_rt::Error> for Error {
    fn from(e: thisos_rt::Error) -> Self {
        Error::Syscall(e)
    }
}

/// A program loaded into a process of its own that hasn't started.
pub struct Loaded {
    process: Handle<Process>,
    entry: u64,
}

impl Loaded {
    /// The process, which the caller may duplicate before it starts.
    pub fn process(&self) -> &Handle<Process> {
        &self.process
    }

    /// Starts the program on `cpu`, as `Handle::<Process>::start` places
    /// it, with a start message (ADR 0015) of `args`, the first the
    /// program's name, and `handles`, and returns the process. The handles
    /// are gone either way.
    pub fn start(
        self,
        args: &[&str],
        handles: Vec<Handle<Unknown>>,
        cpu: Option<usize>,
    ) -> Result<Handle<Process>, Error> {
        let bytes = thisos_rt::encode_args(args).map_err(|e| match e {
            EncodeError::Empty => Error::NoName,
            EncodeError::Nul => Error::Nul,
        })?;
        let (ours, theirs) = Handle::<Channel>::create()?;
        ours.send(&bytes, handles).map_err(|(e, _)| e)?;
        drop(ours);
        self.process
            .start(self.entry, USER_SPACE_END, theirs, cpu)
            .map_err(|(e, _)| e)?;
        Ok(self.process)
    }
}

/// Loads the program `name` from `ramdisk` into a new process, with its
/// stack, without starting it.
pub fn load(ramdisk: &Handle<Memory>, name: &str) -> Result<Loaded, Error> {
    let file = read(ramdisk, name)?;
    let elf = Elf::new(&file, thisos_rt::ELF_MACHINE).map_err(Error::Elf)?;
    let process = Handle::<Process>::create()?;
    for segment in elf.segments() {
        let pages = segment.page_range();
        let len = size(pages.end - pages.start);
        let memory = Handle::<Memory>::create(len)?;
        memory.write(size(segment.address - pages.start), segment.data)?;
        // Elf::new rejects segments both writable and executable.
        let rights = if segment.executable {
            Rights::READ | Rights::EXECUTE
        } else if segment.writable {
            Rights::READ | Rights::WRITE
        } else {
            Rights::READ
        };
        process.map_into(&memory, 0, len, pages.start, rights)?;
    }
    let stack = Handle::<Memory>::create(STACK_SIZE)?;
    let stack_start = USER_SPACE_END - u64::try_from(STACK_SIZE).unwrap_or(0);
    process.map_into(
        &stack,
        0,
        STACK_SIZE,
        stack_start,
        Rights::READ | Rights::WRITE,
    )?;
    Ok(Loaded {
        process,
        entry: elf.entry(),
    })
}

/// The bytes of the file `name` in the archive in `ramdisk`.
fn read(ramdisk: &Handle<Memory>, name: &str) -> Result<Vec<u8>, Error> {
    let mut offset = 0;
    loop {
        let mut block = [0; BLOCK];
        ramdisk.read(offset, &mut block)?;
        let Some(header) = Header::parse(&block).map_err(Error::Ramdisk)? else {
            return Err(Error::Missing);
        };
        if header.name() == name {
            let len = size(header.size());
            // A read of no bytes fails only past the object's end, so a
            // header can't make the heap grow beyond the ramdisk.
            ramdisk
                .read(offset + BLOCK + len, &mut [])
                .map_err(|e| match e {
                    thisos_rt::Error::OutOfRange => Error::Ramdisk(thisos_ustar::Error::Truncated),
                    e => Error::Syscall(e),
                })?;
            let mut file = Vec::new();
            file.try_reserve_exact(len)
                .map_err(|_| Error::Syscall(thisos_rt::Error::NoMemory))?;
            file.resize(len, 0);
            ramdisk.read(offset + BLOCK, &mut file)?;
            return Ok(file);
        }
        let span = header
            .span()
            .ok_or(Error::Ramdisk(thisos_ustar::Error::Truncated))?;
        offset += size(span);
    }
}

fn size(bytes: u64) -> usize {
    let Ok(size) = usize::try_from(bytes) else {
        unreachable!("ThisOS's addresses are 64 bits");
    };
    size
}
