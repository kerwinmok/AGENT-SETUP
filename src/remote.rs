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

// --- the server -------------------------------------------------------------------------

/// Run until crew is switched off or replaced by a newer version.
pub fn serve(port: u16) -> Result<()> {
    screen::use_real_pixels();
    awake::keep(true, false); // a sleeping PC can't be reached
    let began = Instant::now();
    let listener = loop {
        match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(listener) => break listener,
            Err(_) if began.elapsed() < Duration::from_secs(8) => sleep(Duration::from_millis(500)),
            Err(_) => return Ok(()), // another one is already running
        }
    };
    let others = Arc::new(Mutex::new(Vec::new()));
    let list = others.clone();
    thread::spawn(move || accept(&listener, &list));
    let program = env::current_exe()?;
    let changed = || fs::metadata(&program).and_then(|file| file.modified()).ok();
    let installed = changed();
    for round in 0_u64.. {
        if !local::load().is_ok_and(|config| config.remote) {
            break;
        }
        if changed().is_some_and(|time| Some(time) != installed) {
            sleep(Duration::from_secs(1)); // let the installer finish
            start()?;
            break;
        }
        if round.is_multiple_of(15)
            && let Tailscale::On { others: found, .. } = tailscale::look()
        {
            *others.lock().expect("no thread panics") = found;
        }
        sleep(Duration::from_secs(2));
    }
    Ok(())
}

fn accept(listener: &TcpListener, others: &Arc<Mutex<Vec<tailscale::Device>>>) {
    static OPEN: AtomicUsize = AtomicUsize::new(0);
    for stream in listener.incoming().flatten() {
        if OPEN.load(Ordering::Relaxed) >= CONNECTIONS {
            continue; // hangs up
        }
        OPEN.fetch_add(1, Ordering::Relaxed);
        let others = others.clone();
        thread::spawn(move || {
            let _ = answer(stream, &others); // the other side hanging up is normal
            OPEN.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

struct Request {
    method: String,
    path: String,
    /// Names in lower case.
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    /// Read one HTTP request. None if it is broken or far too big.
    fn read(stream: &mut TcpStream) -> std::io::Result<Option<Request>> {
        const LIMIT: usize = 16 * 1024;
        let mut bytes = Vec::new();
        let mut part = [0; 2048];
        let end = loop {
            if let Some(end) = bytes.windows(4).position(|four| four == b"\r\n\r\n") {
                break end;
            }
            let count = stream.read(&mut part)?;
            if count == 0 || bytes.len() > LIMIT {
                return Ok(None);
            }
            bytes.extend_from_slice(&part[..count]);
        };
        let mut body = bytes.split_off(end + 4);
        let head = String::from_utf8_lossy(&bytes).into_owned();
        let mut lines = head.lines();
        let mut first = lines.next().unwrap_or_default().split(' ');
        let (method, path) = (first.next().unwrap_or_default(), first.next().unwrap_or_default());
        let headers = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
            .collect();
        let mut request =
            Request { method: method.into(), path: path.into(), headers, body: Vec::new() };
        let length: usize = request.header("content-length").parse().unwrap_or(0);
        if length > LIMIT {
            return Ok(None);
        }
        while body.len() < length {
            let count = stream.read(&mut part)?;
            if count == 0 {
                return Ok(None);
            }
            body.extend_from_slice(&part[..count]);
        }
        body.truncate(length);
        request.body = body;
        Ok(Some(request))
    }

    fn header(&self, name: &str) -> &str {
        self.headers.iter().find(|(known, _)| known == name).map_or("", |(_, value)| value)
    }

    fn token(&self) -> &str {
        let cookies = self.header("cookie").split(';');
        cookies.filter_map(|cookie| cookie.trim().strip_prefix("crew=")).next().unwrap_or_default()
    }

    /// Browsers say which site a request comes from. Another site must not act in your name.
    fn is_from_our_page(&self) -> bool {
        let site = self.header("origin").trim_start_matches("http://").trim_start_matches("https://");
        !site.is_empty() && site == self.header("host")
    }
}

fn answer(mut stream: TcpStream, others: &Mutex<Vec<tailscale::Device>>) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let Some(request) = Request::read(&mut stream)? else { return Ok(()) };
    let device = allowed(request.token());
    match (request.method.as_str(), request.path.as_str(), device) {
        ("GET", "/", _) => {
            // the page may only run its own code and only talk to crew
            let rules = "Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; \
                         style-src 'unsafe-inline'; img-src blob: data:; connect-src 'self' http: ws:; \
                         frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\n";
            reply(&mut stream, "200 OK", "text/html; charset=utf-8", rules, PAGE.as_bytes())
        }
        // your other PCs' pages ask this to find out which PCs run crew
        ("GET", "/hello", _) => {
            let text = json!({"crew": local::load()?.pc}).to_string();
            reply(&mut stream, "200 OK", "application/json", "Access-Control-Allow-Origin: *\r\n", text.as_bytes())
        }
        ("POST", "/connect", _) if request.is_from_our_page() => {
            let wish: Value = serde_json::from_slice(&request.body).unwrap_or_default();
            let text = |key: &str| wish[key].as_str().unwrap_or_default().to_string();
            match connect(&text("code"), &text("name"))? {
                Some(token) => {
                    let cookie = format!(
                        "Set-Cookie: crew={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={REMEMBER}\r\n"
                    );
                    reply(&mut stream, "200 OK", "application/json", &cookie, b"{}")
                }
                None => reply(&mut stream, "403 Forbidden", "application/json", "", b"{}"),
            }
        }
        ("GET", "/state", Some(_)) => {
            let config = local::load()?;
            let waiting: Vec<_> = config.waiting_now().map(|item| json!({"where": item.place, "text": item.text})).collect();
            let others = others.lock().expect("no thread panics").clone();
            let text = json!({"pc": config.pc, "waiting": waiting, "pcs": others}).to_string();
            reply(&mut stream, "200 OK", "application/json", "", text.as_bytes())
        }
        ("GET", "/live", Some(device)) if request.is_from_our_page() => {
            let key = derive_accept_key(request.header("sec-websocket-key").as_bytes());
            let head = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {key}\r\n\r\n"
            );
            stream.write_all(head.as_bytes())?;
            live(stream, &device)
        }
        ("GET", "/live", Some(_)) => reply(&mut stream, "403 Forbidden", "text/plain", "", b"Not allowed"),
        ("GET", "/state" | "/live", None) => reply(&mut stream, "401 Unauthorized", "application/json", "", b"{}"),
        ("GET", _, _) => reply(&mut stream, "404 Not Found", "text/plain", "", b"Nothing here"),
        _ => reply(&mut stream, "403 Forbidden", "text/plain", "", b"Not allowed"),
    }
}

fn reply(stream: &mut TcpStream, status: &str, kind: &str, more: &str, body: &[u8]) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n{more}\r\n",
        body.len()
    );
    stream.write_all(&[head.as_bytes(), body].concat())?;
    Ok(())
}

