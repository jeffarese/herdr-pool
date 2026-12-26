//! Interactive pool settings. Redirection and explicit output modes always
//! take a single read-only snapshot, even with an attached terminal.

mod fleet;
mod form;
mod report;
mod view;

use crate::args;
use crate::config::{self, edit::Draft};
use crate::error::{Error, Result};
use crate::pool::LOCAL;
use crate::ui::{self, Key};
use fleet::{Fleet, Scan, Stage};
use form::Form;
use std::io::Write;
use std::time::Duration;

const HELP: &str = "herdr-pool config [--plain | --json]

See connected computers, login checks and placement. In a terminal, use
the arrows and Enter to edit. Preview changes before pressing s to save.
Use d for defaults, p to spare this laptop, x to reset a field and r to
check again. Press q to quit. The panel never signs in or starts a job.
Edit a remote computer's Codex API or Claude API field to allow possible
charges on its existing login for automatic runs. This shares no credentials.

--plain and --json print a read-only snapshot. Pipes also use plain output.
The build preview assumes a Git checkout here with a commit and no --needs.
Host routes show workers reachable from the computer that runs the agent.
Try herdr-pool exec --check inside the agent. If its sandbox blocks a command,
request one-time approval for that exact command. Only set Codex setup or
Claude setup to Worker if a build with herdr-pool exec ran on a worker
inside this agent without an approval prompt.
This changes setup only. Use x to reset if permissions change.
See herdr-pool help config for the config file.";

pub fn config(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["json", "plain"], &[], false)?;
    if a.flag("help") {
        println!("{HELP}");
        return Ok(0);
    }
    let json = a.flag("json");
    if !a.rest.is_empty() || (json && a.flag("plain")) {
        return Err(Error::usage("use herdr-pool config [--plain | --json]"));
    }
    let draft = match Draft::open(config::path()) {
        Ok(draft) => draft,
        Err(e) => {
            let error = format!("Cannot open config. {}", clean(&e.msg));
            if json {
                println!("{}", serde_json::json!({"error": error}));
            } else {
                eprintln!("{}  {}", clean(&crate::onboard::tilde(&config::path().to_string_lossy())), error);
            }
            return Ok(1);
        }
    };
    crate::signal::install();
    let mut panel = Panel::new(draft);
    if json || a.flag("plain") || !ui::pretty() || !ui::can_ask() {
        let scan = Scan::start();
        for update in &scan.rx {
            panel.fleet.apply(update, &panel.draft.current);
        }
        crate::signal::guard();
        if crate::signal::stopped() {
            return Ok(130);
        }
        panel.report(json);
        return Ok(i32::from(!panel.fleet.stage.has_snapshot()));
    }
    panel.run()
}

/// All machine names and tags, including those from TOML escapes, are data.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') { '?' } else { c })
        .collect()
}

struct Panel {
    draft: Draft,
    fleet: Fleet,
    selected: String,
    form: Option<Form>,
    discard: bool,
    notice: String,
}

enum Action {
    Draw,
    Refresh,
    Quit(i32),
}

impl Panel {
    fn new(draft: Draft) -> Self {
        let fleet = Fleet::new(&draft.current);
        Self { draft, fleet, selected: LOCAL.into(), form: None, discard: false, notice: String::new() }
    }

    fn index(&self) -> usize {
        self.fleet.machines.iter().position(|m| m.name == self.selected).unwrap_or_default()
    }

    fn run(&mut self) -> Result<i32> {
        let mut scan = Scan::start();
        let screen = Screen::open()?;
        let mut redraw = true;
        while !crate::signal::stopped() {
            for event in scan.rx.try_iter() {
                self.fleet.apply(event, &self.draft.current);
                redraw = true;
            }
            if redraw {
                screen.draw(&self.render(ui::columns(), ui::rows()))?;
                redraw = false;
            }
            let busy = matches!(self.fleet.stage, Stage::Starting | Stage::Checking);
            if !crossterm::event::poll(Duration::from_millis(if busy { 40 } else { 200 }))? {
                continue;
            }
            let key = ui::read_key()?;
            match self.key(key) {
                Ok(Action::Quit(code)) => return Ok(code),
                Ok(Action::Refresh) => {
                    self.fleet.stage = Stage::Starting;
                    scan = Scan::start();
                }
                Ok(Action::Draw) => {}
                Err(e) => self.notice = ui::warn(clean(&e.msg)),
            }
            self.fleet.configure(&self.draft.current);
            redraw = true;
        }
        Ok(130)
    }

    fn key(&mut self, k: Key) -> Result<Action> {
        if matches!(k, Key::Quit) {
            return Ok(Action::Quit(130));
        }
        if matches!(k, Key::Redraw | Key::Other) {
            return Ok(Action::Draw);
        }
        self.notice.clear();
        if self.discard {
            match k {
                Key::Char('y' | 'Y') => return Ok(Action::Quit(0)),
                Key::Esc | Key::Char('n' | 'N') => self.discard = false,
                _ => {}
            }
            return Ok(Action::Draw);
        }
        if let Some(form) = self.form.as_mut().filter(|f| f.input.is_some()) {
            form.key(&mut self.draft, &k)?;
            return Ok(Action::Draw);
        }
        match k {
            Key::Esc if self.form.is_some() => self.form = None,
            Key::Char('q') | Key::Esc => {
                if !self.draft.dirty() {
                    return Ok(Action::Quit(0));
                }
                self.discard = true;
            }
            Key::Char('s') => {
                if self.draft.dirty() {
                    self.draft.save().map_err(|e| Error::new(format!("Settings not saved. {}", e.msg)))?;
                    self.notice = ui::good("Settings saved");
                } else {
                    self.notice = ui::dim("No pending changes");
                }
            }
            Key::Char('r') if self.form.is_none() => return Ok(Action::Refresh),
            _ if self.form.is_some() => self.form.as_mut().unwrap().key(&mut self.draft, &k)?,
            Key::Char('p') => {
                if self.draft.current.machine(LOCAL).weight.is_some_and(|w| w <= 0.25) {
                    self.notice = "Laptop weight is already 0.25 or less. Use x on Weight to reset.".into();
                } else {
                    self.draft.set(Some(LOCAL), "weight", Some(0.25.into()))?;
                    self.notice = "Laptop weight 0.25. Prefer other computers while keeping local slots.".into();
                }
                self.selected = LOCAL.into();
            }
            Key::Char('d') => self.form = Some(Form::new(None)),
            Key::Enter | Key::Space => {
                let name = self.fleet.machines[self.index()].name.clone();
                self.form = Some(Form::new(Some(name)));
            }
            _ => {
                let last = self.fleet.machines.len() - 1;
                let i = match k {
                    Key::Up | Key::Char('k') => self.index().saturating_sub(1),
                    Key::Down | Key::Char('j') | Key::Tab => (self.index() + 1).min(last),
                    Key::Home => 0,
                    Key::End => last,
                    _ => self.index(),
                };
                self.selected.clone_from(&self.fleet.machines[i].name);
            }
        }
        Ok(Action::Draw)
    }
}

/// Restore even when rendering or key input fails, or a signal stops a scan.
struct Screen(ui::Raw);

impl Screen {
    fn open() -> Result<Self> {
        let s = Self(ui::Raw::on()?);
        std::io::stderr().write_all(b"\x1b[?1049h\x1b[?25l")?;
        Ok(s)
    }

    fn draw(&self, rows: &[String]) -> Result<()> {
        let mut frame = String::from("\x1b[H");
        frame += &rows.join("\x1b[K\r\n");
        frame += "\x1b[J";
        let mut out = std::io::stderr().lock();
        out.write_all(frame.as_bytes())?;
        out.flush()?;
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = std::io::stderr().write_all(b"\x1b[?1049l");
    }
}
