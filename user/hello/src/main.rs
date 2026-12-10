//! Prints its one argument after a greeting, and exits with the
//! argument's length.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use thisos_rt::{Start, println};

thisos_rt::entry!(main);

fn main(Start { args, .. }: Start) -> u64 {
    let [_, line] = &args[..] else {
        panic!("hello takes one argument, not {args:?}");
    };
    println!("hello, {line}");
    // At most MAX_MESSAGE_BYTES.
    u64::try_from(line.len()).unwrap_or(u64::MAX)
}
