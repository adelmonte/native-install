//! Passwords and the LUKS passphrase. They live here and go to a command's
//! stdin; plans, logs and saved configs only ever name them.

use anyhow::{Context, Result, bail};
use std::io::Write;

pub struct Secret(String);

impl Secret {
    pub fn new(s: String) -> Secret {
        Secret(s)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("(secret)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        // SAFETY: zero bytes are valid UTF-8.
        for b in unsafe { self.0.as_bytes_mut() } {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

/// What the plan's commands read on stdin. A user's or root's entry is a
/// password, or its hash when the config gives one.
#[derive(Debug, Default)]
pub struct Secrets {
    pub luks: Option<Secret>,
    pub root: Option<Secret>,
    pub users: Vec<Option<Secret>>,
}

/// Why a typed password can't be used, if it can't.
pub fn problem(s: &str) -> Option<&'static str> {
    if s.is_empty() {
        Some("it's empty")
    } else if s.chars().any(char::is_control) {
        Some("it has a control character in it")
    } else {
        None
    }
}

/// Ask twice on the terminal, without echo.
pub fn ask(what: &str) -> Result<Secret> {
    loop {
        let first = read_hidden(&format!("{what}: "))?;
        if let Some(p) = problem(first.expose()) {
            println!("That can't be used: {p}.");
            continue;
        }
        if read_hidden("Again: ")?.expose() == first.expose() {
            return Ok(first);
        }
        println!("They differ. Try again.");
    }
}

fn read_hidden(prompt: &str) -> Result<Secret> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut old: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(0, &mut old) } != 0 {
        bail!("no terminal to ask for a password on");
    }
    let mut quiet = old;
    quiet.c_lflag &= !libc::ECHO;
    unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &quiet) };
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &old) };
    println!();
    if read.context("reading a password")? == 0 {
        bail!("no password given");
    }
    while line.ends_with(['\n', '\r']) {
        line.pop();
    }
    Ok(Secret::new(line))
}
