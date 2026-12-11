//! What drivers reach devices through: registers typed by width and
//! access over a port range, and interrupt objects. Port I/O and interrupts
//! are syscalls on handles (ADR 0013, ADR 0014), so none of it needs unsafe
//! code.

#![no_std]
#![forbid(unsafe_code)]

use core::marker::PhantomData;

use thisos_rt::{Error, Handle, Interrupt, Ports, Signals};

/// A register that is only read, such as a status register.
#[derive(Debug)]
pub enum ReadOnly {}

/// A register that is only written, such as a transmit buffer that shares
/// its port with a receive buffer.
#[derive(Debug)]
pub enum WriteOnly {}

/// A register that is read and written.
#[derive(Debug)]
pub enum ReadWrite {}

mod sealed {
    pub trait Sealed {}
}

/// An access a [`Register`] may be read with.
pub trait Readable: sealed::Sealed {}

/// An access a [`Register`] may be written with.
pub trait Writable: sealed::Sealed {}

impl sealed::Sealed for ReadOnly {}
impl sealed::Sealed for WriteOnly {}
impl sealed::Sealed for ReadWrite {}
impl Readable for ReadOnly {}
impl Readable for ReadWrite {}
impl Writable for WriteOnly {}
impl Writable for ReadWrite {}

/// A register's width: 1, 2 or 4 bytes, the port accesses there are.
pub trait Width: sealed::Sealed + Sized {
    /// Reads the register at `offset` in `ports`.
    fn read(ports: &Handle<Ports>, offset: u16) -> Result<Self, Error>;

    /// Writes `value` to the register at `offset` in `ports`.
    fn write(ports: &Handle<Ports>, offset: u16, value: Self) -> Result<(), Error>;
}

impl sealed::Sealed for u8 {}
impl sealed::Sealed for u16 {}
impl sealed::Sealed for u32 {}

impl Width for u8 {
    fn read(ports: &Handle<Ports>, offset: u16) -> Result<Self, Error> {
        ports.read_u8(offset)
    }

    fn write(ports: &Handle<Ports>, offset: u16, value: Self) -> Result<(), Error> {
        ports.write_u8(offset, value)
    }
}

impl Width for u16 {
    fn read(ports: &Handle<Ports>, offset: u16) -> Result<Self, Error> {
        ports.read_u16(offset)
    }

    fn write(ports: &Handle<Ports>, offset: u16, value: Self) -> Result<(), Error> {
        ports.write_u16(offset, value)
    }
}

impl Width for u32 {
    fn read(ports: &Handle<Ports>, offset: u16) -> Result<Self, Error> {
        ports.read_u32(offset)
    }

    fn write(ports: &Handle<Ports>, offset: u16, value: Self) -> Result<(), Error> {
        ports.write_u32(offset, value)
    }
}

/// A device register of width `T` at a port offset in a range, which may
/// be read if `A` is [`Readable`] and written if it is [`Writable`]. A
/// driver declares its registers as constants:
/// `const LSR: Register<u8, ReadOnly> = Register::new(5);`.
#[derive(Debug)]
pub struct Register<T, A> {
    offset: u16,
    kind: PhantomData<(T, A)>,
}

impl<T, A> Register<T, A> {
    /// The register at port `offset` in a range, where offset 0 is its
    /// first port.
    pub const fn new(offset: u16) -> Self {
        Register {
            offset,
            kind: PhantomData,
        }
    }
}

impl<T: Width, A: Readable> Register<T, A> {
    /// Reads the register from `ports`. Fails as [`Handle::read_u8`] and
    /// its wider kin do.
    pub fn read(&self, ports: &Handle<Ports>) -> Result<T, Error> {
        T::read(ports, self.offset)
    }
}

impl<T: Width, A: Writable> Register<T, A> {
    /// Writes `value` to the register in `ports`. Fails as
    /// [`Handle::write_u8`] and its wider kin do.
    pub fn write(&self, ports: &Handle<Ports>, value: T) -> Result<(), Error> {
        T::write(ports, self.offset, value)
    }
}

/// A device's interrupt line, through its interrupt object.
#[derive(Debug)]
pub struct Irq {
    handle: Handle<Interrupt>,
}

impl Irq {
    /// The line `handle` names, which needs [`thisos_rt::Rights::READ`] to
    /// wait and [`thisos_rt::Rights::WRITE`] to acknowledge.
    pub fn new(handle: Handle<Interrupt>) -> Self {
        Irq { handle }
    }

    /// Waits until the line has signalled and not yet been acknowledged.
    pub fn wait(&self) -> Result<(), Error> {
        self.handle.wait(Signals::TRIGGERED, None).map(|_| ())
    }

    /// Acknowledges the signal and unmasks the line, once the device is
    /// serviced; see [`Handle::ack`].
    pub fn ack(&self) -> Result<(), Error> {
        self.handle.ack()
    }

    /// The interrupt object's handle, for a [`thisos_rt::wait`] on the line
    /// together with other objects.
    pub fn handle(&self) -> &Handle<Interrupt> {
        &self.handle
    }
}
