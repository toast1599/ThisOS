//! A driver for a 16550 UART. Its handles are the UART's 8 ports, its
//! interrupt object and a channel to its client, in that order. It runs
//! the line at 115200 baud, 8N1, with its FIFOs on where it has them, sends
//! the client each batch of at most [`BATCH`] bytes the UART receives as a
//! message, and transmits the bytes of each message the client sends,
//! closing any handles in it. While the client's queue is full it stops
//! reading, and the UART drops what overruns its FIFO. It exits with status
//! 0 once the client has closed its end and every byte the client sent is
//! in the UART, with 1 if there is no UART at the ports, and with 2 if a
//! transmit interrupt it waits for doesn't come within
//! [`TRANSMIT_TIMEOUT`], as when the UART's IRQ isn't the one its interrupt
//! object has.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;
use core::time::Duration;

use thisos_io::{Irq, ReadOnly, ReadWrite, Readable, Register, Writable, WriteOnly};
use thisos_rt::{Channel, Error, Handle, Ports, Signals, Start, WaitItem};

thisos_rt::entry!(main);

/// The receive buffer, with the divisor latch off.
const RBR: Register<u8, ReadOnly> = Register::new(0);
/// The transmit holding register, with the divisor latch off.
const THR: Register<u8, WriteOnly> = Register::new(0);
/// The divisor's low byte, with the divisor latch on.
const DLL: Register<u8, WriteOnly> = Register::new(0);
/// The divisor's high byte, with the divisor latch on.
const DLM: Register<u8, WriteOnly> = Register::new(1);
/// The interrupt enable register, with the divisor latch off.
const IER: Register<u8, WriteOnly> = Register::new(1);
/// The interrupt identification register.
const IIR: Register<u8, ReadOnly> = Register::new(2);
/// The FIFO control register.
const FCR: Register<u8, WriteOnly> = Register::new(2);
/// The line control register.
const LCR: Register<u8, WriteOnly> = Register::new(3);
/// The modem control register.
const MCR: Register<u8, WriteOnly> = Register::new(4);
/// The line status register.
const LSR: Register<u8, ReadOnly> = Register::new(5);
/// The modem status register.
const MSR: Register<u8, ReadOnly> = Register::new(6);
/// The scratch register, which only holds what is written to it.
const SCR: Register<u8, ReadWrite> = Register::new(7);

const IER_RECEIVED: u8 = 1 << 0;
const IER_TRANSMIT: u8 = 1 << 1;

const IIR_NONE: u8 = 1 << 0;
const IIR_ID: u8 = 0b1110;
const IIR_LINE_STATUS: u8 = 0b0110;
const IIR_RECEIVED: u8 = 0b0100;
const IIR_TIMEOUT: u8 = 0b1100;
const IIR_TRANSMIT: u8 = 0b0010;
/// Both set once the FIFOs are on, which a UART without them ignores.
const IIR_FIFOS: u8 = 0b11 << 6;

const FCR_ENABLE: u8 = 1 << 0;
const FCR_CLEAR_RECEIVE: u8 = 1 << 1;
const FCR_CLEAR_TRANSMIT: u8 = 1 << 2;
/// An interrupt once 8 bytes have arrived, or after a pause with fewer.
const FCR_TRIGGER_8: u8 = 0b10 << 6;

const LCR_8N1: u8 = 0b11;
const LCR_DIVISOR_LATCH: u8 = 1 << 7;

const MCR_DTR: u8 = 1 << 0;
const MCR_RTS: u8 = 1 << 1;
/// Gates the UART's interrupt onto the IRQ line on a PC.
const MCR_OUT2: u8 = 1 << 3;

const LSR_DATA: u8 = 1 << 0;
const LSR_TRANSMIT_EMPTY: u8 = 1 << 5;

/// The divisor of the UART's 115200 Hz clock for 115200 baud.
const DIVISOR: u16 = 1;

/// The bytes a 16550's transmit FIFO holds.
const FIFO: usize = 16;

/// The most received bytes the driver sends the client in one message. A
/// UART that QEMU doesn't pace could otherwise fill one past
/// `MAX_MESSAGE_BYTES` in a single pass over its interrupts.
const BATCH: usize = 4 << 10;

/// How long the driver waits for a transmit interrupt, far longer than the
/// 1.4 ms a full FIFO takes to send at 115200 baud.
const TRANSMIT_TIMEOUT: Duration = Duration::from_secs(1);

fn main(Start { handles, .. }: Start) -> u64 {
    let Ok([ports, irq, client]) = <[_; 3]>::try_from(handles) else {
        panic!("serial didn't start with three handles");
    };
    let mut uart = Uart {
        ports: ports.cast(),
        ier: 0,
        fifo: 1,
    };
    if !uart.present() {
        return 1;
    }
    uart.init();
    let status = serve(&mut uart, &Irq::new(irq.cast()), &client.cast());
    uart.set(&IER, 0);
    status
}

/// Moves bytes between `uart` and `client` until the client has closed its
/// end and the bytes it sent are in the UART, and returns 0, or 2 once a
/// transmit interrupt it waits for doesn't come in time.
fn serve(uart: &mut Uart, irq: &Irq, client: &Handle<Channel>) -> u64 {
    // tx[sent..] is what the client sent that the UART hasn't taken yet,
    // and rx what the UART received that the client hasn't.
    let mut tx = Vec::new();
    let mut sent = 0;
    let mut rx = Vec::new();
    let mut open = true;
    while open || sent < tx.len() {
        // Without its own wait for the client, a closed client's
        // PEER_CLOSED, which stays set, would wake every wait.
        let mut wanted = Signals::NONE;
        if open && sent == tx.len() {
            wanted = wanted | Signals::READABLE | Signals::PEER_CLOSED;
        }
        if open && !rx.is_empty() {
            wanted = wanted | Signals::WRITABLE | Signals::PEER_CLOSED;
        }
        let mut items = [
            WaitItem::new(irq.handle(), Signals::TRIGGERED),
            WaitItem::new(client, wanted),
        ];
        let count = if wanted == Signals::NONE { 1 } else { 2 };
        // Without the timeout, a client that waits for the driver to end,
        // as init does, would hang with it.
        let timeout = uart.transmitting().then_some(TRANSMIT_TIMEOUT);
        match thisos_rt::wait(&mut items[..count], timeout) {
            Ok(_) => {}
            Err(Error::TimedOut) => return 2,
            Err(e) => panic!("waiting for the UART or the client failed: {e:?}"),
        }
        if items[0].observed().contains(Signals::TRIGGERED) {
            uart.service(&mut rx, &tx, &mut sent);
            if let Err(e) = irq.ack() {
                panic!("acknowledging the UART's interrupt failed: {e:?}");
            }
        }
        if open && !rx.is_empty() {
            match client.send(&rx, Vec::new()) {
                Ok(()) => {
                    rx.clear();
                    uart.enable(IER_RECEIVED, true);
                }
                Err((Error::ShouldWait, _)) => uart.enable(IER_RECEIVED, false),
                // The client's queued messages are still to transmit, so
                // only the receive branch ends the loop.
                Err((Error::PeerClosed, _)) => rx.clear(),
                Err((e, _)) => panic!("sending the client received bytes failed: {e:?}"),
            }
        }
        if !open {
            rx.clear();
        }
        if open && sent == tx.len() {
            // A closed client's queued messages come first, so none is
            // lost.
            let received = client.receive(&mut tx);
            // The UART has taken all of tx, which the receive replaces, or
            // leaves empty if it fails.
            sent = 0;
            match received {
                Ok(_) => uart.start(&tx, &mut sent),
                Err(Error::ShouldWait) => {}
                Err(Error::PeerClosed) => open = false,
                Err(e) => panic!("receiving the client's bytes failed: {e:?}"),
            }
        }
    }
    0
}

/// A 16550 at the ports, the interrupts enabled on it, and the bytes it
/// takes on each transmit interrupt.
struct Uart {
    ports: Handle<Ports>,
    ier: u8,
    fifo: usize,
}

impl Uart {
    fn get<A: Readable>(&self, register: &Register<u8, A>) -> u8 {
        match register.read(&self.ports) {
            Ok(value) => value,
            Err(e) => panic!("reading the UART failed: {e:?}"),
        }
    }

    fn set<A: Writable>(&self, register: &Register<u8, A>, value: u8) {
        if let Err(e) = register.write(&self.ports, value) {
            panic!("writing the UART failed: {e:?}");
        }
    }

    /// Whether a UART is at the ports: where there is none, reads give
    /// 0xff whatever was written.
    fn present(&self) -> bool {
        [0x55, 0xaa].into_iter().all(|pattern| {
            self.set(&SCR, pattern);
            self.get(&SCR) == pattern
        })
    }

    /// Sets the line up, clears the FIFOs, and enables the receive
    /// interrupt. An 8250, a 16450 or a 16550 whose FIFOs don't work takes
    /// one byte at a time.
    fn init(&mut self) {
        self.set(&IER, 0);
        let [low, high] = DIVISOR.to_le_bytes();
        self.set(&LCR, LCR_DIVISOR_LATCH);
        self.set(&DLL, low);
        self.set(&DLM, high);
        self.set(&LCR, LCR_8N1);
        self.set(
            &FCR,
            FCR_ENABLE | FCR_CLEAR_RECEIVE | FCR_CLEAR_TRANSMIT | FCR_TRIGGER_8,
        );
        if self.get(&IIR) & IIR_FIFOS == IIR_FIFOS {
            self.fifo = FIFO;
        }
        self.set(&MCR, MCR_DTR | MCR_RTS | MCR_OUT2);
        // Clears any line or modem status interrupt the firmware left.
        self.get(&LSR);
        self.get(&MSR);
        self.enable(IER_RECEIVED, true);
    }

    /// Whether the transmit interrupt is on, so that one is due.
    fn transmitting(&self) -> bool {
        self.ier & IER_TRANSMIT != 0
    }

    /// Turns the interrupts in `bits` on or off.
    fn enable(&mut self, bits: u8, on: bool) {
        let ier = if on {
            self.ier | bits
        } else {
            self.ier & !bits
        };
        if ier != self.ier {
            self.ier = ier;
            self.set(&IER, ier);
        }
    }

    /// Handles every interrupt the UART has pending, so that its line
    /// drops and the next one is a new edge: adds received bytes to `rx`
    /// and moves `tx[*sent..]` on.
    fn service(&mut self, rx: &mut Vec<u8>, tx: &[u8], sent: &mut usize) {
        loop {
            let iir = self.get(&IIR);
            if iir & IIR_NONE != 0 {
                return;
            }
            match iir & IIR_ID {
                IIR_RECEIVED | IIR_TIMEOUT => {
                    while rx.len() < BATCH && self.get(&LSR) & LSR_DATA != 0 {
                        rx.push(self.get(&RBR));
                    }
                    // The UART keeps the rest, and with the interrupt off
                    // stops reporting it, until the batch is sent.
                    if rx.len() == BATCH {
                        self.enable(IER_RECEIVED, false);
                    }
                }
                IIR_TRANSMIT => self.transmit(tx, sent),
                // Reading the status register clears its interrupt.
                IIR_LINE_STATUS => {
                    self.get(&LSR);
                }
                _ => {
                    self.get(&MSR);
                }
            }
        }
    }

    /// Starts sending `tx[*sent..]`: at once if the transmit FIFO is
    /// empty, or on its interrupt.
    fn start(&mut self, tx: &[u8], sent: &mut usize) {
        if self.get(&LSR) & LSR_TRANSMIT_EMPTY != 0 {
            self.transmit(tx, sent);
        } else {
            self.enable(IER_TRANSMIT, *sent < tx.len());
        }
    }

    /// Fills the empty transmit FIFO from `tx[*sent..]`, and leaves the
    /// transmit interrupt on while bytes are left.
    fn transmit(&mut self, tx: &[u8], sent: &mut usize) {
        let end = tx.len().min(*sent + self.fifo);
        for &byte in &tx[*sent..end] {
            self.set(&THR, byte);
        }
        *sent = end;
        self.enable(IER_TRANSMIT, *sent < tx.len());
    }
}
