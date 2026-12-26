//! Small, explicit set of settings. A field edits the draft, never the file.

use crate::config::{edit::Draft, Config};
use crate::error::{Error, Result};
use crate::pool::LOCAL;
use crate::ui::{Edit, Key, Then};
use toml_edit::{Array, Value};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Participation,
    Agents,
    Jobs,
    Weight,
    Tags,
    Billing(&'static str),
    Setup(&'static str),
}
use Field::*;

pub struct Form {
    pub name: Option<String>,
    pub row: usize,
    pub input: Option<Edit>,
}

impl Form {
    pub fn new(name: Option<String>) -> Self {
        Self { name, row: 0, input: None }
    }

    pub fn fields(&self) -> &'static [Field] {
        match self.name.as_deref() {
            None => &[Agents, Jobs],
            Some(LOCAL) => &[Participation, Agents, Jobs, Weight, Tags, Setup("codex"), Setup("claude")],
            Some(_) => &[
                Participation, Agents, Jobs, Weight, Tags, Billing("codex"), Billing("claude"), Setup("codex"), Setup("claude"),
            ],
        }
    }

    pub fn selected(&self) -> Field {
        self.fields()[self.row]
    }

    pub fn key(&mut self, draft: &mut Draft, k: &Key) -> Result<()> {
        let field = self.selected();
        let name = self.name.as_deref();
        if let Some(input) = &mut self.input {
            match input.key(k) {
                Then::Cancel => self.input = None,
                Then::Done => {
                    let text = input.value();
                    if text != field.value(&draft.current, name) {
                        field.set(draft, name, &text)?;
                    }
                    self.input = None;
                }
                Then::Stay => {}
            }
            return Ok(());
        }
        let last = self.fields().len() - 1;
        match k {
            Key::Up | Key::Char('k') => self.row = self.row.saturating_sub(1),
            Key::Down | Key::Char('j') | Key::Tab => self.row = (self.row + 1).min(last),
            Key::Home => self.row = 0,
            Key::End => self.row = last,
            Key::Char('x') if matches!(field, Billing(_) | Setup(_)) => field.step(draft, name, false)?,
            Key::Char('x') => {
                if field == Participation && name == Some(LOCAL) {
                    draft.set(None, "local", None)?;
                }
                draft.set(name, field.key(), None)?;
            }
            Key::Enter | Key::Space if matches!(field, Participation | Billing(_) | Setup(_)) => field.toggle(draft, name)?,
            Key::Enter | Key::Space => self.input = Some(Edit::new(&field.value(&draft.current, name))),
            Key::Right | Key::Char('+' | '=') => field.step(draft, name, true)?,
            Key::Left | Key::Char('-') => field.step(draft, name, false)?,
            Key::Char(n) if n.is_ascii_digit() && matches!(field, Agents | Jobs | Weight) => {
                self.input = Some(Edit::new(&n.to_string()));
            }
            _ => {}
        }
        Ok(())
    }
}

impl Field {
    pub fn title(self) -> &'static str {
        match self {
            Participation => "Placement",
            Agents => "Agent slots",
            Jobs => "Job slots",
            Weight => "Weight",
            Tags => "Tags",
            Billing("codex") => "Codex API",
            Billing(_) => "Claude API",
            Setup("codex") => "Codex setup",
            Setup(_) => "Claude setup",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Participation => "disabled",
            Agents => "max_agents",
            Jobs => "max_jobs",
            Weight => "weight",
            Tags => "tags",
            Billing(_) => "allow_provider_agents",
            Setup(_) => "worker_setup_agents",
        }
    }

    pub fn help(self) -> &'static str {
        match self {
            Participation => "Manual only keeps --on and --here available. Limits still apply.",
            Agents => "Busy manual agents count too. Zero blocks even pinned starts.",
            Jobs => "Concurrent builds, tests and commands. Zero blocks pinned jobs too.",
            Weight => "Below 1 spares this computer. Above 1 gives it more work.",
            Tags => "Separate tags with commas. Use --needs TAG to require a match.",
            Billing(_) => {
                "Allow automatic use of this computer's existing login. API charges may apply. No login is shared."
            }
            Setup(_) => {
                "Try herdr-pool exec --check and a build inside this agent. Choose Worker only if both work without one-time approval. Grants no access. Reset with x if permissions change."
            }
        }
    }

    pub fn source(self, draft: &Draft, name: Option<&str>) -> &'static str {
        if let Billing(tool) | Setup(tool) = self {
            return if self.enabled(&draft.current, name, tool) { "Override" } else { "Default" };
        }
        let explicit =
            draft.has(name, self.key()) || (self == Participation && name == Some(LOCAL) && draft.has(None, "local"));
        match (name, explicit) {
            (None, false) => "Built-in",
            (None, true) => "Pool default",
            (Some(_), true) => "Override",
            (Some(_), false) if matches!(self, Agents | Jobs) => "Inherited",
            (Some(_), false) => "Default",
        }
    }

    pub fn value(self, cfg: &Config, name: Option<&str>) -> String {
        let m = name.map(|n| cfg.machine(n)).unwrap_or_default();
        match self {
            Participation if manual(cfg, name) => "Manual only".into(),
            Participation => "Automatic".into(),
            Agents => m.max_agents.unwrap_or(cfg.defaults.max_agents).to_string(),
            Jobs => m.max_jobs.unwrap_or(cfg.defaults.max_jobs).to_string(),
            Weight => m.weight.unwrap_or(1.0).to_string(),
            Tags => m.tags.join(", "),
            Billing(tool) if self.enabled(cfg, name, tool) => "Allow charges".into(),
            Billing(_) => "No override".into(),
            Setup(tool) if self.enabled(cfg, name, tool) => "Worker".into(),
            Setup(_) => "Beside agent".into(),
        }
    }

    fn tools(self, machine: crate::config::MachineConf) -> Vec<String> {
        match self {
            Billing(_) => machine.allow_provider_agents,
            Setup(_) => machine.worker_setup_agents,
            _ => unreachable!(),
        }
    }

    fn enabled(self, cfg: &Config, name: Option<&str>, tool: &str) -> bool {
        name.is_some_and(|n| self.tools(cfg.machine(n)).iter().any(|t| t == tool))
    }

    fn toggle(self, draft: &mut Draft, name: Option<&str>) -> Result<()> {
        if let Billing(tool) | Setup(tool) = self {
            return self.step(draft, name, !self.enabled(&draft.current, name, tool));
        }
        let next_manual = !manual(&draft.current, name);
        if next_manual == manual(&draft.saved, name) {
            if name == Some(LOCAL) {
                draft.restore(None, "local")?;
            }
            return draft.restore(name, "disabled");
        }
        if name == Some(LOCAL) {
            let automatic = !next_manual;
            if draft.current.defaults.local != automatic {
                draft.set(None, "local", Some(automatic.into()))?;
            }
            if automatic && draft.current.machine(LOCAL).disabled {
                draft.set(name, "disabled", Some(false.into()))?;
            }
            Ok(())
        } else {
            draft.set(name, "disabled", Some(next_manual.into()))
        }
    }

    fn step(self, draft: &mut Draft, name: Option<&str>, up: bool) -> Result<()> {
        let value = self.value(&draft.current, name);
        match self {
            Participation => self.toggle(draft, name),
            Billing(tool) | Setup(tool) => {
                let host = name.ok_or("Choose a computer first")?;
                let mut tools = self.tools(draft.current.machine(host));
                if tools.iter().any(|t| t == tool) == up {
                    return Ok(());
                }
                if up {
                    tools.push(tool.into());
                } else {
                    tools.retain(|t| t != tool);
                }
                let saved = self.tools(draft.saved.machine(host));
                if tools.len() == saved.len() && tools.iter().all(|t| saved.contains(t)) {
                    return draft.restore(name, self.key());
                }
                let value = (!tools.is_empty()).then(|| Value::Array(tools.into_iter().collect()));
                draft.set(name, self.key(), value)
            }
            Tags => Ok(()),
            Weight => {
                let w: f64 = value.parse().unwrap();
                let next = if up { w + 0.25 } else { w - 0.25 };
                self.set(draft, name, &next.to_string())
            }
            Agents | Jobs => {
                let n: u32 = value.parse().unwrap();
                let next = if up { n.checked_add(1) } else { n.checked_sub(1) };
                self.set(draft, name, &next.ok_or("Limit out of range")?.to_string())
            }
        }
    }

    fn set(self, draft: &mut Draft, name: Option<&str>, text: &str) -> Result<()> {
        let value = match self {
            Participation | Billing(_) | Setup(_) => unreachable!(),
            Agents | Jobs => {
                let n: u32 = text.trim().parse().map_err(|_| Error::new("Use a whole number from 0 to 4294967295"))?;
                Value::from(i64::from(n))
            }
            Weight => {
                let n = text
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|w| w.is_finite() && *w > 0.0)
                    .ok_or("Use a finite weight above zero")?;
                Value::from(n)
            }
            Tags => {
                let mut tags = Vec::new();
                for t in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if t.chars().any(char::is_control) {
                        fail!("Tags must fit on one line");
                    }
                    if !tags.contains(&t) {
                        tags.push(t);
                    }
                }
                Value::Array(tags.into_iter().collect::<Array>())
            }
        };
        draft.set(name, self.key(), Some(value))
    }
}

fn manual(cfg: &Config, name: Option<&str>) -> bool {
    name.is_some_and(|n| cfg.machine(n).disabled || (n == LOCAL && !cfg.defaults.local))
}
