use super::{Computer, Editor, Field, Mode, Panel, Picker, Proposal, FIELDS};
use crate::panel::render::{rule, sides, wrap};
use crate::policy::{Limits, Policy, Work};
use crate::{sharing, ui};

pub(in crate::panel) struct Frame {
    pub lines: Vec<String>,
    pub scroll: usize,
    pub page: usize,
    pub max: usize,
    pub review_visible: bool,
}

fn number(field: Field, limits: Limits) -> String {
    let value = field.number(limits);
    match field {
        Field::Memory => format!("{value}%"),
        Field::Cpu if value.len() < 18 && !value.contains('.') => format!("{value}.00"),
        _ => value,
    }
}

fn on(value: bool) -> String {
    if value {
        "On".into()
    } else {
        "Off".into()
    }
}

impl Proposal {
    fn value(&self, policy: &Policy, field: Field) -> String {
        match field {
            Field::Pause => on(policy.paused),
            Field::Compute => on(policy.lend_compute),
            Field::Agents if policy.agents.is_empty() => "None".into(),
            Field::Helpers if policy.helpers.is_empty() => "None".into(),
            Field::Agents => policy.agents.iter().map(|name| crate::activity::name(name)).collect::<Vec<_>>().join(", "),
            Field::Helpers => policy.helpers.iter().map(|id| self.helper(id)).collect::<Vec<_>>().join(", "),
            _ => number(field, policy.limits),
        }
    }

    fn consequences(&self, row: Option<&Computer<'_>>, width: usize, lines: &mut Vec<String>) {
        let policy = &self.draft;
        let effective = self.caller.narrow(policy.limits);
        let capacity = row.and_then(|r| r.capacity);
        let active = capacity.map_or_else(
            || "Activity unknown".into(),
            |c| {
                let running = c.agents.live.saturating_add(c.jobs.live);
                let held = c.jobs.pending.saturating_add(c.agents.pending);
                format!("{running} running  {}  {held} reserved", ui::g().sep)
            },
        );
        lines.push(sides(&ui::accent("After saving"), &ui::dim(active), width));
        if policy.paused {
            wrap(lines, "No new agents or jobs. Running work and reserved starts can finish.", width, 0);
        } else if self.manual {
            wrap(lines, "This caller allows manual placement only. Use --on to select this computer.", width, 0);
        } else if policy.agents.is_empty() && !policy.lend_compute {
            wrap(lines, "This computer only sends work. Running tasks can finish.", width, 0);
        } else if let Some(cap) = capacity {
            let mut work = Vec::new();
            for (name, kind, used, limit) in [
                ("Agents", policy.agents.first().map(|a| Work::Agent(a)), cap.agents.used(), effective.max_agents),
                ("Jobs", policy.lend_compute.then_some(Work::Compute), cap.jobs.used(), effective.max_jobs),
            ] {
                let state = if let Some(role) = kind {
                    match policy.check(role, self.caller, used, row.and_then(|r| r.load)) {
                        Ok(()) => format!("{} free", limit.saturating_sub(used)),
                        Err(_) if used >= limit => {
                            if used > limit {
                                "draining".into()
                            } else {
                                "at limit".into()
                            }
                        }
                        Err(e) => e.msg,
                    }
                } else if used > 0 {
                    "draining".into()
                } else {
                    "off".into()
                };
                work.push(format!("{name} {state}"));
            }
            wrap(lines, &work.join(&format!("   {}   ", ui::g().sep)), width, 0);
        }
        if let Some(note) = sharing::cold_install_note(policy, effective.max_jobs) {
            wrap(lines, &ui::warn(note), width, 0);
        }
        if let Some(row) = row {
            let active: Vec<_> = row
                .work
                .iter()
                .filter_map(|g| {
                    if g.hosted && g.task.live && !g.task.stale {
                        Some(format!("{} on {}", g.task.job, g.task.address))
                    } else {
                        let a = g.entries.iter().find(|a| !a.stale && a.entry.state == crate::activity::State::Running)?;
                        let kind = match a.entry.kind {
                            crate::activity::Kind::Preparation => "preparation",
                            crate::activity::Kind::Install => "install",
                            crate::activity::Kind::Check => "check",
                            _ => return None,
                        };
                        Some(format!("{} {kind} on {}", g.task.job, a.address.as_ref()?))
                    }
                })
                .collect();
            if !active.is_empty() {
                if width >= 100 {
                    lines.push(String::new());
                    lines.push(ui::accent("Work that continues"));
                    for task in active.iter().take(4) {
                        wrap(lines, task, width, 0);
                    }
                } else {
                    let tasks = active.iter().take(2).cloned().collect::<Vec<_>>().join(&format!("  {}  ", ui::g().sep));
                    lines.push(format!("{}  {tasks}", ui::accent("Continuing")));
                }
            }
        }
    }

    fn review(&self, row: Option<&Computer<'_>>, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        let sep = ui::g().arrow;
        wrap(&mut lines, &format!("Save on {} for all callers. Other computers and local TOML stay unchanged.", self.name), width, 0);
        lines.push(String::new());
        if self.before.is_none() {
            wrap(&mut lines, &ui::warn("Enable sharing on this computer. Only the roles below will be active."), width, 0);
        }
        for field in FIELDS {
            let after = self.value(&self.draft, field);
            let old = self.before.as_ref().map(|p| self.value(p, field));
            if old.as_deref() == Some(&after) {
                continue;
            }
            let change = old.map_or_else(|| after.clone(), |before| format!("{before} {sep} {after}"));
            wrap(&mut lines, &format!("{}  {}", ui::bold(field.label()), change), width, 0);
        }
        lines.push(String::new());
        self.consequences(row, width, &mut lines);
        if self.grants() {
            lines.push(String::new());
            lines.push(ui::accent("What you share"));
            for line in sharing::DISCLOSURE {
                wrap(&mut lines, line, width, 0);
            }
            lines.push(String::new());
            wrap(&mut lines, &ui::bold("Save these participation settings? [y/N]"), width, 0);
        }
        lines
    }
}

fn cell(text: &str, width: usize) -> String {
    ui::pad(&ui::fit(text, width.saturating_sub(1)), width)
}

fn highlight(text: String, selected: bool) -> String {
    if selected {
        ui::accent(ui::bold(format!("> {text}")))
    } else {
        format!("  {text}")
    }
}

fn choices(pick: &Picker, agents: bool, width: usize) -> (Vec<String>, usize) {
    let mut lines = Vec::new();
    let message = if agents {
        "Only select agents you use here. Logins stay on this computer."
    } else {
        "Approved helpers can receive this host's work. Each must also lend compute."
    };
    wrap(&mut lines, message, width, 0);
    lines.push(String::new());
    let cursor = lines.len() + pick.cursor;
    for (i, c) in pick.choices.iter().enumerate() {
        let text = format!("[{}] {}", if c.checked { "x" } else { " " }, c.label);
        let text = if width >= 45 { format!("{}{}", cell(&text, (width / 2).min(42)), c.hint) } else { text };
        lines.push(highlight(text, i == pick.cursor));
    }
    (lines, cursor)
}

impl Editor {
    fn fields(&self, row: Option<&Computer<'_>>, width: usize, tall: bool) -> (Vec<String>, usize) {
        let mut lines = Vec::new();
        let change = &self.change;
        let saved = row.and_then(|r| r.capacity);
        let limit = change.caller.narrow(change.draft.limits);
        let compact = width < 65;
        let scope = if change.before.is_none() {
            "New sharing policy for all callers. Limits start at pool defaults."
        } else {
            "Changes apply to all callers. Your local config stays unchanged."
        };
        wrap(&mut lines, scope, width, 0);
        if tall || !compact {
            lines.push(String::new());
        }
        let label = if compact {
            17
        } else if width >= 100 {
            25
        } else {
            19
        };
        let saved_col = if compact { 0 } else { ((width - 51) / 2).clamp(11, 24) };
        let draft_col = saved_col + 1;
        let caller_col = if width >= 100 { 21 } else { 16 };
        let mut cursor = 0;
        for (i, field) in FIELDS.into_iter().enumerate() {
            if i == 0 || i == 4 {
                if i == 4 {
                    lines.push(String::new());
                }
                let name = if i == 0 { "PARTICIPATION" } else { "LIMITS" };
                let header = if compact {
                    format!("  {}DRAFT", cell(name, label))
                } else {
                    let end = if i == 0 { "SCOPE".into() } else { format!("{}EFFECTIVE", cell("CALLER", caller_col)) };
                    format!("  {}{}{}{end}", cell(name, label), cell("SAVED", saved_col), cell("DRAFT", draft_col))
                };
                lines.push(ui::dim(header));
            }
            let selected = self.cursor == i;
            if selected {
                cursor = lines.len();
            }
            let value = change.value(&change.draft, field);
            let before = match saved {
                Some(c) => c.policy.as_ref().map_or_else(|| "-".into(), |p| change.value(p, field)),
                None => "?".into(),
            };
            let editing = selected && matches!(self.mode, Mode::Number(_));
            let draft = match &self.mode {
                Mode::Number(input) if selected => format!("{input}_"),
                _ => value.clone(),
            };
            let changed = value != before;
            let name = cell(field.label(), label);
            let tail = match field {
                Field::Pause => "All new starts".into(),
                Field::Agents => "Selected logins".into(),
                Field::Compute => "Installs, checks, direct jobs".into(),
                Field::Helpers => "For this host's agents".into(),
                _ => {
                    let caller = number(field, change.caller);
                    let source = if change.overrides[i - 4] { "override" } else { "default" };
                    let effective = number(field, limit);
                    let actual = if effective != value && !selected { ui::warn(&effective) } else { effective };
                    format!("{}{actual}", cell(&format!("{caller} {source}"), caller_col))
                }
            };
            let text = if compact {
                format!("{name}{draft}")
            } else {
                let draft = cell(&draft, draft_col);
                let marked = if changed && !selected { ui::good(draft) } else { draft };
                format!("{name}{}{marked}{tail}", cell(&before, saved_col))
            };
            lines.push(highlight(text, selected));
            if selected && (compact || editing || ui::width(&value) >= draft_col || ui::width(&before) >= saved_col) {
                let full =
                    if editing { format!("Enter value  {draft}") } else { format!("Saved {before}  {}  Draft {value}", ui::g().arrow) };
                wrap(&mut lines, &full, width, 2);
                if compact && i >= 4 {
                    wrap(&mut lines, &format!("Caller {}   Effective {}", number(field, change.caller), number(field, limit)), width, 2);
                }
            }
        }
        wrap(&mut lines, &ui::dim("Caller defaults and overrides can only tighten the saved limits."), width, 0);
        lines.push(String::new());
        change.consequences(row, width, &mut lines);
        if tall {
            lines.push(String::new());
        }
        let hint = match FIELDS[self.cursor] {
            Field::Pause if change.draft.paused => "Turn the pause off to resume accepting tasks.",
            Field::Pause => "Pause to let current work finish without accepting new tasks.",
            Field::Agents => "Choose agent programs. Logins stay on this computer.",
            Field::Compute => "Turn off compute to keep CPU work away while still hosting agents.",
            Field::Helpers => "Each trusted helper also needs to lend compute and have a direct link.",
            Field::AgentCap => "Set 0 to stop new agents. Reserved starts count toward this limit.",
            Field::JobCap => "Set 0 to stop new jobs. Each install, command or check needs a slot.",
            Field::Memory => "Both agents and jobs need this much free RAM, from 0 to 100 percent.",
            Field::Cpu => "Jobs only. 1.0 means one unit of one-minute load per logical CPU.",
        };
        wrap(&mut lines, &ui::dim(hint), width, 0);
        (lines, cursor)
    }

    pub(in crate::panel) fn frame(&self, p: &Panel, rows: &[Computer<'_>], mut lines: Vec<String>, width: usize, height: usize) -> Frame {
        let row = rows.iter().find(|r| r.machine.id == self.change.id);
        let tall = height >= 29;
        let compact = width < 65;
        let agents = FIELDS[self.cursor] == Field::Agents;
        let review = matches!(self.mode, Mode::Review);
        let (title, mut keys) = match self.mode {
            Mode::Fields if compact => ("Edit roles", "Enter change  s review  Esc discard"),
            Mode::Fields => ("Edit participation", "Up/Down move   Enter change   s review   r refresh   Esc discard   q quit"),
            Mode::Number(_) => ("Edit limit", "Enter apply   Ctrl-U clear   Esc cancel"),
            Mode::Pick(_) => {
                (if agents { "Host agents" } else { "Trusted helpers" }, "Up/Down move   Space toggle   Enter apply   Esc cancel")
            }
            Mode::Review if self.change.grants() => ("Review changes", "y agree and save   Enter decline   Esc back"),
            Mode::Review => ("Review changes", "Enter save   Esc back"),
            Mode::Saving => ("Saving changes", "q quit   A submitted write may still finish"),
        };
        let status = if matches!(self.mode, Mode::Saving) {
            ui::warn("Saving...")
        } else if self.change.before.as_ref() != Some(&self.change.draft) {
            ui::warn("Unsaved changes")
        } else {
            ui::dim("No changes")
        };
        if height >= 20 {
            lines.push(String::new());
        }
        lines.push(sides(&format!("{}   {}", ui::accent(title), ui::bold(&self.change.name)), &status, width));
        if tall {
            lines.push(String::new());
        }
        let (parts, selected) = match &self.mode {
            Mode::Pick(pick) => choices(pick, agents, width),
            Mode::Review => (self.change.review(row, width), 0),
            Mode::Saving => (vec![ui::dim("Checking the latest settings and reservations...")], 0),
            _ => self.fields(row, width, tall),
        };
        let mut feedback = Vec::new();
        if !self.message.is_empty() {
            wrap(&mut feedback, &ui::warn(&self.message), width, 0);
        } else if let Some(message) = self.change.blocked(p) {
            wrap(&mut feedback, &ui::warn(message), width, 0);
        }
        let space = height.saturating_sub(lines.len() + 2);
        feedback.truncate(space.saturating_sub(1));
        let page = space.saturating_sub(feedback.len());
        let max = parts.len().saturating_sub(page);
        let scroll = if review {
            p.scroll.min(max)
        } else if selected >= page {
            selected.saturating_sub(page / 2).min(max)
        } else {
            0
        };
        let review_visible = review && scroll == max && page > 0 && width >= 18;
        if review && !review_visible {
            keys = if width < 18 || page == 0 { "Enlarge to save" } else { "PgDn to review   Esc back" };
        }
        lines.extend(parts.into_iter().skip(scroll).take(page));
        lines.resize(height.saturating_sub(2 + feedback.len()), String::new());
        lines.extend(feedback);
        let divider = if max == 0 {
            rule(width)
        } else {
            let at = format!(" {}-{} of {}", scroll + 1, scroll + page, page + max);
            format!("{}{}", rule(width.saturating_sub(ui::width(&at))), ui::dim(at))
        };
        lines.push(divider);
        lines.push(ui::accent(keys));
        let lines = lines.into_iter().map(|line| ui::fit(line.trim_end(), width)).collect();
        Frame { lines, scroll, page, max, review_visible }
    }
}
