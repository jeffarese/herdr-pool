//! Live view of the pool. Terminal I/O stays on the main thread.
//! Each batch publishes discovery and individual peer readings as they arrive.
mod computer;
mod editor;
mod refresh;
mod render;
#[cfg(test)]
mod tests;

use crate::activity::{self, View};
use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::pool::{Machine, World};
use crate::readiness::Report;
use crate::ui::{self, Key};
use refresh::{Batch, Update};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_secs(2);

const HELP: &str = "herdr-pool panel [--once | --json]

See computers, agent logins, load, limits and work across the pool.

  Up/Down or k/j    select a computer
  Enter or Tab      open details, then use Up/Down or PgUp/PgDn to scroll
  Left/Right        change computer in details
  e                 edit one computer for all callers
  s                 review changes, then explicitly save or go back
  l in editor       reload saved settings and discard the draft
  Esc               cancel an input, discard a draft or leave details
  r                 refresh now, including agent logins
  ?                 show controls and recovery commands
  q or Ctrl-C       quit

  --once            print one plain snapshot
  --json            print one snapshot as JSON

Pipes, TERM=dumb and HERDR_POOL_PLAIN=1 use a single plain snapshot.";

pub fn run(argv: &[String]) -> Result<i32> {
    let a = crate::args::parse(argv, &["once", "json"], &[], false)?;
    if a.flag("help") {
        println!("{HELP}");
        return Ok(0);
    }
    if !a.rest.is_empty() {
        return Err(Error::usage("panel takes no positional arguments. See herdr-pool panel --help"));
    }
    let mut panel = Panel { cfg: Arc::new(config::load()?), ..Panel::default() };
    if a.flag("once") || a.flag("json") || !ui::pretty() || !ui::can_ask() {
        let batch = Batch::start(panel.cfg.clone(), Default::default(), false)?;
        for update in batch.receiver.iter() {
            panel.apply(update);
        }
        batch.finish()?;
        panel.rebuild();
        if panel.world.is_none() {
            return Err(Error::new("couldn't read the pool. Check hc machine ls and try again"));
        }
        render::snapshot(&panel, a.flag("json"))?;
        return Ok(0);
    }

    // Catch SIGINT, HUP and TERM as well as Ctrl-C delivered as a raw key.
    // Normal unwinding cancels hc requests and restores the entire screen.
    crate::signal::install();
    let mut terminal = ui::Terminal::enter()?;
    terminal.draw(|w, h| render::frame(&mut panel, w, h))?;
    let mut batch: Option<Batch> = None;
    let mut writer: Option<editor::Writer> = None;
    let mut caches = BTreeMap::new();
    let mut next = Instant::now();
    let mut repaint = next;
    let mut force = false;
    loop {
        if crate::signal::stopped() {
            return Ok(130);
        }
        let mut changed = false;
        if writer.as_ref().is_some_and(editor::Writer::finished) {
            panel.saved(writer.take().expect("active save").finish());
            changed = true;
            force = true;
            next = Instant::now();
        }
        if writer.is_none() && batch.is_none() && Instant::now() >= next {
            next = Instant::now() + INTERVAL;
            batch = Some(Batch::start(panel.cfg.clone(), std::mem::take(&mut caches), force)?);
            force = false;
        }
        if let Some(active) = &batch {
            for update in active.receiver.try_iter() {
                panel.apply(update);
                changed = true;
            }
            if active.finished() {
                // Pick up any final update sent between draining and exit.
                let done = batch.take().expect("active batch");
                for update in done.receiver.try_iter() {
                    panel.apply(update);
                }
                caches = done.finish()?;
                changed = true;
            }
        }
        if changed {
            panel.rebuild();
        }
        if changed || Instant::now() >= repaint {
            terminal.draw(|w, h| render::frame(&mut panel, w, h))?;
            repaint = Instant::now() + Duration::from_millis(500);
        }
        if crossterm::event::poll(Duration::from_millis(40))? {
            let key = ui::event_key(crossterm::event::read()?);
            match panel.key(key) {
                Action::Quit(code) => return Ok(code),
                Action::Save => {
                    // A reading started before this edit must never appear
                    // as its result. Restart discovery once writing ends.
                    drop(batch.take());
                    caches.clear();
                    writer = panel.start_save();
                }
                Action::Refresh => {
                    // A burst of refresh keys can request only one successor.
                    if let Some(active) = &batch {
                        active.cancel();
                    }
                    force = true;
                    next = Instant::now();
                }
                Action::Draw => {}
                Action::Ignore => continue,
            }
            terminal.draw(|w, h| render::frame(&mut panel, w, h))?;
        }
    }
}

#[derive(Default, Debug, Eq, PartialEq, Clone, Copy)]
enum Focus {
    #[default]
    Overview,
    Details,
    Help,
}

#[derive(Debug, Eq, PartialEq)]
enum Action {
    Quit(i32),
    Save,
    Refresh,
    Draw,
    Ignore,
}

#[derive(Default)]
struct Panel {
    cfg: Arc<Config>,
    world: Option<Arc<World>>,
    /// Index into world.machines for each distinct computer.
    order: Vec<usize>,
    selected: usize,
    view: View,
    reports: BTreeMap<String, Report>,
    pending: BTreeSet<String>,
    lost: bool,
    focus: Focus,
    scroll: usize,
    max_scroll: usize,
    page: usize,
    editor: Option<editor::Editor>,
    notice: Option<editor::Notice>,
    review_visible: bool,
}

impl Panel {
    fn selected(&self) -> Option<&Machine> {
        self.world.as_ref()?.machines.get(*self.order.get(self.selected)?)
    }

    fn apply(&mut self, update: Update) {
        match update {
            Update::Discovery(world, order) => {
                let previous = self.selected();
                let target = if let Some(old) = previous {
                    order.iter().position(|&i| {
                        let m = &world.machines[i];
                        if m.id.is_empty() || old.id.is_empty() {
                            m.name == old.name
                        } else {
                            m.id == old.id
                        }
                    })
                } else {
                    // Start where an agent is working. Background changes
                    // never steal the user's selection from then on.
                    let view = View::from_readings(&world, BTreeMap::new());
                    order.iter().position(|&i| {
                        view.tasks.iter().any(|t| t.live && !t.stale && t.kind == "agent" && t.core_id == world.machines[i].id)
                    })
                };
                if previous.is_some() && target.is_none() {
                    self.scroll = 0;
                    self.focus = Focus::Overview;
                }
                self.selected = target.unwrap_or(self.selected).min(order.len().saturating_sub(1));
                self.pending = order.iter().map(|&i| &world.machines[i]).filter(|m| m.reachable()).map(|m| m.id.clone()).collect();
                self.reports.retain(|id, _| self.pending.contains(id));
                self.view.peers.retain(|id, _| self.pending.contains(id));
                self.world = Some(world);
                self.order = order;
                self.lost = false;
            }
            Update::Peer(id, reading, report) => {
                self.pending.remove(&id);
                self.view.peers.insert(id.clone(), *reading);
                self.reports.insert(id, report);
            }
            Update::Lost => {
                self.lost = true;
                self.pending.clear();
            }
        }
    }

    fn rebuild(&mut self) {
        if let Some(world) = &self.world {
            self.view = activity::View::from_readings(world, std::mem::take(&mut self.view.peers));
        }
    }

    fn move_to(&mut self, index: usize) {
        self.notice = None;
        self.selected = index.min(self.order.len().saturating_sub(1));
        self.scroll = 0;
    }

    fn key(&mut self, key: Key) -> Action {
        if self.editor.is_some() {
            return self.editor_key(key);
        }
        let overview = self.focus == Focus::Overview;
        let step = self.page.saturating_sub(1).max(1);
        match key {
            Key::Quit => return Action::Quit(130),
            Key::Char('q' | 'Q') => return Action::Quit(0),
            Key::Char('r' | 'R') => return Action::Refresh,
            Key::Char('e' | 'E') if self.focus != Focus::Help => self.open_editor(),
            Key::Esc if overview => return Action::Quit(0),
            Key::Esc | Key::Enter | Key::Tab | Key::Char('?') => {
                self.focus = match (self.focus, key) {
                    (Focus::Help, _) | (_, Key::Esc) => Focus::Overview,
                    (_, Key::Char('?')) => Focus::Help,
                    (Focus::Overview, _) if self.selected().is_some() => Focus::Details,
                    _ => Focus::Overview,
                };
                self.scroll = 0;
            }
            Key::Left | Key::Char('h') if self.focus != Focus::Help => self.move_to(self.selected.saturating_sub(1)),
            Key::Right | Key::Char('l') if self.focus != Focus::Help => self.move_to(self.selected + 1),
            Key::Up | Key::Char('k') if overview => self.move_to(self.selected.saturating_sub(1)),
            Key::Down | Key::Char('j') if overview => self.move_to(self.selected + 1),
            Key::PageUp if overview => self.move_to(self.selected.saturating_sub(step)),
            Key::PageDown if overview => self.move_to(self.selected + step),
            Key::Home if overview => self.move_to(0),
            Key::End if overview => self.move_to(usize::MAX),
            Key::Home => self.scroll = 0,
            Key::End => self.scroll = self.max_scroll,
            Key::Up | Key::Char('k') => self.scroll = self.scroll.saturating_sub(1),
            Key::Down | Key::Char('j') => self.scroll = (self.scroll + 1).min(self.max_scroll),
            Key::PageUp => self.scroll = self.scroll.saturating_sub(step),
            Key::PageDown | Key::Space => self.scroll = (self.scroll + step).min(self.max_scroll),
            Key::Redraw => {}
            _ => return Action::Ignore,
        }
        Action::Draw
    }
}
