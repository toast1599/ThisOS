//! A driver for the keyboard on an i8042 controller. Its handles are the
//! controller's data port, its status and command port, the keyboard's
//! interrupt object and a channel to its client, in that order. Once the
//! controller and the keyboard are set up it sends the client an empty
//! message, and after that the bytes a terminal would send for the keys
//! typed, by the US layout. While the client's queue is full it drops what
//! is typed. It exits with status 0 once the client has closed its end,
//! with 1 if there is no controller at the ports, and with 2 if the
//! controller or the keyboard doesn't answer its setup as it should.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;
use core::time::Duration;

use thisos_io::{Irq, ReadOnly, ReadWrite, Readable, Register, Writable, WriteOnly};
use thisos_keyboard::Decoder;
use thisos_rt::{Channel, Error, Handle, Ports, Signals, Start, WaitItem};

thisos_rt::entry!(main);

/// Bytes from the keyboard or the controller, and to the keyboard. It is
/// the first range's only port, and the next two are the second's.
const DATA: Register<u8, ReadWrite> = Register::new(0);
const STATUS: Register<u8, ReadOnly> = Register::new(0);
const COMMAND: Register<u8, WriteOnly> = Register::new(0);

/// A byte waits at [`DATA`].
const STATUS_OUTPUT: u8 = 1 << 0;
/// The controller hasn't taken the last byte written yet.
const STATUS_INPUT: u8 = 1 << 1;
/// The byte that waits is the mouse's.
const STATUS_MOUSE: u8 = 1 << 5;
/// What a port with nothing behind it reads as.
const STATUS_ABSENT: u8 = 0xff;

const READ_CONFIG: u8 = 0x20;
const WRITE_CONFIG: u8 = 0x60;
const DISABLE_MOUSE: u8 = 0xa7;
const SELF_TEST: u8 = 0xaa;
const DISABLE_KEYBOARD: u8 = 0xad;
const ENABLE_KEYBOARD: u8 = 0xae;

const SELF_TEST_PASSED: u8 = 0x55;
const SELF_TEST_FAILED: u8 = 0xfc;

const CONFIG_KEYBOARD_IRQ: u8 = 1 << 0;
const CONFIG_MOUSE_IRQ: u8 = 1 << 1;
const CONFIG_KEYBOARD_OFF: u8 = 1 << 4;
const CONFIG_MOUSE_OFF: u8 = 1 << 5;
/// Turns the keyboard's set 2 scancodes into set 1.
const CONFIG_TRANSLATE: u8 = 1 << 6;

/// Has the keyboard take a byte of [`LIGHT_CAPS_LOCK`] and its like.
const SET_LIGHTS: u8 = 0xed;
/// Has the keyboard send the keys pressed.
const START_SCANNING: u8 = 0xf4;
const LIGHT_CAPS_LOCK: u8 = 1 << 2;

/// The keyboard's answers to a byte it took and to one it didn't. Neither
/// is a scancode in set 1 of any key.
const ACK: u8 = 0xfa;
const RESEND: u8 = 0xfe;

/// How often, and how many times, the driver looks for what it waits for
/// with no interrupt: about a second in all, far longer than a controller
/// takes for any of it.
const POLL: Duration = Duration::from_millis(10);
const POLLS: usize = 100;

/// How many times the driver sends a byte that the keyboard asks for again.
const TRIES: usize = 3;

/// How long the keyboard may take to answer a byte about its lights.
const LIGHT_TIMEOUT: Duration = Duration::from_secs(1);

fn main(Start { handles, .. }: Start) -> u64 {
    let Ok([data, control, irq, client]) = <[_; 4]>::try_from(handles) else {
        panic!("i8042 didn't start with four handles");
    };
    let controller = Controller {
        data: data.cast(),
        control: control.cast(),
    };
    if controller.status() == STATUS_ABSENT {
        return 1;
    }
    let Ok(config) = controller.set_up() else {
        return 2;
    };
    serve(&controller, &Irq::new(irq.cast()), &client.cast());
    // The driver ends either way, and the next one sets the controller up
    // again.
    let _ = controller.configure(config & !CONFIG_KEYBOARD_IRQ);
    0
}

/// Sends `client` an empty message and then what is typed, until it has
/// closed its end.
fn serve(controller: &Controller, irq: &Irq, client: &Handle<Channel>) {
    let mut decoder = Decoder::default();
    let mut light = Light {
        step: Step::Idle,
        asked: None,
    };
    let mut typed = Vec::new();
    let mut ready = true;
    loop {
        if ready || !typed.is_empty() {
            match client.send(&typed, Vec::new()) {
                Ok(()) | Err((Error::ShouldWait, _)) => {}
                Err((Error::PeerClosed, _)) => break,
                Err((e, _)) => panic!("sending the client what was typed failed: {e:?}"),
            }
            ready = false;
            typed.clear();
        }
        // Before the first wait too: a byte that came before the interrupt
        // was on may never raise it, and holds back those after it.
        controller.service(&mut decoder, &mut light, &mut typed);
        light.update(controller, decoder.caps_lock());
        if !typed.is_empty() {
            continue;
        }
        let mut items = [
            WaitItem::new(irq.handle(), Signals::TRIGGERED),
            WaitItem::new(client, Signals::PEER_CLOSED),
        ];
        let timeout = (light.step != Step::Idle).then_some(LIGHT_TIMEOUT);
        match thisos_rt::wait(&mut items, timeout) {
            Ok(_) => {}
            Err(Error::TimedOut) => light.step = Step::Idle,
            Err(e) => panic!("waiting for the keyboard or the client failed: {e:?}"),
        }
        if items[1].observed().contains(Signals::PEER_CLOSED) {
            break;
        }
        // Before the bytes are read, so that one that comes after the last
        // read raises the signal again.
        if items[0].observed().contains(Signals::TRIGGERED)
            && let Err(e) = irq.ack()
        {
            panic!("acknowledging the keyboard's interrupt failed: {e:?}");
        }
    }
    // A keyboard left between the two bytes about its lights takes the next
    // driver's first byte for the second.
    for _ in 0..POLLS {
        controller.service(&mut decoder, &mut light, &mut typed);
        if light.step == Step::Idle {
            return;
        }
        sleep();
    }
}

/// The controller or the keyboard didn't answer as it should.
struct Failed;

/// An i8042 at its two ports.
struct Controller {
    data: Handle<Ports>,
    control: Handle<Ports>,
}

impl Controller {
    fn status(&self) -> u8 {
        get(&STATUS, &self.control)
    }

    /// Sets the controller up from any state for the keyboard alone, with
    /// its interrupt on and its scancodes in set 1, and has the keyboard
    /// send the keys pressed. Returns the controller's configuration.
    fn set_up(&self) -> Result<u8, Failed> {
        self.quiet()?;
        self.command(SELF_TEST)?;
        if self.receive_either(SELF_TEST_PASSED, SELF_TEST_FAILED)? == SELF_TEST_FAILED {
            return Err(Failed);
        }
        // The self-test turns the ports back on in some controllers.
        self.quiet()?;
        self.command(READ_CONFIG)?;
        let off = CONFIG_KEYBOARD_IRQ | CONFIG_MOUSE_IRQ | CONFIG_KEYBOARD_OFF;
        let config = self.receive()? & !off | CONFIG_MOUSE_OFF | CONFIG_TRANSLATE;
        self.configure(config)?;
        self.command(ENABLE_KEYBOARD)?;
        // Twice, since a keyboard that a driver left in the middle of a
        // command takes the first for the byte it waits for.
        for _ in 0..2 {
            self.start_scanning()?;
        }
        let config = config | CONFIG_KEYBOARD_IRQ;
        self.configure(config)?;
        Ok(config)
    }

    /// Turns both ports off and drops the bytes that wait, so that what is
    /// read next is the controller's, but for a key's byte that was already
    /// on its way.
    fn quiet(&self) -> Result<(), Failed> {
        self.command(DISABLE_KEYBOARD)?;
        self.command(DISABLE_MOUSE)?;
        self.drain()
    }

    /// Sends [`START_SCANNING`] until the keyboard takes it, at most
    /// [`TRIES`] times.
    fn start_scanning(&self) -> Result<(), Failed> {
        for _ in 0..TRIES {
            self.send(START_SCANNING)?;
            if self.receive_either(ACK, RESEND)? == ACK {
                return Ok(());
            }
        }
        Err(Failed)
    }

    /// Reads up to the first byte that is `a` or `b`, and returns it. Keys'
    /// bytes may come in before it.
    fn receive_either(&self, a: u8, b: u8) -> Result<u8, Failed> {
        for _ in 0..POLLS {
            let byte = self.receive()?;
            if byte == a || byte == b {
                return Ok(byte);
            }
        }
        Err(Failed)
    }

    /// Reads and drops the bytes that wait.
    fn drain(&self) -> Result<(), Failed> {
        for _ in 0..POLLS {
            if self.status() & STATUS_OUTPUT == 0 {
                return Ok(());
            }
            get(&DATA, &self.data);
        }
        Err(Failed)
    }

    fn configure(&self, config: u8) -> Result<(), Failed> {
        self.command(WRITE_CONFIG)?;
        self.send(config)
    }

    /// Sends the controller a command.
    fn command(&self, command: u8) -> Result<(), Failed> {
        self.wait_for(STATUS_INPUT, 0)?;
        set(&COMMAND, &self.control, command);
        Ok(())
    }

    /// Sends a byte to the keyboard, or to the controller after a command
    /// that takes one.
    fn send(&self, byte: u8) -> Result<(), Failed> {
        self.wait_for(STATUS_INPUT, 0)?;
        set(&DATA, &self.data, byte);
        Ok(())
    }

    fn receive(&self) -> Result<u8, Failed> {
        self.wait_for(STATUS_OUTPUT, STATUS_OUTPUT)?;
        Ok(get(&DATA, &self.data))
    }

    /// Waits until the status bit `bit` is as in `value`.
    fn wait_for(&self, bit: u8, value: u8) -> Result<(), Failed> {
        for _ in 0..POLLS {
            if self.status() & bit == value {
                return Ok(());
            }
            sleep();
        }
        Err(Failed)
    }

    /// Reads every byte that waits, and adds what it types to `typed`.
    fn service(&self, decoder: &mut Decoder, light: &mut Light, typed: &mut Vec<u8>) {
        loop {
            let status = self.status();
            if status & STATUS_OUTPUT == 0 {
                return;
            }
            let byte = get(&DATA, &self.data);
            if status & STATUS_MOUSE == 0 && !light.answer(self, decoder.caps_lock(), byte) {
                typed.extend(decoder.push(byte));
            }
        }
    }
}

/// Which byte about its lights the keyboard has yet to answer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Idle,
    /// [`SET_LIGHTS`].
    Command,
    /// The byte after it, which says which lights are on.
    State,
}

/// The Caps Lock light, which the keyboard leaves to the driver. A change
/// the keyboard doesn't take is given up, and the light is then wrong until
/// Caps Lock is next pressed.
struct Light {
    step: Step,
    /// What the driver last asked for, if it has.
    asked: Option<bool>,
}

impl Light {
    /// Starts to switch the light to `on`, unless it was asked for already
    /// or a change is under way.
    fn update(&mut self, controller: &Controller, on: bool) {
        if self.step == Step::Idle && self.asked != Some(on) {
            self.asked = Some(on);
            self.send(controller, SET_LIGHTS, Step::Command);
        }
    }

    /// Takes `byte` if it answers a byte about the lights, and returns
    /// whether it did. `on` is what the light should be now.
    fn answer(&mut self, controller: &Controller, on: bool, byte: u8) -> bool {
        match (self.step, byte) {
            (Step::Command, ACK) => {
                self.asked = Some(on);
                let lights = if on { LIGHT_CAPS_LOCK } else { 0 };
                self.send(controller, lights, Step::State);
            }
            (Step::State, ACK) | (Step::Command | Step::State, RESEND) => self.step = Step::Idle,
            _ => return false,
        }
        true
    }

    fn send(&mut self, controller: &Controller, byte: u8, step: Step) {
        self.step = match controller.send(byte) {
            Ok(()) => step,
            Err(Failed) => Step::Idle,
        };
    }
}

/// Sleeps for [`POLL`].
fn sleep() {
    match thisos_rt::wait(&mut [], Some(POLL)) {
        Err(Error::TimedOut) => {}
        result => panic!("sleeping returned {result:?}"),
    }
}

fn get<A: Readable>(register: &Register<u8, A>, ports: &Handle<Ports>) -> u8 {
    match register.read(ports) {
        Ok(value) => value,
        Err(e) => panic!("reading the controller failed: {e:?}"),
    }
}

fn set<A: Writable>(register: &Register<u8, A>, ports: &Handle<Ports>, value: u8) {
    if let Err(e) = register.write(ports, value) {
        panic!("writing the controller failed: {e:?}");
    }
}
