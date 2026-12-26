//! Fixed header and keys, a scrolling list, and a live placement preview.
//! All sizing is in terminal cells, including truncation of styled text.

use super::fleet::{Stage, TOOLS};
use super::form::{Field, Form};
use super::report::{self, login, CORE_HELP, FIRST, SLOW_HELP};
use super::{clean, Panel};
use crate::pool::agent::{Method, Readiness};
use crate::pool::{Kind, Load, Machine, LOCAL};
use crate::ui::{self, accent, bold, dim, fit, pad, pad_left, warn, width, Tone};

fn spread(left: &str, right: &str, cols: usize) -> String {
    let n = cols.saturating_sub(width(right) + 1);
    if n < 8 {
        return fit(left, cols);
    }
    format!("{} {right}", pad(&fit(left, n), n))
}

fn mark(selected: bool, label: &str) -> String {
    if selected {
        accent(format!("> {label}"))
    } else {
        format!("  {label}")
    }
}

fn reading(l: Option<&Load>, what: fn(&Load) -> f64, cells: usize) -> String {
    let Some(l) = l else { return pad_left(&dim("-"), cells) };
    let share = what(l);
    let pct = format!("{:.0}%", share * 100.0);
    if cells > 6 {
        format!("{} {}", ui::meter(share, cells - 6, ui::level(share)), pad_left(&fit(&pct, 5), 5))
    } else {
        pad_left(&ui::paint(ui::level(share), fit(&pct, cells)), cells)
    }
}

fn status(s: Option<Readiness>) -> String {
    let tone = match s {
        Some(Readiness::Ready(Method::Provider)) => Tone::Warn,
        Some(Readiness::Ready(_)) => Tone::Good,
        Some(Readiness::SignedOut | Readiness::Missing | Readiness::SlowPath | Readiness::Refresh) => Tone::Warn,
        _ => Tone::Dim,
    };
    ui::paint(tone, login(s))
}

fn cell(s: &str, w: usize) -> String {
    pad(&fit(s, w), w)
}

fn shortcuts(keys: &[(&str, &str)]) -> String {
    keys.iter().map(|(key, action)| format!("{} {action}", accent(key))).collect::<Vec<_>>().join("   ")
}

impl Panel {
    pub fn render(&self, columns: usize, height: usize) -> Vec<String> {
        let w = columns.saturating_sub(4);
        let big = height >= 30 && w >= 93;
        let mut lines = Vec::new();
        if height >= 21 {
            lines.push(String::new());
        }
        let title = match &self.form {
            Some(f) => {
                f.name.as_deref().map(|s| format!("Edit {}", clean(s))).unwrap_or_else(|| "Pool defaults".into())
            }
            None => "Pool settings".into(),
        };
        let title =
            if w >= 53 { format!("{}  {}", ui::paint(Tone::Badge, " herdr-pool "), bold(title)) } else { bold(title) };
        let state = match self.fleet.stage {
            _ if self.draft.dirty() => warn("Unsaved changes"),
            Stage::Starting => dim("Finding computers"),
            Stage::Checking => dim("Checking logins"),
            Stage::NoCore => warn("hc unavailable"),
            Stage::TimedOut => warn("Discovery timed out"),
            Stage::Ready => {
                let online = self.fleet.machines.iter().filter(|m| m.reachable()).count();
                dim(format!("{online} of {} connected", self.fleet.machines.len()))
            }
        };
        lines.push(spread(&title, &state, w));
        if height >= 16 {
            lines.push(String::new());
        }

        let mut bottom = self.keys(w);
        if self.discard {
            bottom = vec![warn("Discard unsaved changes?"), shortcuts(&[("y", "Discard"), ("Esc", "Keep editing")])];
        } else if !self.notice.is_empty() {
            bottom.insert(0, self.notice.clone());
        }
        let mut preview = self.placement(w, big);
        if height < 16 {
            preview.clear();
        }
        let room = height.saturating_sub(lines.len() + bottom.len() + preview.len());
        let mut body = match &self.form {
            Some(f) => self.settings(f, w, room, big),
            None => self.overview(w, room, big),
        };
        body.truncate(room);
        lines.extend(body);
        if big && lines.len() + 2 + preview.len() + bottom.len() < height {
            lines.push(String::new());
        }
        lines.extend(preview);
        let end = height.saturating_sub(bottom.len());
        if height >= 22 && w >= 65 && end >= lines.len() + 3 {
            lines.resize(end - 2, String::new());
            let d = &self.draft.current.defaults;
            let defaults = format!("Defaults   {} agents   {} jobs", d.max_agents, d.max_jobs);
            let path = clean(&crate::onboard::tilde(&crate::config::path().to_string_lossy()));
            let path = if width(&path) + width(&defaults) + 2 <= w { path } else { String::new() };
            lines.push(dim(spread(&defaults, &path, w)));
        }
        lines.resize(end, String::new());
        lines.extend(bottom);
        lines.truncate(height);
        lines.into_iter().map(|s| format!("  {}", fit(&s, w))).collect()
    }

    fn keys(&self, w: usize) -> Vec<String> {
        let arrows = if ui::g().arrow == "→" { "↑↓" } else { "j/k" };
        let adjust = if ui::g().arrow == "→" { "←→" } else { "+/-" };
        if let Some(f) = &self.form {
            if f.input.is_some() {
                return vec![shortcuts(&[("Enter", "Apply"), ("Esc", "Cancel"), ("Ctrl-U", "Clear")])];
            }
            return if w >= 67 {
                vec![shortcuts(&[
                    (arrows, "Select"),
                    (adjust, "Adjust"),
                    ("Enter", "Edit"),
                    ("x", "Reset"),
                    ("s", "Save"),
                    ("Esc", "Back"),
                ])]
            } else {
                vec![
                    shortcuts(&[(arrows, "Move"), (adjust, "Set"), ("Enter", "Edit")]),
                    shortcuts(&[("x", "Reset"), ("s", "Save"), ("Esc", "Back")]),
                ]
            };
        }
        if w < 56 {
            return vec![
                shortcuts(&[(arrows, "Move"), ("Enter", "Edit"), ("d", "Defaults")]),
                shortcuts(&[("s", "Save"), ("r", "Refresh"), ("q", "Quit")]),
            ];
        }
        let edit = shortcuts(&[(arrows, "Select"), ("Enter", "Edit"), ("d", "Defaults"), ("p", "Spare laptop")]);
        let commands = shortcuts(&[("r", "Refresh"), ("s", "Save"), ("q", "Quit")]);
        if w >= width(&edit) + width(&commands) + 4 {
            vec![spread(&edit, &commands, w)]
        } else {
            vec![edit, commands]
        }
    }

    fn overview(&self, w: usize, room: usize, big: bool) -> Vec<String> {
        let mut rows = Vec::new();
        let i = self.index();
        let machines = &self.fleet.machines;
        let m = &machines[i];
        let narrow = w < 69;
        let reading_w = if w >= 95 { 14 } else { 5 };
        let tags = w >= 108;
        let name_w = w.saturating_sub(47 + 2 * reading_w + if tags { 15 } else { 0 }).min(30);
        if !narrow && room >= 4 {
            rows.push(dim(format!(
                "{}  {}  {}  Agents   Jobs  {}  {}{}",
                pad("  Computer", name_w),
                pad_left("CPU", reading_w),
                pad_left("RAM", reading_w),
                pad("Codex", 12),
                pad("Claude", 12),
                if tags { "  Tags" } else { "" }
            )));
        } else if room >= 4 {
            rows.push(dim("  Computer    Agents   Jobs"));
        }
        if big {
            rows.push(String::new());
        }
        let details = self.details(i, m, w, big, narrow);
        let count = room.saturating_sub(rows.len() + details.len() + 1).max(1).min(machines.len());
        let start = i.saturating_sub(count / 2).min(machines.len() - count);
        for (index, m) in machines.iter().enumerate().skip(start).take(count) {
            let name = clean(&m.name);
            let name = if m.conf.disabled { format!("{name} (manual)") } else { name };
            let name = mark(i == index, &name);
            let name = cell(&name, if narrow { 12 } else { name_w });
            let slots = |k| {
                let cap = m.cap(k, &self.draft.current.defaults);
                let used = m.used(k);
                let text = format!("{used}/{cap}");
                if used >= cap {
                    warn(text)
                } else {
                    text
                }
            };
            let line = if matches!(self.fleet.stage, Stage::NoCore | Stage::TimedOut) {
                format!("{name}  {}", dim("Unknown"))
            } else if self.fleet.stage == Stage::Starting || m.state == "checking" {
                format!("{name}  {}", dim("Checking"))
            } else if !m.reachable() {
                let label = match report::state(m) {
                    "needs_login" => "hc login",
                    "unlinked" => "Unlinked",
                    "connecting" => "Connecting",
                    "unresponsive" => "No reply",
                    "usage_unknown" => "Slots unknown",
                    _ => "Offline",
                };
                let help = if w >= 69 { format!("  {}", dim(report::connection(m))) } else { String::new() };
                format!("{name}  {}{help}", warn(label))
            } else if narrow {
                format!("{name}  {}  {}", pad_left(&slots(Kind::Agent), 6), pad_left(&slots(Kind::Job), 5))
            } else {
                let [codex, claude] = self.fleet.facts[index].login.map(status);
                let tags = if tags { format!("  {}", dim(clean(&m.conf.tags.join(", ")))) } else { String::new() };
                format!(
                    "{name}  {}  {}  {}  {}  {}  {}{tags}",
                    reading(m.load.as_ref(), report::cpu, reading_w),
                    reading(m.load.as_ref(), report::memory, reading_w),
                    pad_left(&fit(&slots(Kind::Agent), 6), 6),
                    pad_left(&fit(&slots(Kind::Job), 5), 5),
                    cell(&codex, 12),
                    cell(&claude, 12)
                )
            };
            rows.push(line);
        }
        if count < machines.len() {
            rows.push(dim(format!("  {} of {} computers", i + 1, machines.len())));
        } else {
            rows.push(String::new());
        }
        rows.extend(details);
        rows
    }

    fn details(&self, i: usize, m: &Machine, w: usize, big: bool, narrow: bool) -> Vec<String> {
        let mut info = Vec::new();
        match self.fleet.stage {
            Stage::NoCore | Stage::TimedOut => {
                let help = if self.fleet.stage == Stage::TimedOut { SLOW_HELP } else { CORE_HELP };
                info.extend(ui::wrap(help, w).into_iter().map(warn));
                info.push(dim("You can still edit settings."));
                return info;
            }
            Stage::Starting => return vec![dim("Reading computers and running jobs from hc")],
            _ => {}
        }
        if self.fleet.machines.len() == 1 {
            info.push(bold("Only this computer is connected"));
            info.extend(ui::wrap(FIRST, w));
            if big {
                info.push(String::new());
            }
        }
        let mut detail = vec![bold(clean(&m.name))];
        if m.name == LOCAL {
            detail.push("This computer".into());
        }
        if m.conf.disabled {
            detail.push(warn("Manual only"));
        }
        if let Some(l) = &m.load {
            detail.push(format!("{} cores", l.ncpu));
            if l.mem_gb > 0.0 {
                detail.push(format!("{:.0} GB", l.mem_gb));
            }
        }
        detail.push(format!("Weight {}", m.conf.weight.unwrap_or(1.0)));
        if !m.conf.tags.is_empty() && w < 108 {
            detail.push(format!("Tags {}", clean(&m.conf.tags.join(", "))));
        }
        info.push(detail.join("   "));
        if !m.reachable() {
            info.extend(ui::wrap(&report::connection(m), w).into_iter().map(warn));
            return info;
        }
        let statuses = self.fleet.facts[i].login;
        if big {
            let capacity = |kind| m.cap(kind, &self.draft.current.defaults).saturating_sub(m.used(kind));
            let mode = if m.conf.disabled { "Pinned starts only" } else { "Automatic placement" };
            info.push(format!(
                "{mode}   {} free agent slots   {} free job slots",
                capacity(Kind::Agent),
                capacity(Kind::Job)
            ));
        }
        if narrow {
            info.push(format!(
                "CPU {}  RAM {}",
                reading(m.load.as_ref(), report::cpu, 5),
                reading(m.load.as_ref(), report::memory, 5)
            ));
            for (name, s) in ["Codex", "Claude"].into_iter().zip(statuses) {
                info.push(format!("{} {}", pad(name, 7), status(s)));
            }
        }
        if self.fleet.facts[i].tools.git == Some(false) {
            info.push(warn("Install Git or check the login PATH before sending a checkout."));
        } else if statuses == [Some(Readiness::Missing); 2]
            && self.fleet.facts.iter().any(|f| f.login.iter().flatten().any(|s| s.verified()))
        {
            info.push(dim("Builds and tests need no agent login."));
        } else {
            for (tool, s) in TOOLS.into_iter().zip(statuses) {
                let Some(s) = s else { continue };
                let remedy = report::remedy(tool, s, m);
                if !remedy.is_empty() {
                    let optional = s == Readiness::Missing && statuses.iter().flatten().any(|other| other.verified());
                    let tone = if optional { Tone::Dim } else { Tone::Warn };
                    info.extend(ui::wrap(&remedy, w).into_iter().map(|line| ui::paint(tone, line)));
                }
            }
        }
        if self.fleet.compatible(i) == Some(false) {
            info.push(dim("Different OS or architecture. Builds from here need a match."));
        }
        if big {
            info.push(dim("CPU shows one-minute load per core. RAM shows memory in use."));
        }
        info
    }

    fn settings(&self, form: &Form, w: usize, room: usize, big: bool) -> Vec<String> {
        let mut rows = Vec::new();
        let name = form.name.as_deref();
        let field = form.selected();
        let narrow = w < 52;
        let value_w = (w / 3).clamp(10, 30);
        if big {
            let scope = match name {
                None => "Computers inherit these limits unless they have an override.",
                Some(_) if matches!(field, Field::Setup(_)) => {
                    "Applies to this agent on this computer. Without a ready worker, setup stays beside the agent."
                }
                Some(LOCAL) => "This computer inherits pool defaults until you override them.",
                Some(_) if matches!(field, Field::Billing(_)) => {
                    "API permissions apply to automatic runs. A pinned --on choice applies only once."
                }
                Some(_) => "Slot limits apply to automatic placement and pinned starts.",
            };
            rows.push(dim(scope));
            rows.push(String::new());
        }
        if !narrow {
            rows.push(dim(format!("{}  {}  Source", pad("  Setting", 16), pad("Value", value_w))));
        }
        let help = ui::wrap(field.help(), w);
        let reserved = 1 + help.len() + usize::from(narrow || form.input.is_some() || matches!(field, Field::Agents | Field::Jobs));
        let count = room.saturating_sub(rows.len() + reserved).max(1).min(form.fields().len());
        let start = form.row.saturating_sub(count - 1);
        for (j, f) in form.fields().iter().enumerate().skip(start).take(count) {
            let val = clean(&f.value(&self.draft.current, name));
            let old = clean(&f.value(&self.draft.saved, name));
            let label = mark(form.row == j, f.title());
            let display = if val.is_empty() { "None" } else { &val };
            let display = if old != val {
                warn(display)
            } else if form.row == j {
                accent(display)
            } else {
                display.into()
            };
            let source = f.source(&self.draft, name);
            let prev = if old != val {
                format!("   was {}", if old.is_empty() { "None" } else { &old })
            } else {
                String::new()
            };
            if narrow {
                rows.push(format!("{} {display}", pad(&label, 14)));
            } else {
                rows.push(format!("{}  {}  {source}{}", pad(&label, 16), cell(&display, value_w), dim(prev)));
            }
        }
        rows.push(String::new());
        if let Some(edit) = &form.input {
            let (left, right) = edit.parts();
            let mut left = clean(&left);
            let budget = w.saturating_sub(width(field.title()) + 6);
            if width(&left) > budget {
                let mut tail: Vec<_> = left.chars().rev().collect();
                let mut n = 0;
                tail.retain(|c| {
                    n += unicode_width::UnicodeWidthChar::width(*c).unwrap_or(0);
                    n <= budget
                });
                left = tail.into_iter().rev().collect();
            }
            rows.push(format!("{}  {}{}{}", bold(field.title()), left, accent("_"), clean(&right)));
        } else if narrow {
            rows.push(dim(field.source(&self.draft, name)));
        } else if let Some(m) = name.and_then(|n| self.fleet.machines.iter().find(|m| {
            self.fleet.stage.has_snapshot() && m.name == n && m.reachable()
        })) {
            if matches!(field, Field::Agents | Field::Jobs) {
                let (kind, label) = if field == Field::Agents { (Kind::Agent, "agent") } else { (Kind::Job, "job") };
                let active = crate::out::plural(m.used(kind) as usize, label);
                let cap = m.cap(kind, &self.draft.current.defaults);
                let room = cap.saturating_sub(m.used(kind));
                rows.push(bold(format!(
                    "{active} running   Limit {cap}   {} free",
                    crate::out::plural(room as usize, "slot")
                )));
            }
        }
        rows.extend(help.into_iter().map(dim));
        rows
    }

    fn placement(&self, w: usize, big: bool) -> Vec<String> {
        if !self.fleet.stage.has_snapshot() {
            return Vec::new();
        }
        let picks = self.fleet.preview(&self.draft.current);
        let before = self.draft.dirty().then(|| self.fleet.preview(&self.draft.saved));
        let heading = if before.is_some() { "Preview after saving" } else { "Next placement" };
        let right = if w >= 55 { dim("From a Git checkout here") } else { String::new() };
        let mut rows = vec![String::new(), spread(&bold(heading), &right, w)];
        if big {
            rows.push(String::new());
        }
        let names = ["Codex", "Claude", "Build / test"];
        let target_w = if w >= 92 {
            24
        } else if before.is_some() {
            21
        } else {
            15
        };
        let label = |p: &super::fleet::Pick| clean(p.machine.as_deref().unwrap_or("None"));
        for (i, pick) in picks.iter().enumerate() {
            let mut value = if pick.machine.is_some() { accent(label(pick)) } else { warn(label(pick)) };
            if let Some(old) = &before {
                if old[i].machine != pick.machine {
                    value = format!("{} {} {value}", dim(label(&old[i])), ui::g().arrow);
                }
            }
            let reason = if w >= 53 { format!("  {}", dim(&pick.reason)) } else { String::new() };
            let mut line = format!("  {}  {}{reason}", pad(names[i], 12), cell(&value, target_w));
            if big {
                if let Some(m) = self.fleet.machines.iter().find(|m| Some(&m.name) == pick.machine.as_ref()) {
                    if let Some(l) = &m.load {
                        line = spread(
                            &line,
                            &dim(format!(
                                "{:.0}% CPU   {:.0}% RAM   Weight {}",
                                report::cpu(l) * 100.0,
                                report::memory(l) * 100.0,
                                m.conf.weight.unwrap_or(1.0)
                            )),
                            w,
                        );
                    }
                }
            }
            rows.push(line);
        }
        if big {
            rows.push(String::new());
        }
        if w >= 53 {
            let routes = report::routes(&picks);
            if routes.is_empty() {
                rows.push(dim("Builds and tests can use a worker without an agent login."));
            }
            rows.extend(routes.into_iter().map(dim));
        }
        rows
    }
}
