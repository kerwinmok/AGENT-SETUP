//! Seeing and using this PC from your phone or another PC, through a web page.
//!
//! The server only listens inside this PC, and Tailscale brings your devices to it (see
//! `tailscale.rs`). On top of that, every device must be connected once with a code from
//! the dashboard. It then keeps a long secret as a cookie. We only store that secret's
//! hash (a fingerprint that can't be turned back), so a leaked settings file lets nobody in.

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tungstenite::handshake::derive_accept_key;
use tungstenite::protocol::{Role, WebSocketConfig};
use tungstenite::{Message, WebSocket};

use crate::board::{Problem, Result, now, quiet};
use crate::local::{self, Device, Pairing};
use crate::screen::{self, Button, Camera, Screen};
use crate::tailscale::{self, Tailscale};
use crate::{awake, setup};

pub const PORT: u16 = 4747;
const PAGE: &str = include_str!("remote.html");
/// How long a code from the dashboard works.
const CODE_LASTS: u64 = 10 * 60;
const WRONG_CODES: u32 = 5;
/// A year, in seconds.
const REMEMBER: u64 = 365 * 24 * 3600;
const CONNECTIONS: usize = 24;

// --- switching it on and off ------------------------------------------------------------

/// Let your devices in, now and after every restart of this PC.
pub fn turn_on() -> Result<()> {
    tailscale::share(PORT)?;
    local::edit(|config| config.remote = true)?;
    setup::start_with_windows(true)?;
    start()
}

pub fn turn_off() -> Result<()> {
    local::edit(|config| {
        config.remote = false; // the server sees this and stops
        config.pairing = None;
    })?;
    setup::start_with_windows(false)?;
    tailscale::stop_sharing()
}

/// Start the server as a program of its own, so it stays when the dashboard is closed.
pub fn start() -> Result<()> {
    quiet(Command::new(env::current_exe()?).args(["remote", "--here"])).spawn()?;
    Ok(())
}

pub fn is_running() -> bool {
    TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, PORT).into(), Duration::from_millis(300)).is_ok()
}

// --- connecting a device ----------------------------------------------------------------

fn hash(secret: &str) -> String {
    Sha256::digest(secret).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Letters and digits that can't be mistaken for each other. 32 of them, so 5 bits each.
fn secret(length: usize) -> Result<String> {
    const LETTERS: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    let mut bytes = vec![0; length];
    getrandom::fill(&mut bytes).map_err(|error| Problem::Other(format!("no random numbers: {error}")))?;
    Ok(bytes.iter().map(|byte| LETTERS[usize::from(byte % 32)] as char).collect())
}

/// Make a code that connects one device.
pub fn new_code() -> Result<String> {
    let code = secret(8)?;
    let pairing = Pairing { hash: hash(&code), until: now() + CODE_LASTS, wrong: 0 };
    local::edit(|config| config.pairing = Some(pairing))?;
    Ok(code)
}

/// Trade a code for a secret that the device keeps. None if the code is wrong.
fn connect(code: &str, name: &str) -> Result<Option<String>> {
    let code: String = code.to_uppercase().chars().filter(char::is_ascii_alphanumeric).collect();
    let token = secret(52)?;
    local::edit(|config| {
        let pairing = config.pairing.as_mut().filter(|pairing| pairing.until > now())?;
        if pairing.hash != hash(&code) {
            pairing.wrong += 1;
            if pairing.wrong >= WRONG_CODES {
                config.pairing = None; // guessing is over, the dashboard must make a new one
            }
            return None;
        }
        config.pairing = None;
        let name: String = name.chars().filter(|letter| !letter.is_control()).take(40).collect();
        let name = if name.trim().is_empty() { "Device".into() } else { name.trim().to_string() };
        config.devices.push(Device { name, hash: hash(&token), added: now(), seen: now() });
        Some(token)
    })
}

/// The fingerprint of the device that sent this, if it is connected and we are switched on.
fn allowed(token: &str) -> Option<String> {
    let hash = hash(token);
    still_allowed(&hash).then_some(hash)
}

fn still_allowed(hash: &str) -> bool {
    local::load().is_ok_and(|config| config.remote && config.devices.iter().any(|device| device.hash == hash))
}

