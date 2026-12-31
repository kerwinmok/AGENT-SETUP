//! Seeing and using this PC from your phone or another PC, through a web page.
//!
//! The server only listens inside this PC, and Tailscale brings your devices to it (see
//! `tailscale.rs`). On top of that, every device must be connected once, with your password
//! or a code from the dashboard. It then keeps a long secret as a cookie. We only store that secret's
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

use argon2::password_hash::phc::PasswordHash;
use argon2::{Argon2, PasswordHasher, PasswordVerifier};
use image::codecs::jpeg::JpegEncoder;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tungstenite::handshake::derive_accept_key;
use tungstenite::protocol::{Role, WebSocketConfig};
use tungstenite::{Message, WebSocket};

use crate::board::{Problem, Result, fail, now, quiet};
use crate::local::{self, Device, Pairing};
use crate::screen::{self, Button, Camera, Screen};
use crate::tailscale::{self, Tailscale};
use crate::{awake, setup};

pub const PORT: u16 = 4747;
const PAGE: &str = include_str!("remote.html");
/// How long a code from the dashboard works.
const CODE_LASTS: u64 = 10 * 60;
/// After this many wrong tries, nobody may try for a while.
const WRONG_TRIES: u32 = 5;
const BLOCKED_FOR: u64 = 15 * 60;
pub const SHORTEST_PASSWORD: usize = 10;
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
    let pairing = Pairing { hash: hash(&code), until: now() + CODE_LASTS };
    local::edit(|config| config.pairing = Some(pairing))?;
    Ok(code)
}

/// People pick shorter passwords than a computer would, so this uses Argon2. It is slow on
/// purpose, which makes trying out millions of passwords take far too long.
pub fn set_password(password: &str) -> Result<()> {
    if password.chars().count() < SHORTEST_PASSWORD {
        return fail(format!("use at least {SHORTEST_PASSWORD} characters"));
    }
    let hash = Argon2::default()
        .hash_password(password.as_bytes())
        .map_err(|error| Problem::Other(format!("can't save the password: {error}")))?
        .to_string();
    local::edit(|config| config.password = Some(hash))
}

fn is_password(typed: &str, known: &str) -> bool {
    PasswordHash::new(known).is_ok_and(|known| Argon2::default().verify_password(typed.as_bytes(), &known).is_ok())
}

enum Welcome {
    /// The secret that the device keeps.
    Come(String),
    Wrong,
    /// Too many wrong tries.
    Later,
}

/// Trade a code or your password for a secret that the device keeps.
fn connect(typed: &str, name: &str) -> Result<Welcome> {
    let code: String = typed.to_uppercase().chars().filter(char::is_ascii_alphanumeric).collect();
    let token = secret(52)?;
    local::edit(|config| {
        if config.blocked_until > now() {
            return Welcome::Later;
        }
        let by_code = config.pairing.as_ref().is_some_and(|made| made.until > now() && made.hash == hash(&code));
        if !by_code && !config.password.as_ref().is_some_and(|known| is_password(typed, known)) {
            config.wrong += 1;
            if config.wrong >= WRONG_TRIES {
                config.wrong = 0;
                config.blocked_until = now() + BLOCKED_FOR;
                config.pairing = None;
            }
            return Welcome::Wrong;
        }
        config.wrong = 0;
        if by_code {
            config.pairing = None; // a code works once
        }
        let name: String = name.chars().filter(|letter| !letter.is_control()).take(40).collect();
        let name = if name.trim().is_empty() { "Device".into() } else { name.trim().to_string() };
        config.devices.push(Device { name, hash: hash(&token), added: now(), seen: now() });
        Welcome::Come(token)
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
                Welcome::Come(token) => {
                    let cookie = format!(
                        "Set-Cookie: crew={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={REMEMBER}\r\n"
                    );
                    reply(&mut stream, "200 OK", "application/json", &cookie, b"{}")
                }
                Welcome::Wrong => reply(&mut stream, "403 Forbidden", "application/json", "", b"{}"),
                Welcome::Later => reply(&mut stream, "429 Too Many Requests", "application/json", "", b"{}"),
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

// --- the live picture -------------------------------------------------------------------

/// What the page can ask for.
#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "lowercase")]
enum Wish {
    /// The last picture arrived, send the next one.
    Got,
    /// Which screen to show, and how many pixels wide the page can use.
    View { screen: usize, width: i32 },
    Move { x: f64, y: f64 },
    Press { button: u8, down: bool },
    Scroll { up: i32, right: i32 },
    Type { text: String },
    Key {
        name: String,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        alt: bool,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        win: bool,
    },
    /// Bring the Claude app to the front, for when it was closed or signed you out.
    Claude,
}

/// What the two threads of one connection share.
struct Viewer {
    screen: AtomicUsize,
    width: AtomicUsize,
    ready: AtomicBool,
    gone: AtomicBool,
    /// When the person last did something, in milliseconds since the start.
    touched: AtomicU64,
    start: Instant,
}

/// One thread carries out what the person does, the other one sends pictures.
fn live(stream: TcpStream, device: &str) -> Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(None)?;
    let viewer = Arc::new(Viewer {
        screen: AtomicUsize::new(0),
        width: AtomicUsize::new(1280),
        ready: AtomicBool::new(true),
        gone: AtomicBool::new(false),
        touched: AtomicU64::new(0),
        start: Instant::now(),
    });
    let (incoming, shared) = (stream.try_clone()?, viewer.clone());
    let hands = thread::spawn(move || {
        obey(incoming, &shared);
        shared.gone.store(true, Ordering::Relaxed);
    });
    let result = show(&stream, &viewer, device);
    let _ = stream.shutdown(Shutdown::Both); // wakes up the other thread too
    let _ = hands.join();
    result
}

fn obey(stream: TcpStream, viewer: &Viewer) {
    let limits = WebSocketConfig::default().max_message_size(Some(64 * 1024)).max_frame_size(Some(64 * 1024));
    let mut socket = WebSocket::from_raw_socket(stream, Role::Server, Some(limits));
    let mut held: Vec<Button> = Vec::new();
    while let Ok(message) = socket.read() {
        let Message::Text(text) = message else { continue };
        let Ok(wish) = serde_json::from_str::<Wish>(&text) else { continue };
        if !matches!(wish, Wish::Got | Wish::View { .. }) {
            if viewer.gone.load(Ordering::Relaxed) {
                break; // the device was just removed
            }
            viewer.touched.store(viewer.start.elapsed().as_millis() as u64, Ordering::Relaxed);
            awake::let_through();
        }
        match wish {
            Wish::Got => viewer.ready.store(true, Ordering::Relaxed),
            Wish::View { screen, width } => {
                viewer.screen.store(screen, Ordering::Relaxed);
                viewer.width.store(width.clamp(320, 7680) as usize, Ordering::Relaxed);
            }
            Wish::Move { x, y } => {
                if let Some((_, screen)) = chosen(&screen::screens(), viewer) {
                    screen::point_at(screen, x, y);
                }
            }
            Wish::Press { button, down } => {
                let button = [Button::Left, Button::Middle, Button::Right][usize::from(button.min(2))];
                held.retain(|other| *other != button);
                if down {
                    held.push(button);
                }
                screen::press(button, down);
            }
            Wish::Scroll { up, right } => screen::scroll(up.clamp(-2400, 2400), right.clamp(-2400, 2400)),
            Wish::Type { text } => screen::write(&text),
            Wish::Key { name, ctrl, alt, shift, win } => {
                screen::press_key(&name, ctrl, alt, shift, win);
            }
            Wish::Claude => {
                let _ = Command::new("explorer").arg("claude://").spawn();
            }
        }
    }
    for button in held {
        screen::press(button, false); // don't leave the PC with a stuck mouse button
    }
}

/// The screen that the person looks at, or the main one if that was unplugged.
fn chosen(screens: &[Screen], viewer: &Viewer) -> Option<(usize, Screen)> {
    let wanted = viewer.screen.load(Ordering::Relaxed);
    screens.get(wanted).map(|screen| (wanted, *screen)).or_else(|| screens.first().map(|screen| (0, *screen)))
}

fn show(stream: &TcpStream, viewer: &Viewer, device: &str) -> Result<()> {
    let mut socket = WebSocket::from_raw_socket(stream, Role::Server, None);
    let mut send = |message: Message| {
        socket.send(message).map_err(|error| Problem::Other(format!("the viewer left: {error}")))
    };
    let mut camera: Option<Camera> = None;
    let (mut last, mut told, mut told_mouse) = (Vec::new(), Value::Null, Value::Null);
    let mut changed_at = Instant::now();
    let (mut checked, mut noted) = (Instant::now(), None::<Instant>);
    while !viewer.gone.load(Ordering::Relaxed) {
        if checked.elapsed() > Duration::from_secs(2) {
            if !still_allowed(device) {
                break;
            }
            checked = Instant::now();
        }
        if noted.is_none_or(|time| time.elapsed() > Duration::from_secs(60)) {
            local::edit(|config| {
                for known in config.devices.iter_mut().filter(|known| known.hash == device) {
                    known.seen = now();
                }
            })?;
            noted = Some(Instant::now());
        }
        let screens = screen::screens();
        let picked = chosen(&screens, viewer);
        let locked = screen::is_locked() || picked.is_none();
        let sizes: Vec<_> = screens.iter().map(|screen| [screen.width, screen.height]).collect();
        let news = json!({"locked": locked, "screens": sizes, "screen": picked.map_or(0, |(number, _)| number)});
        if news != told {
            send(Message::text(news.to_string()))?;
            told = news;
            last.clear();
        }
        if let Some((_, screen)) = picked.filter(|_| !locked) {
            let (x, y) = screen::mouse();
            let part = |at: i32, start: i32, length: i32| f64::from(at - start) / f64::from(length.max(1));
            let mouse = json!({"mouse": [part(x, screen.x, screen.width), part(y, screen.y, screen.height)]});
            if mouse != told_mouse {
                send(Message::text(mouse.to_string()))?;
                told_mouse = mouse;
            }
            if viewer.ready.load(Ordering::Relaxed) {
                let width = screen.width.min(viewer.width.load(Ordering::Relaxed) as i32);
                let size = (width, (screen.height * width / screen.width.max(1)).max(1));
                if camera.as_ref().is_none_or(|camera| camera.size() != size) {
                    camera = Camera::new(size.0, size.1);
                    last.clear();
                }
                let pixels = camera.as_mut().and_then(|camera| camera.shoot(screen)).unwrap_or_default();
                if !pixels.is_empty() && pixels != last {
                    viewer.ready.store(false, Ordering::Relaxed);
                    send(Message::binary(shrink(pixels, size)?))?;
                    last.clear();
                    last.extend_from_slice(pixels);
                    changed_at = Instant::now();
                }
            }
        }
        // look often while something happens, and rarely while nothing does
        let since_touch =
            (viewer.start.elapsed().as_millis() as u64).saturating_sub(viewer.touched.load(Ordering::Relaxed));
        let busy = since_touch < 2000 || changed_at.elapsed() < Duration::from_secs(1);
        sleep(Duration::from_millis(if busy { 30 } else { 150 }));
    }
    Ok(())
}

/// Turn a picture into a JPEG.
fn shrink(pixels: &[u8], (width, height): (i32, i32)) -> Result<Vec<u8>> {
    let colors: Vec<u8> = pixels.as_chunks::<4>().0.iter().flat_map(|pixel| [pixel[2], pixel[1], pixel[0]]).collect();
    let mut file = Vec::new();
    JpegEncoder::new_with_quality(&mut file, 72)
        .encode(&colors, width as u32, height as u32, image::ExtendedColorType::Rgb8)
        .map_err(|error| Problem::Other(format!("can't pack the picture: {error}")))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_long_and_never_the_same() {
        let (one, two) = (secret(52).unwrap(), secret(52).unwrap());
        assert_eq!(one.len(), 52);
        assert_ne!(one, two);
        assert!(one.chars().all(|letter| !"01IO".contains(letter)));
        assert_eq!(hash("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn only_our_own_page_may_act() {
        let request = |origin: &str, host: &str| Request {
            method: "POST".into(),
            path: "/connect".into(),
            headers: vec![("origin".into(), origin.into()), ("host".into(), host.into())],
            body: Vec::new(),
        };
        assert!(request("http://yoga.tail1.ts.net", "yoga.tail1.ts.net").is_from_our_page());
        assert!(!request("http://evil.example", "yoga.tail1.ts.net").is_from_our_page());
        assert!(!request("", "").is_from_our_page());
    }
}
