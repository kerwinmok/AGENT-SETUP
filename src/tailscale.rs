//! Tailscale: a private network between your own devices, wherever they are.
//!
//! Our server only listens inside this PC. Tailscale passes on what your other devices
//! send, encrypted, so no port is opened to the internet or to the wifi you're on.

use std::env;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::board::{Result, fail, quiet};

/// Tests set CREW_TAILSCALE to a program that only pretends.
fn program() -> PathBuf {
    if let Some(pretend) = env::var_os("CREW_TAILSCALE") {
        return pretend.into();
    }
    let programs = env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    Path::new(&programs).join(r"Tailscale\tailscale.exe")
}

#[derive(Clone, PartialEq, Debug, Default)]
pub enum Tailscale {
    #[default]
    Missing,
    /// Installed, but not signed in or switched off.
    Off,
    On {
        /// Like home-pc.tail1234.ts.net
        address: String,
        others: Vec<Device>,
    },
}

/// Another device of yours that is on right now.
#[derive(Clone, PartialEq, Debug, Serialize)]
pub struct Device {
    pub name: String,
    pub address: String,
}

pub fn look() -> Tailscale {
    if !program().exists() {
        return Tailscale::Missing;
    }
    match run(&["status", "--json"]) {
        Ok(text) => understand(&text),
        Err(_) => Tailscale::Off,
    }
}

fn understand(text: &str) -> Tailscale {
    let status: Value = serde_json::from_str(text).unwrap_or_default();
    let address = |device: &Value| device["DNSName"].as_str().unwrap_or_default().trim_end_matches('.').to_string();
    let own = address(&status["Self"]);
    if status["BackendState"] != "Running" || own.is_empty() {
        return Tailscale::Off;
    }
    let others = status["Peer"].as_object().into_iter().flat_map(|peers| peers.values());
    let mut others: Vec<_> = others
        .filter(|device| device["Online"] == true && device["OS"] == "windows")
        // a device that a friend shared with you isn't one of your PCs
        .filter(|device| device["UserID"] == status["Self"]["UserID"])
        .map(|device| Device {
            name: device["HostName"].as_str().unwrap_or_default().to_string(),
            address: address(device),
        })
        .filter(|device| !device.address.is_empty())
        .collect();
    others.sort_by(|a, b| a.name.cmp(&b.name));
    Tailscale::On { address: own, others }
}

/// Open the sign-in page in the browser. Doesn't wait until you're done.
pub fn sign_in() -> Result<()> {
    let mut child = quiet(Command::new(program()).arg("up")).stdin(Stdio::null()).stderr(Stdio::piped()).spawn()?;
    let lines = BufReader::new(child.stderr.take().expect("we asked for a pipe")).lines();
    thread::spawn(move || {
        // Tailscale only prints the address of that page
        for line in lines.map_while(|line| line.ok()) {
            if let Some(address) = line.split_whitespace().find(|word| word.starts_with("https://")) {
                let _ = Command::new("explorer").arg(address).spawn();
            }
        }
        let _ = child.wait();
    });
    Ok(())
}

/// Let your other devices reach the server on this port. Tailscale remembers it.
pub fn share(port: u16) -> Result<()> {
    run(&["serve", "--bg", "--http=80", &format!("http://127.0.0.1:{port}")]).map(drop)
}

pub fn stop_sharing() -> Result<()> {
    run(&["serve", "--http=80", "off"]).map(drop)
}

/// Run a command, but give up after a while: Tailscale may wait for an answer in a browser.
fn run(args: &[&str]) -> Result<String> {
    let mut child =
        quiet(Command::new(program()).args(args)).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    // read while it runs, because it would stop and wait once the pipe is full
    fn reader(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<String> {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).trim().to_string()
        })
    }
    let out = reader(child.stdout.take().expect("we asked for a pipe"));
    let err = reader(child.stderr.take().expect("we asked for a pipe"));
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if start.elapsed() > Duration::from_secs(15) {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(50));
    };
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    if status.is_some_and(|status| status.success()) {
        return Ok(out);
    }
    let said = [err, out].into_iter().find(|text| !text.is_empty()).unwrap_or_else(|| "no answer".into());
    fail(format!("Tailscale: {said}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_your_own_pcs_that_are_on() {
        let text = r#"{"BackendState": "Running",
            "Self": {"HostName": "yoga", "DNSName": "yoga.tail1.ts.net.", "UserID": 1},
            "Peer": {
                "a": {"HostName": "home-pc", "DNSName": "home-pc.tail1.ts.net.", "OS": "windows", "Online": true, "UserID": 1},
                "b": {"HostName": "off-pc", "DNSName": "off-pc.tail1.ts.net.", "OS": "windows", "Online": false, "UserID": 1},
                "c": {"HostName": "phone", "DNSName": "phone.tail1.ts.net.", "OS": "iOS", "Online": true, "UserID": 1},
                "d": {"HostName": "friend", "DNSName": "friend.tail2.ts.net.", "OS": "windows", "Online": true, "UserID": 2}
            }}"#;
        let home = Device { name: "home-pc".into(), address: "home-pc.tail1.ts.net".into() };
        assert_eq!(understand(text), Tailscale::On { address: "yoga.tail1.ts.net".into(), others: vec![home] });
    }

    #[test]
    fn signed_out_or_strange_answers_count_as_off() {
        assert_eq!(understand(r#"{"BackendState": "NeedsLogin", "Self": {"DNSName": ""}}"#), Tailscale::Off);
        assert_eq!(understand(r#"{"BackendState": "Running", "Self": {}, "Peer": null}"#), Tailscale::Off);
        assert_eq!(understand("oops"), Tailscale::Off);
    }
}
