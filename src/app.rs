//! The dashboard window: who is doing what, on which PC.
//!
//! Two threads work here. The window thread draws and must never wait, or the window
//! would freeze. A second thread talks to GitHub. The window sends it orders through a
//! channel (a queue between threads) and reads its results from shared memory.

use std::collections::BTreeMap;
use std::env;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use eframe::egui::{
    self, Align, Button, CentralPanel, Color32, CornerRadius, Frame, Layout, Margin, Panel, RichText,
    ScrollArea, Stroke, TextEdit, Ui, vec2,
};

use crate::board::{Board, Problem, Result, State, Task, age, now, quiet, read};
use crate::phone::Phone;
use crate::{awake, local, work};

const REFRESH: Duration = Duration::from_secs(15);

const BACK: Color32 = Color32::from_rgb(20, 23, 26);
const CARD: Color32 = Color32::from_rgb(31, 35, 39);
pub const LINE: Color32 = Color32::from_rgb(52, 58, 64);
const TEXT: Color32 = Color32::from_rgb(226, 229, 232);
pub const DIM: Color32 = Color32::from_rgb(145, 153, 161);
pub const GREEN: Color32 = Color32::from_rgb(98, 190, 120);
const AMBER: Color32 = Color32::from_rgb(224, 168, 74);
pub const RED: Color32 = Color32::from_rgb(226, 104, 92);

/// What the window can ask the GitHub thread to do.
enum Order {
    Add { repo: String, title: String, files: Vec<String>, after: Vec<u32>, notes: String },
    Say { repo: String, text: String },
    Free { repo: String, id: u32 },
    Delete { repo: String, id: u32 },
    Sync { repo: String },
}

/// What the GitHub thread found out.
#[derive(Default)]
struct Found {
    boards: BTreeMap<String, std::result::Result<Board, String>>,
    notice: String,
    failed: bool,
    checked: u64,
}

/// Open the window. Without `here`, start a second process for it, so that the console
/// window it was started from can close.
///
/// With `remote`, the remote control panel is open from the start.
pub fn open(here: bool, remote: bool) -> Result<()> {
    if !here {
        let more: &[&str] = if remote { &["--remote"] } else { &[] };
        quiet(Command::new(env::current_exe()?).args(["app", "--here"]).args(more)).spawn()?;
        return Ok(());
    }
    let pc = local::load()?.pc;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1080.0, 720.0]).with_min_inner_size([720.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native("Crew", options, Box::new(move |creation| {
        style(&creation.egui_ctx);
        awake::keep(true, false);
        let found = Arc::new(Mutex::new(Found::default()));
        let (orders, inbox) = channel();
        let (shared, window) = (found.clone(), creation.egui_ctx.clone());
        thread::spawn(move || talk_to_github(&inbox, &shared, &window));
        Ok(Box::new(Dashboard {
            pc,
            found,
            orders,
            game: String::new(),
            form: Form::default(),
            message: String::new(),
            awake: true,
            problem: String::new(),
            phone: Phone::new(&creation.egui_ctx, remote),
        }))
    }))
    .map_err(|error| Problem::Other(format!("can't open the window: {error}")))
}

fn style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.visuals.panel_fill = BACK;
        style.visuals.extreme_bg_color = Color32::from_rgb(14, 16, 18); // text boxes
        style.visuals.override_text_color = Some(TEXT);
        style.spacing.item_spacing = vec2(8.0, 8.0);
        style.spacing.button_padding = vec2(10.0, 5.0);
        for font in style.text_styles.values_mut() {
            font.size *= 1.1;
        }
    });
}

// --- the GitHub thread ----------------------------------------------------------------

fn talk_to_github(inbox: &Receiver<Order>, shared: &Mutex<Found>, window: &egui::Context) {
    loop {
        // GitHub is slow, so the lock is only held while copying results over
        let repos = local::load().map(|config| config.repos).unwrap_or_default();
        let mut boards = BTreeMap::new();
        for repo in repos {
            if !Path::new(&repo).exists() {
                continue; // the game's folder was deleted or moved
            }
            let board = read(Path::new(&repo)).map(|(board, _)| board).map_err(|problem| problem.to_string());
            boards.insert(repo, board);
        }
        {
            let mut found = shared.lock().expect("the window thread is alive");
            found.boards = boards;
            found.checked = now();
        }
        window.request_repaint();
        // wait for an order, but look again after a while even if none comes
        if let Ok(order) = inbox.recv_timeout(REFRESH) {
            let result = carry_out(order);
            let mut found = shared.lock().expect("the window thread is alive");
            found.failed = result.is_err();
            found.notice = result.unwrap_or_else(|problem| problem.to_string());
        }
    }
}

fn carry_out(order: Order) -> Result<String> {
    match order {
        Order::Add { repo, title, files, after, notes } => {
            let (id, clashes) = work::add(Path::new(&repo), &title, &files, &after, &notes)?;
            Ok(if clashes.is_empty() {
                format!("Added #{id}")
            } else {
                format!("Added #{id}. It shares files with {} other task(s), so it runs before or after them.", clashes.len())
            })
        }
        Order::Say { repo, text } => work::say(Path::new(&repo), &text, "all").map(|()| "Message sent".into()),
        Order::Free { repo, id } => {
            work::give_back(Path::new(&repo), id, None).map(|pc| format!("Took #{id} back from {pc}"))
        }
        Order::Delete { repo, id } => work::delete(Path::new(&repo), id).map(|()| format!("Deleted #{id}")),
        Order::Sync { repo } => work::sync(Path::new(&repo)).map(|last| format!("Up to date: {last}")),
    }
}

// --- the window -------------------------------------------------------------------------

struct Dashboard {
    pc: String,
    found: Arc<Mutex<Found>>,
    orders: Sender<Order>,
    /// Folder of the game on screen.
    game: String,
    form: Form,
    message: String,
    /// Whether this PC is kept from sleeping while the window is open.
    awake: bool,
    /// Why the black screen didn't start.
    problem: String,
    phone: Phone,
}

#[derive(Default)]
struct Form {
    open: bool,
    title: String,
    files: String,
    after: String,
    notes: String,
}

impl eframe::App for Dashboard {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let shared = self.found.clone();
        let found = shared.lock().expect("the GitHub thread is alive");
        if !found.boards.contains_key(&self.game) {
            self.game = found.boards.keys().next().cloned().unwrap_or_default();
        }
        Panel::top("top").frame(Frame::new().fill(BACK).inner_margin(14)).show(ui, |ui| self.top(ui, &found));
        match found.boards.get(&self.game) {
            Some(Ok(board)) => {
                Panel::right("messages")
                    .default_size(300.0)
                    .frame(Frame::new().fill(BACK).inner_margin(14))
                    .show(ui, |ui| self.messages(ui, board));
                CentralPanel::default().frame(Frame::new().fill(BACK).inner_margin(14)).show(ui, |ui| {
                    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| self.tasks(ui, board));
                });
            }
            other => {
                let text = match other {
                    Some(Err(problem)) => problem.as_str(),
                    _ if found.checked == 0 => "Loading...",
                    _ => "No games yet. Open a terminal in a game's folder and run: crew join .",
                };
                CentralPanel::default().frame(Frame::new().fill(BACK).inner_margin(14)).show(ui, |ui| ui.label(text));
            }
        }
        ui.ctx().request_repaint_after(Duration::from_secs(10)); // keeps the times on screen right
    }
}

impl Dashboard {
    fn send(&self, order: Order) {
        self.orders.send(order).expect("the GitHub thread is alive");
    }

    fn top(&mut self, ui: &mut Ui, found: &Found) {
        ui.horizontal(|ui| {
            for repo in found.boards.keys() {
                let name = repo.rsplit('/').next().unwrap_or(repo);
                if ui.selectable_label(*repo == self.game, RichText::new(name).size(17.0)).clicked() {
                    self.game = repo.clone();
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(format!("This PC: {}", self.pc)).color(DIM));
                let awake = ui.checkbox(&mut self.awake, "Keep awake");
                if awake.on_hover_text("Stops this PC from going to sleep while this window is open").changed() {
                    awake::keep(self.awake, false);
                }
                let dark = ui.button("Black screen").on_hover_text("Press Esc or click to get the screen back");
                if dark.clicked() {
                    let result = awake::black_screen(false);
                    self.problem = result.err().map(|problem| problem.to_string()).unwrap_or_default();
                }
                self.phone.button(ui);
                if !self.game.is_empty() {
                    let sync = ui.button("Get latest").on_hover_text("Bring this PC's main folder up to date");
                    if sync.clicked() {
                        self.send(Order::Sync { repo: self.game.clone() });
                    }
                    if ui.button("New task").clicked() {
                        self.form.open = !self.form.open;
                    }
                }
            });
        });
        if !found.notice.is_empty() {
            ui.label(RichText::new(&found.notice).color(if found.failed { RED } else { GREEN }));
        }
        if !self.problem.is_empty() {
            ui.label(RichText::new(&self.problem).color(RED));
        }
        self.phone.panel(ui);
        if self.form.open {
            self.form(ui);
        }
    }

    fn form(&mut self, ui: &mut Ui) {
        card(ui, LINE, |ui| {
            let form = &mut self.form;
            let fields = [
                (&mut form.title, "What to do"),
                (&mut form.files, "Files or folders it may change, separated by spaces"),
                (&mut form.after, "Numbers of tasks that must be done first (optional)"),
                (&mut form.notes, "Notes for the agent (optional)"),
            ];
            for (text, hint) in fields {
                ui.add(TextEdit::singleline(text).hint_text(hint).desired_width(f32::INFINITY));
            }
            let complete = !form.title.trim().is_empty() && !form.files.trim().is_empty();
            if ui.add_enabled(complete, Button::new("Add task")).clicked() {
                let words = |text: &str| text.split_whitespace().map(String::from).collect::<Vec<_>>();
                let after = words(&form.after).iter().filter_map(|id| id.trim_matches(['#', ',']).parse().ok()).collect();
                let Form { title, files, notes, .. } = std::mem::take(form); // empties the form too
                self.send(Order::Add { repo: self.game.clone(), title, files: words(&files), after, notes });
            }
        });
    }

    fn tasks(&self, ui: &mut Ui, board: &Board) {
        let (ready, waiting): (Vec<_>, Vec<_>) =
            board.in_state(State::Todo).partition(|task| board.blockers(task).is_empty());
        let doing: Vec<_> = board.in_state(State::Doing).collect();
        let mut done: Vec<_> = board.in_state(State::Done).collect();
        done.sort_by_key(|task| std::cmp::Reverse(task.beat));

        heading(ui, "Working now", doing.len());
        for task in doing {
            let stale = task.is_stale();
            card(ui, if stale { RED } else { GREEN }, |ui| {
                self.title_row(ui, task, stale.then_some("Take back"), |repo, id| Order::Free { repo, id });
                let state = if stale {
                    RichText::new(format!("{}: silent for {}", task.pc, age(task.beat))).color(RED)
                } else {
                    RichText::new(format!("{} for {}", task.pc, age(task.started))).color(GREEN)
                };
                ui.label(state);
                ui.label(RichText::new(task.files.join("   ")).color(DIM).monospace());
            });
        }
        heading(ui, "Ready to start", ready.len());
        for task in ready {
            card(ui, LINE, |ui| {
                self.title_row(ui, task, Some("Delete"), |repo, id| Order::Delete { repo, id });
                ui.label(RichText::new(task.files.join("   ")).color(DIM).monospace());
            });
        }
        heading(ui, "Waiting", waiting.len());
        for task in waiting {
            card(ui, AMBER, |ui| {
                self.title_row(ui, task, Some("Delete"), |repo, id| Order::Delete { repo, id });
                ui.label(RichText::new(board.blockers(task).join(", ")).color(AMBER));
            });
        }
        heading(ui, "Done", done.len());
        for task in done.iter().take(12) {
            ui.label(RichText::new(format!("#{} {}   {} ago", task.id, task.title, age(task.beat))).color(DIM));
        }
    }

    fn title_row(&self, ui: &mut Ui, task: &Task, action: Option<&str>, order: fn(String, u32) -> Order) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("#{}", task.id)).color(DIM));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if action.is_some_and(|name| ui.small_button(name).clicked()) {
                    self.send(order(self.game.clone(), task.id));
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let title = ui.add(egui::Label::new(RichText::new(&task.title).strong()).truncate());
                    if !task.notes.is_empty() {
                        title.on_hover_text(&task.notes);
                    }
                });
            });
        });
    }

    fn messages(&mut self, ui: &mut Ui, board: &Board) {
        heading(ui, "PCs", board.pcs.len());
        for name in board.pcs.keys() {
            let running = board.in_state(State::Doing).filter(|task| task.pc == *name).count();
            let color = if running > 0 { GREEN } else { DIM };
            ui.label(RichText::new(format!("{name}   {running} running")).color(color));
        }
        heading(ui, "Messages", board.messages.len());
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let send = ui.button("Send").clicked();
                let entry = ui.add(
                    TextEdit::singleline(&mut self.message).hint_text("Tell every agent").desired_width(f32::INFINITY),
                );
                let enter = entry.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                if (send || enter) && !self.message.trim().is_empty() {
                    let text = std::mem::take(&mut self.message);
                    self.send(Order::Say { repo: self.game.clone(), text });
                }
            });
        });
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for message in board.messages.iter().rev().take(40) {
                ui.label(RichText::new(format!("{}   {} ago", message.from, age(message.at))).color(DIM).small());
                ui.label(&message.text);
                ui.add_space(4.0);
            }
        });
    }
}

fn heading(ui: &mut Ui, text: &str, count: usize) {
    ui.add_space(6.0);
    ui.label(RichText::new(format!("{text}  {count}")).size(16.0).strong());
}

/// A box with a colored line around it.
pub fn card(ui: &mut Ui, color: Color32, content: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, color))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui);
        });
}
