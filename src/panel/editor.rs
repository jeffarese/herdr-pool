//! Drafts belong to a particular core, not the current row number. Refreshes
//! may change the live reading but never replace the user's draft.
mod draw;
mod save;
#[cfg(test)]
mod tests;

use super::computer::Computer;
use super::{Action, Focus, Panel};
use crate::activity;
use crate::policy::{Limits, Policy};
use crate::readiness;
use crate::ui::Key;
pub(super) use save::Writer;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Pause,
    Agents,
    Compute,
    Helpers,
    AgentCap,
    JobCap,
    Memory,
    Cpu,
}

const FIELDS: [Field; 8] =
    [Field::Pause, Field::Agents, Field::Compute, Field::Helpers, Field::AgentCap, Field::JobCap, Field::Memory, Field::Cpu];

impl Field {
    fn label(self) -> &'static str {
        match self {
            Self::Pause => "Pause new work",
            Self::Agents => "Host agents",
            Self::Compute => "Lend compute",
            Self::Helpers => "Trusted helpers",
            Self::AgentCap => "Agent slots",
            Self::JobCap => "Job slots",
            Self::Memory => "Min free RAM",
            Self::Cpu => "Max load/core",
        }
    }

    fn number(self, limits: Limits) -> String {
        match self {
            Self::AgentCap => limits.max_agents.to_string(),
            Self::JobCap => limits.max_jobs.to_string(),
            Self::Memory => limits.min_free_pct.to_string(),
            Self::Cpu => limits.max_load_per_core.to_string(),
            _ => unreachable!(),
        }
    }

    fn set(self, limits: &mut Limits, value: &str) -> Result<(), &'static str> {
        let mut next = *limits;
        let count = || value.parse::<u32>().map_err(|_| "Enter a whole number from 0 to 4294967295.");
        match self {
            Self::AgentCap => next.max_agents = count()?,
            Self::JobCap => next.max_jobs = count()?,
            Self::Memory => next.min_free_pct = count()?,
            Self::Cpu => next.max_load_per_core = value.parse().map_err(|_| "Enter a positive load per core, for example 0.75.")?,
            _ => unreachable!(),
        }
        next.validate().map_err(|_| {
            if self == Self::Memory {
                "Enter a whole percentage from 0 to 100."
            } else {
                "Load per core must be a finite number above 0."
            }
        })?;
        *limits = next;
        Ok(())
    }
}

#[derive(Clone)]
struct Proposal {
    caller_id: String,
    id: String,
    name: String,
    before: Option<Policy>,
    draft: Policy,
    caller: Limits,
    overrides: [bool; 4],
    manual: bool,
    // These are local choices only. Never display paths or send them to
    // computers that the user hasn't selected for the corresponding role.
    programs: BTreeMap<String, String>,
    helpers: BTreeMap<String, String>,
}

impl Proposal {
    fn grants(&self) -> bool {
        self.before.as_ref().is_none_or(|old| {
            (self.draft.lend_compute && !old.lend_compute)
                || !self.draft.agents.is_subset(&old.agents)
                || !self.draft.helpers.is_subset(&old.helpers)
        })
    }

    fn new_agent(&self, name: &str) -> bool {
        self.before.as_ref().is_none_or(|old| !old.agents.contains(name))
    }

    fn helper(&self, id: &str) -> &str {
        self.helpers.get(id).map_or("unavailable", String::as_str)
    }

    fn blocked(&self, panel: &Panel) -> Option<&'static str> {
        let Some(world) = &panel.world else { return Some("No connection. Press r to retry.") };
        if panel.lost
            || self.caller_id != world.me.id
            || !world.machines.iter().any(|m| m.id == self.id && m.name == self.name && m.reachable())
        {
            return Some("Target offline or renamed. Reconnect and press r. Draft kept.");
        }
        match panel.view.peers.get(&self.id).and_then(|r| r.capacity.as_ref()) {
            None => Some("Settings unavailable. Press r to retry or check herdr-pool doctor."),
            Some(c) if c.policy != self.before => Some("Settings changed elsewhere. Press l to load saved values and drop this draft."),
            _ => None,
        }
    }
}

struct Choice {
    id: String,
    label: String,
    hint: String,
    checked: bool,
}

struct Picker {
    choices: Vec<Choice>,
    cursor: usize,
}

enum Mode {
    Fields,
    Number(String),
    Pick(Picker),
    Review,
    Saving,
}

pub(super) struct Editor {
    change: Proposal,
    mode: Mode,
    cursor: usize,
    compute_touched: bool,
    message: String,
}

impl Editor {
    fn open(panel: &Panel, row: &Computer<'_>) -> Result<Self, &'static str> {
        let m = row.machine;
        if panel.lost || !m.reachable() {
            return Err("Offline. Check hc machine ls and press r to reconnect before editing.");
        }
        let world = panel.world.as_ref().expect("displayed machine");
        if !activity::safe_name(&m.name) || !crate::policy::valid_name(&m.id) || !crate::policy::valid_name(&world.me.id) {
            return Err("Check the computer name and identity with hc machine ls before editing.");
        }
        let Some(cap) = row.capacity else {
            return Err("Settings unavailable. Press r or run herdr-pool doctor before editing.");
        };
        let programs = panel
            .cfg
            .defaults
            .agents
            .iter()
            .filter_map(|path| {
                let name = readiness::basename(path);
                (activity::safe_name(name)
                    && !name.starts_with('-')
                    && !crate::transfer::sensitive(path)
                    && (!path.contains('/') || path.starts_with('/')))
                .then(|| (name.to_owned(), path.clone()))
            })
            .collect();
        let helpers = panel
            .order
            .iter()
            .map(|&i| &world.machines[i])
            .filter(|h| h.id != m.id && crate::policy::valid_name(&h.id) && activity::safe_name(&h.name))
            .map(|h| (h.id.clone(), h.name.clone()))
            .collect();
        let conf = &m.conf;
        let change = Proposal {
            id: m.id.clone(),
            name: m.name.clone(),
            caller_id: world.me.id.clone(),
            before: cap.policy.clone(),
            draft: cap.policy.clone().unwrap_or_default(),
            caller: Limits::for_caller(&panel.cfg.defaults, conf),
            overrides: [conf.max_agents.is_some(), conf.max_jobs.is_some(), conf.min_free_pct.is_some(), conf.max_load_per_core.is_some()],
            manual: conf.disabled,
            programs,
            helpers,
        };
        Ok(Self { change, mode: Mode::Fields, cursor: 0, compute_touched: false, message: String::new() })
    }

    fn picker(&mut self, panel: &Panel) {
        let change = &self.change;
        let draft = &change.draft;
        let mut choices = Vec::new();
        if FIELDS[self.cursor] == Field::Agents {
            let mut programs: BTreeSet<_> = change.programs.keys().collect();
            programs.extend(draft.agents.iter().filter(|n| activity::safe_name(n)));
            let row = panel.reports.get(&change.id);
            for name in programs {
                let state = row.and_then(|r| r.agents.keys().find(|p| readiness::basename(p) == name).map(|p| r.agent(p)));
                let hint = state.map_or_else(
                    || if readiness::has_login_check(name) { "login checked on save" } else { "installation checked on save" },
                    |s| s.label(),
                );
                choices.push(Choice { id: name.clone(), label: name.clone(), hint: hint.into(), checked: draft.agents.contains(name) });
            }
            choices.sort_by_key(|c| match c.label.as_str() {
                "codex" => 0,
                "claude" => 1,
                _ => 2,
            });
        } else {
            if draft.agents.is_empty() {
                self.message = "Choose a hosted agent first. Its checks can use trusted helpers.".into();
                return;
            }
            let mut ids: BTreeSet<_> = change.helpers.keys().collect();
            ids.extend(&draft.helpers);
            for id in ids {
                let status = match panel.view.peers.get(id).and_then(|r| r.capacity.as_ref()) {
                    None => "unavailable",
                    Some(c) => match &c.policy {
                        Some(p) if p.paused => "paused",
                        Some(p) if p.lend_compute => "lends compute",
                        _ => "compute off",
                    },
                };
                choices.push(Choice {
                    id: id.clone(),
                    label: change.helper(id).into(),
                    hint: status.into(),
                    checked: draft.helpers.contains(id),
                });
            }
            choices.sort_by(|a, b| a.label.cmp(&b.label));
        }
        if choices.is_empty() {
            self.message = "No choices available. Check herdr-pool doctor and your configuration.".into();
        } else {
            self.mode = Mode::Pick(Picker { choices, cursor: 0 });
        }
    }

    fn apply_picker(&mut self, mut selected: BTreeSet<String>) {
        let draft = &mut self.change.draft;
        if FIELDS[self.cursor] == Field::Agents {
            // Existing entries we cannot display are never silently removed.
            selected.extend(draft.agents.iter().filter(|n| !activity::safe_name(n)).cloned());
            if selected.is_empty() {
                if !draft.helpers.is_empty() {
                    self.message = "Removing the last hosted agent also clears its trusted helpers.".into();
                }
                draft.helpers.clear();
            } else if self.change.before.is_none() && !self.compute_touched && draft.agents.is_empty() {
                draft.lend_compute = true;
                self.message = "New hosts lend compute for installs and direct jobs. You can turn it off.".into();
            }
            draft.agents = selected;
        } else {
            draft.helpers = selected;
        }
        self.mode = Mode::Fields;
    }

    fn key(&mut self, p: &Panel, key: Key) -> Step {
        use Key::*;
        if key == Quit || matches!(key, Char('q' | 'Q')) {
            return Step::Act(Action::Quit(if key == Quit { 130 } else { 0 }));
        }
        let field = FIELDS[self.cursor];
        if key == Redraw || key == Other {
            return Step::Act(Action::Draw);
        }
        if matches!(key, Char('r' | 'R')) && !matches!(self.mode, Mode::Saving) {
            self.message.clear();
            return Step::Act(Action::Refresh);
        }
        self.message.clear();
        match &mut self.mode {
            Mode::Saving => {}
            Mode::Number(input) => match key {
                Esc => self.mode = Mode::Fields,
                Clear | WordBack => input.clear(),
                Back | Delete => {
                    input.pop();
                }
                Char(c) if c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E') => {
                    if input.len() < 32 {
                        input.push(c);
                    }
                }
                Enter | Tab => match field.set(&mut self.change.draft.limits, input) {
                    Err(msg) => self.message = msg.into(),
                    Ok(()) => {
                        self.mode = Mode::Fields;
                        if key == Tab {
                            self.cursor = (self.cursor + 1) % FIELDS.len();
                        }
                    }
                },
                _ => {}
            },
            Mode::Pick(pick) => match key {
                Esc => self.mode = Mode::Fields,
                Up | Char('k') => pick.cursor = pick.cursor.saturating_sub(1),
                Down | Char('j') | Tab => pick.cursor = (pick.cursor + 1) % pick.choices.len(),
                Home => pick.cursor = 0,
                End => pick.cursor = pick.choices.len() - 1,
                Space => {
                    let item = &mut pick.choices[pick.cursor];
                    item.checked = !item.checked;
                }
                Enter => {
                    let selected = pick.choices.iter().filter(|c| c.checked).map(|c| c.id.clone()).collect();
                    self.apply_picker(selected);
                }
                _ => {}
            },
            Mode::Review => match key {
                Esc | Char('n' | 'N') => self.mode = Mode::Fields,
                Enter if self.change.grants() => self.mode = Mode::Fields,
                Enter | Char('y' | 'Y') => {
                    if !p.review_visible {
                        self.message = "Scroll to the end of the review first.".into();
                    } else if let Some(why) = self.change.blocked(p) {
                        self.message = why.into();
                        self.mode = Mode::Fields;
                    } else if self.change.grants() == matches!(key, Char('y' | 'Y')) {
                        self.mode = Mode::Saving;
                        return Step::Act(Action::Save);
                    }
                }
                Up | Char('k') => return Step::Scroll(p.scroll.saturating_sub(1)),
                Down | Char('j') => return Step::Scroll(p.scroll + 1),
                PageUp => return Step::Scroll(p.scroll.saturating_sub(p.page)),
                PageDown | Space => return Step::Scroll(p.scroll + p.page),
                Home => return Step::Scroll(0),
                End => return Step::Scroll(p.max_scroll),
                _ => {}
            },
            Mode::Fields => match key {
                Esc | Char('d') => return Step::Discard,
                Char('l') => return Step::Reload,
                Up | Char('k') => self.cursor = self.cursor.saturating_sub(1),
                Down | Char('j') | Tab => self.cursor = (self.cursor + 1) % FIELDS.len(),
                Home => self.cursor = 0,
                End => self.cursor = FIELDS.len() - 1,
                Char('s' | 'S') => {
                    if let Some(why) = self.change.blocked(p) {
                        self.message = why.into();
                    } else if self.change.before.as_ref() == Some(&self.change.draft) {
                        self.message = "No changes to save.".into();
                    } else {
                        self.mode = Mode::Review;
                    }
                }
                Enter | Space | Left | Right => {
                    let draft = &mut self.change.draft;
                    match field {
                        Field::Pause => draft.paused = !draft.paused,
                        Field::Compute => {
                            draft.lend_compute = !draft.lend_compute;
                            self.compute_touched = true;
                        }
                        Field::Agents | Field::Helpers => self.picker(p),
                        _ => self.mode = Mode::Number(field.number(draft.limits)),
                    }
                }
                Char(c) if self.cursor >= 4 && (c.is_ascii_digit() || matches!(c, '.' | '-')) => self.mode = Mode::Number(c.to_string()),
                _ => {}
            },
        }
        Step::Act(Action::Draw)
    }
}

enum Step {
    Act(Action),
    Scroll(usize),
    Discard,
    Reload,
}

impl Panel {
    pub(super) fn open_editor(&mut self) {
        let edit = self.computers().get(self.selected).ok_or("Select a computer first.").and_then(|row| Editor::open(self, row));
        self.notice = None;
        self.scroll = 0;
        self.review_visible = false;
        match edit {
            Ok(editor) => self.editor = Some(editor),
            Err(msg) => self.notice = Some(Notice::info(msg)),
        }
    }

    pub(super) fn editor_key(&mut self, key: Key) -> Action {
        let mut editor = self.editor.take().expect("edit active");
        let before = matches!(editor.mode, Mode::Review);
        let step = editor.key(self, key);
        if before != matches!(editor.mode, Mode::Review) {
            self.scroll = 0;
            self.review_visible = false;
        }
        let action = match step {
            Step::Act(action) => action,
            Step::Scroll(n) => {
                self.scroll = n.min(self.max_scroll);
                Action::Draw
            }
            Step::Discard => {
                self.scroll = 0;
                self.notice = Some(Notice::info("Draft discarded."));
                return Action::Draw;
            }
            Step::Reload => {
                let fresh = self
                    .computers()
                    .iter()
                    .find(|row| row.machine.id == editor.change.id)
                    .filter(|_| self.world.as_ref().is_some_and(|w| w.me.id == editor.change.caller_id))
                    .ok_or("Can't reload this computer. Reconnect and press r. Draft kept.")
                    .and_then(|row| Editor::open(self, row));
                match fresh {
                    Ok(new) => {
                        editor = new;
                        editor.message = "Loaded the latest saved settings. Previous draft discarded.".into();
                    }
                    Err(msg) => editor.message = msg.into(),
                }
                Action::Draw
            }
        };
        self.editor = Some(editor);
        action
    }

    pub(super) fn start_save(&mut self) -> Option<Writer> {
        let edit = self.editor.as_mut().expect("edit active");
        match Writer::start(edit.change.clone()) {
            Ok(writer) => Some(writer),
            Err(_) => {
                edit.mode = Mode::Fields;
                edit.message = "Couldn't start saving. No write sent. Press s to retry.".into();
                None
            }
        }
    }

    pub(super) fn saved(&mut self, result: crate::error::Result<String>) {
        let edit = self.editor.as_mut().expect("edit active");
        self.scroll = 0;
        self.review_visible = false;
        let id = &edit.change.id;
        self.pending.insert(id.clone());
        self.view.peers.remove(id);
        self.reports.remove(id);
        match result {
            Err(e) => {
                edit.message = e.msg;
                edit.mode = Mode::Fields;
            }
            Ok(msg) => {
                let id = id.clone();
                let policy = edit.change.draft.clone();
                let previous = starts(self).map(|(key, _)| key.to_string()).collect();
                self.notice = Some(Notice { text: msg, saved: Some(Saved { id, policy, previous }) });
                self.editor = None;
                self.focus = Focus::Overview;
            }
        }
    }
}

pub(super) struct Notice {
    text: String,
    saved: Option<Saved>,
}

struct Saved {
    id: String,
    policy: Policy,
    previous: BTreeSet<String>,
}

impl Notice {
    fn info(text: &str) -> Self {
        Self { text: text.into(), saved: None }
    }

    pub(super) fn line(&self, p: &Panel, width: usize) -> String {
        let Some(saved) = &self.saved else { return crate::ui::dim(&self.text) };
        if let Some(cap) = p.view.peers.get(&saved.id).and_then(|r| r.capacity.as_ref()) {
            if cap.policy.as_ref() != Some(&saved.policy) {
                return crate::ui::warn("Settings changed again after saving. Press e to review.");
            }
        }
        let mut text = crate::ui::good(&self.text);
        if let Some((_, next)) = starts(p).find(|(id, _)| !saved.previous.contains(*id)) {
            if crate::ui::width(&text) + crate::ui::width(&next) + 18 <= width {
                text += &format!("   {}  {next}", crate::ui::accent("New work"));
            }
        }
        text
    }
}

// Show where subsequent work starts while the edited computer drains.
// Compare stable operations, not the timestamp or the row's position.
fn starts(p: &Panel) -> impl Iterator<Item = (&str, String)> {
    p.view.tasks.iter().flat_map(|t| {
        let job = std::iter::once(t).filter(|t| t.live && !t.stale).map(|t| {
            (
                t.operation_id.as_deref().unwrap_or(&t.address),
                format!("{} on {}", t.job, if t.address.contains('/') { &t.address } else { &t.machine }),
            )
        });
        let checks = t
            .activity
            .iter()
            .filter(|a| !a.stale && a.entry.kind == activity::Kind::Check && a.entry.state == activity::State::Running)
            .filter_map(|a| Some((a.entry.operation_id.as_str(), format!("{} check on {}", t.job, a.machine.as_ref()?))));
        checks.chain(job)
    })
}
