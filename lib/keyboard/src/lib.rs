//! Turns the scancodes of a PC keyboard, in set 1, into the ASCII bytes a
//! terminal would send for them, by the US QWERTY layout. A driver feeds a
//! [`Decoder`] each byte it reads from the keyboard.

#![no_std]
#![forbid(unsafe_code)]

/// Starts the two-byte code of a key the original PC keyboard didn't have.
const EXTENDED: u8 = 0xe0;
/// Starts the three-byte codes of Pause, the only key that has any.
const PAUSE: u8 = 0xe1;
/// Set in a key's code when the key is released.
const RELEASED: u8 = 1 << 7;

const ENTER: u8 = 0x1c;
const CTRL: u8 = 0x1d;
const LEFT_SHIFT: u8 = 0x2a;
const SLASH: u8 = 0x35;
const RIGHT_SHIFT: u8 = 0x36;
const CAPS_LOCK: u8 = 0x3a;

/// What each key from code 0 types, or 0 if it types nothing.
const PLAIN: &[u8; 0x3a] =
    b"\0\x1b1234567890-=\x7f\tqwertyuiop[]\r\0asdfghjkl;'`\0\\zxcvbnm,./\0*\0 ";
/// What the same keys type with Shift.
const SHIFTED: &[u8; 0x3a] =
    b"\0\x1b!@#$%^&*()_+\x7f\tQWERTYUIOP{}\r\0ASDFGHJKL:\"~\0|ZXCVBNM<>?\0*\0 ";

/// The code of the keypad's 7, the first key of [`KEYPAD`].
const KEYPAD_FIRST: u8 = 0x47;
/// What the keypad's keys type, whatever the state of Num Lock.
const KEYPAD: &[u8; 13] = b"789-456+1230.";

/// What the bytes so far say about the next one.
#[derive(Clone, Copy, Debug, Default)]
enum Prefix {
    #[default]
    None,
    /// It follows [`EXTENDED`].
    Extended,
    /// It and this many more belong to a Pause.
    Pause(u8),
}

/// The state of a keyboard's modifier keys, and of a code that has only
/// arrived in part. It starts with no key held and Caps Lock off.
#[derive(Debug, Default)]
pub struct Decoder {
    prefix: Prefix,
    /// Whether the left and the right Shift are held.
    shift: [bool; 2],
    /// Whether the left and the right Ctrl are held.
    ctrl: [bool; 2],
    caps_lock: bool,
    /// Whether the Caps Lock key is down. A held key repeats its press,
    /// which mustn't switch Caps Lock again.
    caps_lock_held: bool,
}

impl Decoder {
    /// Takes the next byte from the keyboard, and returns the ASCII byte
    /// it types, if any. Enter types `\r` and Backspace 0x7f, and Ctrl
    /// with a letter or one of ``@[\]^_`` types the control character of
    /// that name, with Space the same as with `@`. A release, a modifier,
    /// or a key with no ASCII character, such as an arrow, types nothing.
    pub fn push(&mut self, byte: u8) -> Option<u8> {
        let prefix = core::mem::take(&mut self.prefix);
        let extended = match (prefix, byte) {
            (Prefix::Pause(0), _) => return None,
            (Prefix::Pause(left), _) => {
                self.prefix = Prefix::Pause(left - 1);
                return None;
            }
            (_, EXTENDED) => {
                self.prefix = Prefix::Extended;
                return None;
            }
            (_, PAUSE) => {
                self.prefix = Prefix::Pause(1);
                return None;
            }
            (Prefix::Extended, _) => true,
            (Prefix::None, _) => false,
        };
        let code = byte & !RELEASED;
        let pressed = byte & RELEASED == 0;
        if extended {
            // The keyboard puts extended Shifts, which no one pressed,
            // around some keys, so they don't count as Shift here.
            return match code {
                CTRL => {
                    self.ctrl[1] = pressed;
                    None
                }
                ENTER if pressed => Some(b'\r'),
                SLASH if pressed => Some(b'/'),
                _ => None,
            };
        }
        match code {
            CTRL => self.ctrl[0] = pressed,
            LEFT_SHIFT => self.shift[0] = pressed,
            RIGHT_SHIFT => self.shift[1] = pressed,
            CAPS_LOCK => {
                self.caps_lock ^= pressed && !self.caps_lock_held;
                self.caps_lock_held = pressed;
            }
            _ if pressed => return self.typed(code),
            _ => {}
        }
        None
    }

    /// Whether Caps Lock is on, for the light on the keyboard, which the
    /// keyboard doesn't switch itself.
    pub fn caps_lock(&self) -> bool {
        self.caps_lock
    }

    /// What the key `code` types with the modifiers as they are.
    fn typed(&self, code: u8) -> Option<u8> {
        if let Some(key) = code.checked_sub(KEYPAD_FIRST) {
            return KEYPAD.get(usize::from(key)).copied();
        }
        let key = usize::from(code);
        let plain = *PLAIN.get(key)?;
        let shift = self.shift.contains(&true);
        let ctrl = self.ctrl.contains(&true);
        let byte = if shift ^ (self.caps_lock && plain.is_ascii_lowercase()) {
            SHIFTED[key]
        } else {
            plain
        };
        match byte {
            0 => None,
            b' ' if ctrl => Some(0),
            b'@'..=b'_' | b'a'..=b'z' if ctrl => Some(byte & 0x1f),
            _ => Some(byte),
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;

    const A: u8 = 0x1e;
    const C: u8 = 0x2e;

    /// The code sent when the key `code` is released.
    const fn up(code: u8) -> u8 {
        code | RELEASED
    }

    fn typed(decoder: &mut Decoder, bytes: &[u8]) -> Vec<u8> {
        bytes.iter().filter_map(|&b| decoder.push(b)).collect()
    }

    #[test]
    fn every_ascii_character_can_be_typed_with_and_without_shift() {
        let mut decoder = Decoder::default();
        let codes: Vec<u8> = (0..RELEASED)
            .filter(|c| ![CTRL, LEFT_SHIFT, RIGHT_SHIFT, CAPS_LOCK].contains(c))
            .collect();
        let mut all = typed(&mut decoder, &codes);
        decoder.push(LEFT_SHIFT);
        all.extend(typed(&mut decoder, &codes));
        all.sort_unstable();
        all.dedup();
        let mut expected = std::vec![b'\t', b'\r', 0x1b];
        expected.extend(b' '..=0x7f);
        assert_eq!(all, expected);
    }

    #[test]
    fn shift_lasts_until_both_shift_keys_are_released() {
        let bytes = [
            LEFT_SHIFT,
            RIGHT_SHIFT,
            A,
            up(LEFT_SHIFT),
            A,
            up(RIGHT_SHIFT),
            A,
        ];
        assert_eq!(typed(&mut Decoder::default(), &bytes), b"AAa");
    }

    #[test]
    fn caps_lock_inverts_shift_for_letters_only() {
        let mut decoder = Decoder::default();
        let one = 0x02;
        assert_eq!(typed(&mut decoder, &[CAPS_LOCK, A, one]), b"A1");
        assert_eq!(typed(&mut decoder, &[LEFT_SHIFT, A, one]), b"a!");
    }

    #[test]
    fn a_held_caps_lock_switches_once() {
        let mut decoder = Decoder::default();
        for on in [true, false] {
            typed(&mut decoder, &[CAPS_LOCK, CAPS_LOCK, CAPS_LOCK]);
            assert_eq!(decoder.caps_lock(), on);
            decoder.push(up(CAPS_LOCK));
            assert_eq!(decoder.caps_lock(), on);
        }
    }

    #[test]
    fn ctrl_types_control_characters() {
        let mut decoder = Decoder::default();
        let [bracket, space, one] = [0x1a, 0x39, 0x02];
        let keys = [CTRL, C, bracket, space, one, up(CTRL), C];
        assert_eq!(typed(&mut decoder, &keys), b"\x03\x1b\x001c");
        let right = [EXTENDED, CTRL, C, EXTENDED, up(CTRL), C];
        assert_eq!(typed(&mut decoder, &right), b"\x03c");
        assert_eq!(typed(&mut decoder, &[CAPS_LOCK, CTRL, C]), b"\x03");
    }

    #[test]
    fn extended_keys_type_only_the_keypads_enter_and_slash() {
        let mut decoder = Decoder::default();
        let bytes: Vec<u8> = (0..RELEASED)
            .filter(|&code| code != CTRL)
            .flat_map(|code| [EXTENDED, code, EXTENDED, up(code)])
            .collect();
        assert_eq!(typed(&mut decoder, &bytes), b"\r/");
        // The loop above pressed both extended Shifts.
        assert_eq!(typed(&mut decoder, &[EXTENDED, LEFT_SHIFT, A]), b"a");
    }

    // Read as single codes, Pause would be a Ctrl press, Num Lock and
    // their releases.
    #[test]
    fn pause_types_nothing_and_holds_nothing() {
        let mut decoder = Decoder::default();
        let num_lock = 0x45;
        assert_eq!(typed(&mut decoder, &[PAUSE, CTRL, num_lock, C]), b"c");
        let release = [PAUSE, up(CTRL), up(num_lock), C];
        assert_eq!(typed(&mut decoder, &release), b"c");
    }
}
