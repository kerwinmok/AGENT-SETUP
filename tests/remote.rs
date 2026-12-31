//! Talks to the real server the way browsers would, also the ones that shouldn't get in.
//! Nothing here clicks or types, because that would happen on the PC that runs the tests.

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// SHA-256 of "ABCD2345", the code that these tests use.
const CODE_HASH: &str = "a00d76646eba91b057841554d5c8334f498dc592ed744bce404f21fe271cd36e";

const PASSWORD: &str = "correct horse 42";
/// Argon2 of that password.
const PASSWORD_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$/iVkkOwN1EwzBb0iyU7UNw$zEGBLYBvyBeFkyygcGe5Ro0DWTjp4CaKv7/4NXHrPgo";

struct Server {
    program: Child,
    home: PathBuf,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.program.kill();
        let _ = self.program.wait();
        let _ = fs::remove_dir_all(&self.home);
    }
}

struct Answer {
    status: u16,
    head: String,
    body: String,
}

impl Server {
    fn new() -> Server {
        // let Windows pick a free port, then give it to the server
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let home = env::temp_dir().join(format!("crew-remote-{}-{port}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        let until = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 600;
        let config = format!(
            r#"{{"pc": "test-pc", "remote": true, "pairing": {{"hash": "{CODE_HASH}", "until": {until}}}, "password": "{PASSWORD_HASH}"}}"#
        );
        fs::write(home.join("config.json"), config).unwrap();
        let program = Command::new(env!("CARGO_BIN_EXE_crew"))
            .args(["remote", "--here", "--port", &port.to_string()])
            .env("CREW_HOME", &home)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let server = Server { program, home, port };
        let start = Instant::now();
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(start.elapsed() < Duration::from_secs(10), "the server didn't start");
            sleep(Duration::from_millis(50));
        }
        server
    }

    fn ask(&self, first: &str, headers: &[String], body: &str) -> Answer {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let headers: String = headers.iter().map(|line| format!("{line}\r\n")).collect();
        write!(stream, "{first} HTTP/1.1\r\nHost: test-pc\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len())
            .unwrap();
        let mut bytes = Vec::new();
        if first.contains("/live") {
            // an open connection never ends, so read only the start of it
            let mut byte = [0];
            while !bytes.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() > 0 {
                bytes.push(byte[0]);
            }
        } else {
            stream.read_to_end(&mut bytes).unwrap();
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        Answer { status, head: head.into(), body: body.into() }
    }

    fn connect(&self, code: &str, origin: &str) -> Answer {
        let body = format!(r#"{{"code": "{code}", "name": "Phone"}}"#);
        self.ask("POST /connect", &[format!("Origin: {origin}")], &body)
    }

    /// Connect a device and return its cookie as a header.
    fn device(&self) -> String {
        let answer = self.connect("abcd 2345", "http://test-pc");
        assert_eq!(answer.status, 200);
        let line = answer.head.lines().find_map(|line| line.strip_prefix("Set-Cookie: ")).unwrap();
        assert!(line.contains("HttpOnly") && line.contains("SameSite=Strict"), "{line}");
        format!("Cookie: other=1; {}", line.split(';').next().unwrap())
    }

    fn config(&self) -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(self.home.join("config.json")).unwrap()).unwrap()
    }
}

fn upgrade(origin: &str) -> Vec<String> {
    let lines = ["Upgrade: websocket", "Connection: Upgrade", "Sec-WebSocket-Version: 13"];
    let mut lines: Vec<_> = lines.map(String::from).into();
    lines.push("Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==".into());
    lines.push(format!("Origin: {origin}"));
    lines
}

#[test]
fn strangers_only_get_the_empty_page() {
    let server = Server::new();
    assert_eq!(server.ask("GET /", &[], "").status, 200);
    assert_eq!(server.ask("GET /hello", &[], "").body, r#"{"crew":"test-pc"}"#);
    for wrong in ["", "Cookie: crew=", "Cookie: crew=GUESSED"] {
        let headers = [wrong.to_string()];
        let headers = if wrong.is_empty() { &[][..] } else { &headers[..] };
        assert_eq!(server.ask("GET /state", headers, "").status, 401);
        let live = [upgrade("http://test-pc"), headers.to_vec()].concat();
        assert_eq!(server.ask("GET /live", &live, "").status, 401);
    }
}

#[test]
fn a_code_connects_one_device() {
    let server = Server::new();
    let cookie = server.device();
    let state = server.ask("GET /state", std::slice::from_ref(&cookie), "");
    assert_eq!(state.status, 200);
    assert!(state.body.contains(r#""pc":"test-pc""#), "{}", state.body);
    // the code is used up, and the secret itself isn't written down
    assert_eq!(server.connect("ABCD2345", "http://test-pc").status, 403);
    let config = server.config();
    assert_eq!(config["devices"].as_array().unwrap().len(), 1);
    assert!(!config.to_string().contains(cookie.rsplit('=').next().unwrap()));
}

#[test]
fn the_password_connects_as_many_devices_as_you_like() {
    let server = Server::new();
    assert_eq!(server.connect(PASSWORD, "http://test-pc").status, 200);
    assert_eq!(server.connect(PASSWORD, "http://test-pc").status, 200);
    let config = server.config();
    assert_eq!(config["devices"].as_array().unwrap().len(), 2);
    assert!(!config["pairing"].is_null(), "the password must not use up the code");
}

#[test]
fn guessing_codes_ends_quickly() {
    let server = Server::new();
    for wrong in ["WRONG234", "", "correct horse", "CORRECT HORSE 42", "x"] {
        assert_eq!(server.connect(wrong, "http://test-pc").status, 403);
    }
    // now even the right ones have to wait
    assert_eq!(server.connect("ABCD2345", "http://test-pc").status, 429);
    assert_eq!(server.connect(PASSWORD, "http://test-pc").status, 429);
    assert!(server.config()["pairing"].is_null());
}

#[test]
fn other_websites_cant_use_your_connection() {
    let server = Server::new();
    assert_eq!(server.connect("ABCD2345", "http://evil.example").status, 403);
    let cookie = server.device();
    let from = |origin| [upgrade(origin), vec![cookie.clone()]].concat();
    assert_eq!(server.ask("GET /live", &from("http://evil.example"), "").status, 403);
    let good = server.ask("GET /live", &from("http://test-pc"), "");
    assert_eq!(good.status, 101);
    assert!(good.head.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="), "{}", good.head);
}

#[test]
fn removed_devices_are_cut_off() {
    let server = Server::new();
    let cookie = server.device();
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let headers = [upgrade("http://test-pc"), vec![cookie.clone()]].concat().join("\r\n");
    write!(stream, "GET /live HTTP/1.1\r\nHost: test-pc\r\n{headers}\r\n\r\n").unwrap();
    sleep(Duration::from_millis(500));
    let mut config = server.config();
    config["devices"] = serde_json::json!([]);
    fs::write(server.home.join("config.json"), config.to_string()).unwrap();
    // the open picture ends by itself, and new requests are refused
    let mut rest = Vec::new();
    let ended = stream.read_to_end(&mut rest);
    assert!(ended.is_ok() || ended.is_err_and(|error| error.kind() != std::io::ErrorKind::TimedOut));
    assert_eq!(server.ask("GET /state", &[cookie], "").status, 401);
}

#[test]
fn switching_it_off_stops_the_server() {
    let mut server = Server::new();
    let mut config = server.config();
    config["remote"] = serde_json::json!(false);
    fs::write(server.home.join("config.json"), config.to_string()).unwrap();
    let start = Instant::now();
    while server.program.try_wait().unwrap().is_none() {
        assert!(start.elapsed() < Duration::from_secs(10), "still running");
        sleep(Duration::from_millis(100));
    }
}
