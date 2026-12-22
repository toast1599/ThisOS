//! A client for QMP, QEMU's JSON monitor protocol, which presses keys on
//! the machine's keyboard.

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

/// The keys the kernel's test of the keyboard driver expects, each by
/// QEMU's name for it and whether it goes down or up.
const KEYS: [(&str, bool); 24] = [
    ("shift", true),
    ("h", true),
    ("h", false),
    ("shift", false),
    ("i", true),
    ("i", false),
    ("ctrl", true),
    ("c", true),
    ("c", false),
    ("ctrl", false),
    ("up", true),
    ("up", false),
    ("backspace", true),
    ("backspace", false),
    ("caps_lock", true),
    ("caps_lock", false),
    ("a", true),
    ("a", false),
    ("caps_lock", true),
    ("caps_lock", false),
    ("b", true),
    ("b", false),
    ("ret", true),
    ("ret", false),
];

/// The pause after each key goes down or up. QEMU's keyboard holds 16
/// bytes and drops the keys that don't fit, so they can't all go at once.
const KEY_PAUSE: Duration = Duration::from_millis(20);

/// Listens on a free local TCP port, which it returns, for QEMU's QMP
/// connection, and once something arrives on `mark`, presses [`KEYS`].
pub fn press_keys(mark: Receiver<()>) -> Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .context("listening for QEMU's QMP connection")?;
    let port = listener
        .local_addr()
        .context("reading the QMP listener's port")?
        .port();
    // As with COM2's echo, an error goes to the test's log, where it
    // explains the timeout that follows.
    thread::spawn(move || {
        if let Err(e) = serve(&listener, &mark) {
            eprintln!("xtask: pressing keys over QMP: {e:#}");
        }
    });
    Ok(port)
}

fn serve(listener: &TcpListener, mark: &Receiver<()>) -> Result<()> {
    let (stream, _) = listener.accept().context("accepting the connection")?;
    let mut qmp = Qmp {
        replies: BufReader::new(stream),
    };
    // QMP takes no other command before this one.
    qmp.execute("qmp_capabilities", &json!({}))?;
    // QEMU ended before the test got to its keys, which the test's own
    // failure reports.
    if mark.recv().is_err() {
        return Ok(());
    }
    for (key, down) in KEYS {
        let key = json!({"type": "qcode", "data": key});
        let event = json!({"type": "key", "data": {"down": down, "key": key}});
        qmp.execute("input-send-event", &json!({"events": [event]}))?;
        thread::sleep(KEY_PAUSE);
    }
    Ok(())
}

struct Qmp {
    replies: BufReader<TcpStream>,
}

impl Qmp {
    /// Runs `command` and waits until QEMU has.
    fn execute(&mut self, command: &str, arguments: &Value) -> Result<()> {
        let request = json!({"execute": command, "arguments": arguments});
        writeln!(self.replies.get_mut(), "{request}")
            .with_context(|| format!("sending {command}"))?;
        loop {
            let mut line = String::new();
            let read = self.replies.read_line(&mut line);
            if read.with_context(|| format!("reading {command}'s reply"))? == 0 {
                bail!("QEMU closed the connection before it answered {command}");
            }
            let reply: Value =
                serde_json::from_str(&line).with_context(|| format!("QMP's {line:?}"))?;
            if let Some(error) = reply.get("error") {
                bail!("{command} failed: {error}");
            }
            // Anything else is QEMU's greeting or an event.
            if reply.get("return").is_some() {
                return Ok(());
            }
        }
    }
}
