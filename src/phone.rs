//! The part of the dashboard that connects your phone and other PCs to this one.
//!
//! The password and the codes are only made here, on purpose. There is no command for it,
//! so they never end up in an agent's chat.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use eframe::egui::{self, Color32, Rect, RichText, Sense, TextEdit, Ui, pos2, vec2};
use qrcode::{Color, QrCode};

use crate::app::{DIM, GREEN, LINE, RED, card};
use crate::board::{Result, age, now};
use crate::local::{self, Device};
use crate::remote;
use crate::tailscale::{self, Tailscale};

const DOWNLOAD: &str = "https://tailscale.com/download";

enum Order {
    SignIn,
    Switch(bool),
    NewCode,
    Password(String),
    /// Remove the device with this fingerprint.
    Forget(String),
}

#[derive(Default, Clone)]
struct Found {
    looked: bool,
    tailscale: Tailscale,
    on: bool,
    running: bool,
    devices: Vec<Device>,
    has_password: bool,
    /// The code, until when it works, and the dark squares of its picture, row by row.
    code: Option<(String, u64, QrPicture)>,
    busy: bool,
    problem: String,
}

#[derive(Clone)]
struct QrPicture {
    width: usize,
    dark: Vec<bool>,
}

pub struct Phone {
    open: bool,
    password: String,
    found: Arc<Mutex<Found>>,
    orders: Sender<Order>,
}

impl Phone {
    /// Tailscale can be slow to answer, so a thread of its own talks to it.
    pub fn new(window: &egui::Context, open: bool) -> Phone {
        let found = Arc::new(Mutex::new(Found::default()));
        let (orders, inbox) = channel();
        let (shared, window) = (found.clone(), window.clone());
        thread::spawn(move || look_after(&inbox, &shared, &window));
        Phone { open, password: String::new(), found, orders }
    }

    pub fn button(&mut self, ui: &mut Ui) {
        let on = self.found.lock().expect("the phone thread is alive").on;
        let text = RichText::new("Remote control").color(if on { GREEN } else { ui.visuals().text_color() });
        if ui.button(text).on_hover_text("See and use this PC from your phone or another PC").clicked() {
            self.open = !self.open;
        }
    }

    pub fn panel(&mut self, ui: &mut Ui) {
        if !self.open {
            return;
        }
        let found = self.found.lock().expect("the phone thread is alive").clone();
        card(ui, if found.on { GREEN } else { LINE }, |ui| {
            if !found.problem.is_empty() {
                ui.label(RichText::new(&found.problem).color(RED));
                // Tailscale sometimes wants you to allow something on its website first
                let link = found.problem.split_whitespace().find(|word| word.starts_with("https://login.tailscale.com/"));
                if let Some(link) = link.filter(|_| ui.button("Open Tailscale's website").clicked()) {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(link));
                }
            }
            match &found.tailscale {
                _ if !found.looked => {
                    ui.label("Loading...");
                }
                Tailscale::Missing => {
                    ui.label("This needs Tailscale, a free app that connects your own devices privately.");
                    ui.label("Install it here and on your phone, and sign in with the same account on both.");
                    if ui.button("Get Tailscale").clicked() {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(DOWNLOAD));
                    }
                }
                Tailscale::Off => {
                    ui.label("Tailscale isn't connected yet. Sign in with the same account as on your other devices.");
                    if ui.add_enabled(!found.busy, egui::Button::new("Sign in")).clicked() {
                        self.send(Order::SignIn);
                    }
                }
                Tailscale::On { address, .. } => self.connected(ui, &found, address),
            }
        });
    }

    fn connected(&mut self, ui: &mut Ui, found: &Found, address: &str) {
        let mut on = found.on;
        let switch = egui::Checkbox::new(&mut on, "Let my devices see and use this PC");
        if ui.add_enabled(!found.busy, switch).changed() {
            self.send(Order::Switch(on));
        }
        if !found.on {
            ui.label(RichText::new("While this is on, the PC doesn't go to sleep by itself.").color(DIM));
            return;
        }
        if !found.running {
            ui.label(RichText::new("Starting...").color(DIM));
        }
        ui.horizontal(|ui| {
            ui.label("On any of your devices, open");
            ui.add(egui::Label::new(RichText::new(format!("http://{address}")).strong()).selectable(true));
            ui.label(if found.has_password { "and type your password." } else { "and type the password you choose here:" });
        });
        ui.horizontal(|ui| {
            let hint = if found.has_password { "New password" } else { "Password, the same on all your PCs" };
            ui.add(TextEdit::singleline(&mut self.password).password(true).hint_text(hint).desired_width(280.0));
            let long_enough = self.password.chars().count() >= remote::SHORTEST_PASSWORD;
            let save = ui.add_enabled(long_enough && !found.busy, egui::Button::new("Save"));
            if save.on_disabled_hover_text("Use at least 10 characters").clicked() {
                let password = std::mem::take(&mut self.password); // empties the box too
                self.send(Order::Password(password));
            }
            ui.label(RichText::new(if found.has_password { "Password is set" } else { "At least 10 characters" }).color(DIM));
        });
        ui.horizontal_top(|ui| {
            if let Some((code, until, picture)) = found.code.as_ref().filter(|(_, until, _)| *until > now()) {
                draw(ui, picture);
                ui.vertical(|ui| {
                    ui.label("Scan this with your phone's camera, or type this code instead of the password:");
                    ui.label(RichText::new(format!("{} {}", &code[..4], &code[4..])).size(26.0).monospace());
                    let left = until.saturating_sub(now()).div_ceil(60);
                    ui.label(RichText::new(format!("Works once, for {left} more min")).color(DIM));
                });
            } else if ui.button("Show a code for my phone").clicked() {
                self.send(Order::NewCode);
            }
        });
        for device in &found.devices {
            ui.horizontal(|ui| {
                let fresh = now().saturating_sub(device.seen) < 90;
                let seen = if fresh { "active".into() } else { format!("{} ago", age(device.seen)) };
                ui.label(&device.name);
                ui.label(RichText::new(seen).color(if fresh { GREEN } else { DIM }));
                if ui.small_button("Remove").clicked() {
                    self.send(Order::Forget(device.hash.clone()));
                }
            });
        }
    }

    fn send(&self, order: Order) {
        self.found.lock().expect("the phone thread is alive").busy = true;
        self.orders.send(order).expect("the phone thread is alive");
    }
}

fn look_after(inbox: &Receiver<Order>, shared: &Mutex<Found>, window: &egui::Context) {
    // the server normally starts with Windows, but it may have been closed
    if local::load().is_ok_and(|config| config.remote) && !remote::is_running() {
        let _ = remote::start();
    }
    loop {
        let (tailscale, running) = (tailscale::look(), remote::is_running());
        let config = local::load().unwrap_or_default();
        {
            let mut found = shared.lock().expect("the window thread is alive");
            found.looked = true;
            found.tailscale = tailscale.clone();
            found.running = running;
            found.on = config.remote;
            found.devices = config.devices;
            found.has_password = config.password.is_some();
            if config.pairing.is_none() {
                found.code = None; // it was used
            }
        }
        window.request_repaint();
        let Ok(order) = inbox.recv_timeout(Duration::from_secs(3)) else { continue };
        let result = carry_out(order, &tailscale);
        let mut found = shared.lock().expect("the window thread is alive");
        found.busy = false;
        match result {
            Ok(code) => {
                found.problem.clear();
                found.code = code.or(found.code.take());
            }
            Err(problem) => found.problem = problem.to_string(),
        }
    }
}

fn carry_out(order: Order, tailscale: &Tailscale) -> Result<Option<(String, u64, QrPicture)>> {
    match order {
        Order::SignIn => tailscale::sign_in()?,
        Order::Password(password) => remote::set_password(&password)?,
        Order::Switch(true) => remote::turn_on()?,
        Order::Switch(false) => remote::turn_off()?,
        Order::Forget(hash) => local::edit(|config| config.devices.retain(|device| device.hash != hash))?,
        Order::NewCode => {
            let Tailscale::On { address, .. } = tailscale else { return Ok(None) };
            let code = remote::new_code()?;
            let until = local::load()?.pairing.map_or(0, |pairing| pairing.until);
            // the part after # stays in the browser, it is never sent along
            let picture = QrCode::new(format!("http://{address}/#{code}")).expect("a short text fits");
            let dark = picture.to_colors().iter().map(|color| *color == Color::Dark).collect();
            return Ok(Some((code, until, QrPicture { width: picture.width(), dark })));
        }
    }
    Ok(None)
}

fn draw(ui: &mut Ui, picture: &QrPicture) {
    let (dot, edge) = (4.0, 16.0); // cameras need a white edge around it
    let side = picture.width as f32 * dot + 2.0 * edge;
    let (area, _) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
    ui.painter().rect_filled(area, 4.0, Color32::WHITE);
    for (number, _) in picture.dark.iter().enumerate().filter(|(_, dark)| **dark) {
        let (column, row) = ((number % picture.width) as f32, (number / picture.width) as f32);
        let corner = area.min + vec2(edge + column * dot, edge + row * dot);
        ui.painter().rect_filled(Rect::from_min_size(pos2(corner.x, corner.y), vec2(dot, dot)), 0.0, Color32::BLACK);
    }
}
