//! The dashboard window: who is doing what, on which PC.
//!
//! Two threads work here. The window thread draws and must never wait, or the window
//! would freeze. A second thread talks to GitHub. The window sends it orders through a
//! channel (a queue between threads) and reads its results from shared memory.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use eframe::egui_wgpu::WgpuSetup;
use eframe::wgpu::PowerPreference;
use eframe::egui::{
    self, Align, Button, CentralPanel, Color32, CornerRadius, Frame, Layout, Margin, Panel, RichText,
    ScrollArea, Stroke, style::ScrollStyle, TextEdit, Ui, vec2,
};

use crate::board::{Board, Problem, Result, State, Task, age, in_background, now, read};
use crate::local::Autopilot;
use crate::phone::Phone;
use crate::{autopilot, awake, local, work};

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
    Add { repo: String, idea: work::Idea },
    Say { repo: String, text: String },
    Free { repo: String, id: u32 },
    Delete { repo: String, id: u32 },
    Sync { repo: String },
    Go { repo: String },
    Answer { repo: String, id: u32, text: String },
    AutopilotOn,
    AutopilotOff { at_once: bool },
    AutopilotAdjust { agents: usize, studio: bool },
}

/// What the GitHub thread found out.
#[derive(Default)]
struct Found {
    boards: BTreeMap<String, std::result::Result<Board, String>>,
    notice: String,
    failed: bool,
    checked: u64,
    autopilot: Autopilot,
    /// Whether the autopilot's background program is there.
    agents_run: bool,
}

/// Open the window. Without `here`, start a second process for it, so that the console
/// window it was started from can close.
///
/// With `remote`, the remote control panel is open from the start.
pub fn open(here: bool, remote: bool) -> Result<()> {
    if !here {
        let args: &[&str] = if remote { &["app", "--here", "--remote"] } else { &["app", "--here"] };
        return in_background(args);
    }
    let pc = local::load()?.pc;
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1080.0, 720.0]).with_min_inner_size([720.0, 420.0]),
        ..Default::default()
    };
    // the small graphics chip is enough for this, the big one is for Roblox Studio
    if let WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        setup.power_preference = PowerPreference::LowPower;
    }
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
            autopilot_open: false,
            answers: BTreeMap::new(),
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
        style.spacing.scroll = ScrollStyle::solid(); // the floating one covers the cards
        for font in style.text_styles.values_mut() {
            font.size *= 1.1;
        }
    });
}

// --- the GitHub thread ----------------------------------------------------------------

fn talk_to_github(inbox: &Receiver<Order>, shared: &Mutex<Found>, window: &egui::Context) {
    loop {
        look_at_autopilot(shared);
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
            look_at_autopilot(shared);
            let mut found = shared.lock().expect("the window thread is alive");
            found.failed = result.is_err();
            found.notice = result.unwrap_or_else(|problem| problem.to_string());
        }
    }
}

fn look_at_autopilot(shared: &Mutex<Found>) {
    let autopilot = local::load().map(|config| config.autopilot).unwrap_or_default();
    let agents_run = autopilot::is_running();
    let mut found = shared.lock().expect("the window thread is alive");
    found.autopilot = autopilot;
    found.agents_run = agents_run;
}

fn carry_out(order: Order) -> Result<String> {
    match order {
        Order::Add { repo, idea } => {
            let (id, clashes) = work::add(Path::new(&repo), &idea)?;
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
        Order::Go { repo } => work::go(Path::new(&repo)).map(|ids| format!("Started {} task(s)", ids.len())),
        Order::Answer { repo, id, text } => {
            work::answer(Path::new(&repo), id, &text).map(|()| format!("Answered. #{id} can go on"))
        }
        Order::AutopilotOn => autopilot::turn_on(None, None).map(|()| "Autopilot is on".into()),
        Order::AutopilotAdjust { agents, studio } => {
            autopilot::adjust(Some(agents), Some(studio)).map(|()| "Changed, from the next task on".into())
        }
        Order::AutopilotOff { at_once } => autopilot::turn_off(at_once)
            .map(|()| if at_once { "Autopilot is stopping" } else { "Autopilot stops after the running tasks" }.into()),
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
    autopilot_open: bool,
    /// What was typed so far under each question.
    answers: BTreeMap<u32, String>,
}

#[derive(Default)]
struct Form {
    open: bool,
    title: String,
    files: String,
    shares: String,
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
                let color = if found.autopilot.on { GREEN } else { TEXT };
                let autopilot = ui.button(RichText::new("Autopilot").color(color));
                if autopilot.on_hover_text("Let agents do the tasks by themselves on this PC").clicked() {
                    self.autopilot_open = !self.autopilot_open;
                }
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
        if self.autopilot_open {
            self.autopilot(ui, found);
        }
        if self.form.open {
            self.form(ui);
        }
    }

    fn autopilot(&self, ui: &mut Ui, found: &Found) {
        let pilot = &found.autopilot;
        let adjust = |agents, studio| self.send(Order::AutopilotAdjust { agents, studio });
        card(ui, if pilot.on { GREEN } else { LINE }, |ui| {
            let mut on = pilot.on;
            if ui.checkbox(&mut on, "Do tasks by itself on this PC, in every game it joined").changed() {
                self.send(if on { Order::AutopilotOn } else { Order::AutopilotOff { at_once: false } });
            }
            ui.horizontal(|ui| {
                ui.label("Agents at the same time:");
                for agents in 1..=autopilot::MOST_AGENTS {
                    if ui.radio(pilot.agents == agents, agents.to_string()).clicked() {
                        adjust(agents, pilot.studio);
                    }
                }
            });
            let mut studio = pilot.studio;
            let text = "Agent 1 may use Roblox Studio (untick this while you use Studio here yourself)";
            if ui.checkbox(&mut studio, text).changed() {
                adjust(pilot.agents, studio);
            }
            if !pilot.problem.is_empty() {
                ui.label(RichText::new(&pilot.problem).color(RED));
            }
            if [&pilot.problem, &found.notice].iter().any(|text| *text == autopilot::NOT_SIGNED_IN)
                && ui.button("Sign in to Claude").clicked()
            {
                let _ = autopilot::sign_in_window();
            }
            if !found.agents_run {
                return;
            }
            for (number, worker) in &pilot.workers {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("Agent {number}")).color(DIM));
                    if ui.small_button("Log").clicked() {
                        let _ = Command::new("notepad").arg(autopilot::log_file(*number)).spawn();
                    }
                    ui.label(format!("{}, for {}", worker.text, age(worker.since)));
                });
            }
            let stop = ui.button("Stop now").on_hover_text("Their tasks stay, and go on with the next start");
            if stop.clicked() {
                self.send(Order::AutopilotOff { at_once: true });
            }
        });
    }

    fn form(&mut self, ui: &mut Ui) {
        card(ui, LINE, |ui| {
            let form = &mut self.form;
            let fields = [
                (&mut form.title, "What to do"),
                (&mut form.files, "Files or folders that only this task may change, separated by spaces"),
                (&mut form.shares, "Files that other tasks may change at the same time (optional)"),
                (&mut form.after, "Numbers of tasks that must be done first (optional)"),
                (&mut form.notes, "Notes for the agent (optional)"),
            ];
            for (text, hint) in fields {
                ui.add(TextEdit::singleline(text).hint_text(hint).desired_width(f32::INFINITY));
            }
            let has_files = !form.files.trim().is_empty() || !form.shares.trim().is_empty();
            let complete = !form.title.trim().is_empty() && has_files;
            if ui.add_enabled(complete, Button::new("Add task")).clicked() {
                let words = |text: &str| text.split_whitespace().map(String::from).collect::<Vec<_>>();
                let after = words(&form.after).iter().filter_map(|id| id.trim_matches(['#', ',']).parse().ok()).collect();
                let Form { title, files, shares, notes, .. } = std::mem::take(form); // empties the form too
                let (files, shares) = (words(&files), words(&shares));
                let idea = work::Idea { title, files, shares, after, notes, draft: false };
                self.send(Order::Add { repo: self.game.clone(), idea });
            }
        });
    }

    fn tasks(&mut self, ui: &mut Ui, board: &Board) {
        let (asking, rest): (Vec<_>, Vec<_>) = board.in_state(State::Todo).partition(|task| !task.question.is_empty());
        let (planned, rest): (Vec<_>, Vec<_>) = rest.into_iter().partition(|task| task.draft);
        let (ready, waiting): (Vec<_>, Vec<_>) = rest.into_iter().partition(|task| board.blockers(task).is_empty());
        let doing: Vec<_> = board.in_state(State::Doing).collect();
        let mut done: Vec<_> = board.in_state(State::Done).collect();
        done.sort_by_key(|task| std::cmp::Reverse(task.beat));

        if !asking.is_empty() {
            heading(ui, "Needs your answer", asking.len());
        }
        for task in asking {
            card(ui, AMBER, |ui| {
                self.title_row(ui, task, Some("Delete"), |repo, id| Order::Delete { repo, id });
                ui.label(&task.question);
                let text = self.answers.entry(task.id).or_default();
                ui.add(TextEdit::multiline(text).hint_text("Your answer").desired_rows(2).desired_width(f32::INFINITY));
                let ready = !text.trim().is_empty();
                if ui.add_enabled(ready, Button::new("Answer")).clicked() {
                    let text = std::mem::take(text);
                    self.send(Order::Answer { repo: self.game.clone(), id: task.id, text });
                }
            });
        }
        if !planned.is_empty() {
            heading(ui, "Planned", planned.len());
            let start = ui.button(RichText::new("Start this plan").color(GREEN));
            if start.on_hover_text("Agents may take these tasks from now on").clicked() {
                self.send(Order::Go { repo: self.game.clone() });
            }
        }
        for task in planned {
            card(ui, LINE, |ui| {
                self.title_row(ui, task, Some("Delete"), |repo, id| Order::Delete { repo, id });
                if !task.notes.is_empty() {
                    ui.label(&task.notes);
                }
                ui.label(RichText::new(task.all_files().join("   ")).color(DIM).monospace());
            });
        }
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
                ui.label(RichText::new(task.all_files().join("   ")).color(DIM).monospace());
            });
        }
        heading(ui, "Ready to start", ready.len());
        for task in ready {
            card(ui, LINE, |ui| {
                self.title_row(ui, task, Some("Delete"), |repo, id| Order::Delete { repo, id });
                ui.label(RichText::new(task.all_files().join("   ")).color(DIM).monospace());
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
            if !task.result.is_empty() {
                ui.label(&task.result);
            }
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
