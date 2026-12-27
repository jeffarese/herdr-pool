//! Build bounded frames independent of the terminal. Never print raw hc
//! diagnostics, account responses or terminal contents.
use super::computer::Computer;
use super::{Focus, Panel};
use crate::error::Result;
use crate::out::plural;
use crate::readiness::{self, AgentState};
use crate::ui::{self, Tone};
use serde_json::json;
use std::io::{self, Write};
use unicode_width::UnicodeWidthChar;

pub(super) fn rule(width: usize) -> String {
    ui::dim(if ui::g().pipe == "|" { "-" } else { "─" }.repeat(width))
}

pub(super) fn sides(left: &str, right: &str, width: usize) -> String {
    let n = width.saturating_sub(ui::width(right));
    if n < 8 {
        return ui::fit(left, width);
    }
    format!("{}{}", ui::pad(&ui::fit(left, n.saturating_sub(1)), n), right)
}

fn heading(p: &Panel, rows: &[Computer<'_>], width: usize) -> String {
    let logo = ui::paint(Tone::Badge, " herdr-pool ");
    let status = if p.lost {
        ui::bad("Disconnected")
    } else if rows.is_empty() {
        ui::dim("Connecting")
    } else if !p.pending.is_empty() {
        ui::warn(format!("Checking {}", p.pending.len()))
    } else {
        ui::good(format!("{} Live", ui::g().dot))
    };
    let mut parts = Vec::new();
    if !rows.is_empty() && !p.lost {
        let online = rows.iter().filter(|r| r.machine.reachable()).count();
        parts.push(format!("{online}/{} online", rows.len()));
        let mut agents = 0;
        let mut jobs = 0;
        let mut reserved = 0;
        let mut read = 0;
        for cap in rows.iter().filter_map(|r| r.capacity) {
            agents += cap.agents.live as usize;
            jobs += cap.jobs.live as usize;
            reserved += cap.jobs.pending as usize + cap.agents.pending as usize;
            read += 1;
        }
        // A missing computer can still be running a check. Only give
        // totals when all computers could report their reservations.
        if read == rows.len() {
            parts.push(plural(agents, "agent"));
            parts.push(plural(jobs, "job"));
            if reserved != 0 {
                parts.push(format!("{reserved} reserved"));
            }
        } else if online < rows.len() {
            parts.push("Activity incomplete".into());
        } else {
            parts.push(format!("{read}/{online} reporting"));
        }
    }
    let sep = format!(" {} ", ui::g().sep);
    let mut left = logo;
    for (i, part) in parts.iter().enumerate() {
        let gap = if i == 0 { "  " } else { &sep };
        if ui::width(&left) + ui::width(part) + ui::width(gap) + ui::width(&status) + 2 <= width {
            left += gap;
            left += part;
        }
    }
    sides(&left, &status, width)
}

fn percent(share: f64, pressure: f64) -> String {
    ui::paint(ui::level(pressure), format!("{:.0}%", share * 100.0))
}

fn load(row: &Computer<'_>) -> (String, String) {
    match (row.load_per_core(), row.load) {
        (Some(cpu), Some(l)) => {
            let free = f64::from(l.mem_free) / 100.0;
            (percent(cpu, cpu), percent(free, 1.0 - free))
        }
        _ => (ui::dim("?"), ui::dim("?")),
    }
}

/// Numbered computers often differ only at the end of the alias.
fn short_name(name: &str, width: usize) -> String {
    if name.is_ascii() && name.len() > width && width >= 8 {
        format!("{}{}", ui::fit(name, width - 4), &name[name.len() - 4..])
    } else {
        ui::fit(name, width)
    }
}

fn table(p: &Panel, rows: &[Computer<'_>], width: usize, height: usize) -> (Vec<String>, usize) {
    let compact = width < 68;
    let wide = width >= 100;
    let stride = if compact && height >= 5 { 2 } else { 1 };
    let count = rows.len().min((height.saturating_sub(1) / stride).max(1));
    let first = p.selected.saturating_sub(count / 2).min(rows.len().saturating_sub(count));
    let prefix = if count < rows.len() { format!("{}-{} of {}", first + 1, first + count, rows.len()) } else { String::new() };
    let meter = if width >= 112 { 7 } else { 0 };
    let extra = if meter > 0 { meter + 1 } else { 0 };
    // At 120 columns leave room for both the job and its helper role.
    let name_width = width.saturating_sub(64).clamp(10, if wide { 16 } else { 20 });
    let mut lines = Vec::new();
    if compact {
        lines.push(sides(&ui::dim("COMPUTERS"), &ui::dim(prefix), width));
    } else {
        let columns = |[name, role, cpu, ram, agents, jobs, state, work]: [&str; 8]| {
            let mut line = format!(
                "{}  {}  {}  {}  {}  {}  {}",
                ui::pad(name, name_width + 2),
                ui::pad(role, 11),
                ui::pad_left(&ui::fit(cpu, 4 + extra), 4 + extra),
                ui::pad_left(ram, 8 + extra),
                ui::pad_left(&ui::fit(agents, 6), 6),
                ui::pad_left(&ui::fit(jobs, 7), 7),
                state
            );
            if wide {
                line = format!("{}  {work}", ui::pad(&line, name_width + 64 + 2 * extra));
            }
            line
        };
        let title = if prefix.is_empty() { "  COMPUTER".to_string() } else { format!("  {prefix}") };
        lines.push(ui::dim(columns([&title, "ROLE", "CPU", "FREE RAM", "AGENTS", "JOBS", "STATE", "WORK"])));
        for (i, row) in rows.iter().enumerate().skip(first).take(count) {
            let (mut cpu, mut ram) = load(row);
            if let Some(l) = row.load.filter(|_| meter > 0) {
                let pressure = row.load_per_core().unwrap_or_default();
                let free = f64::from(l.mem_free) / 100.0;
                cpu = format!("{} {}", ui::meter(pressure, meter, ui::level(pressure)), ui::pad_left(&cpu, 4));
                ram = format!("{} {}", ui::meter(free, meter, ui::level(1.0 - free)), ui::pad_left(&ram, 4));
            }
            let name = if row.machine.on.is_none() && crate::activity::safe_name(&row.machine.host) && row.machine.host != row.name {
                format!("{} ({})", row.name, row.machine.host)
            } else {
                row.name.into()
            };
            let name = short_name(&name, name_width);
            let label = if i == p.selected { ui::accent(ui::bold(format!("> {name}"))) } else { format!("  {name}") };
            let work = row.work.first().map_or_else(
                || ui::dim("-"),
                |g| {
                    let kind = if g.hosted { g.task.agent.as_deref().unwrap_or(&g.task.kind) } else { "helper" };
                    let more = if row.work.len() > 1 { format!(" +{}", row.work.len() - 1) } else { String::new() };
                    format!("{} {} {kind}{more}", g.task.job, ui::g().sep)
                },
            );
            lines.push(columns([&label, row.role(), &cpu, &ram, &row.occupancy(true), &row.occupancy(false), &row.state(), &work]));
        }
    }
    if compact {
        for (i, row) in rows.iter().enumerate().skip(first).take(count) {
            let state = row.state();
            let alias = short_name(row.name, width.saturating_sub(ui::width(&state) + 3).max(6));
            let name = if i == p.selected { ui::accent(ui::bold(format!("> {alias}"))) } else { format!("  {alias}") };
            lines.push(sides(&name, &state, width));
            if stride == 2 {
                let (cpu, ram) = load(row);
                lines.push(format!("  {}   CPU {cpu}   {ram} free   {} jobs", row.role(), row.occupancy(false)));
            }
        }
    }
    (lines, count)
}

fn slots(row: &Computer<'_>, agents: bool) -> String {
    let name = if agents { "Agents" } else { "Jobs" };
    let Some((slots, max)) = row.slots(agents) else { return format!("{name} unknown") };
    if !row.enabled(agents) && slots.used() == 0 {
        return format!("{name} off");
    }
    let mut text = format!("{name}  {}/{} live", slots.live, max);
    if slots.pending != 0 {
        text += &format!(" + {} reserved", slots.pending);
    }
    let blocked = if agents { &row.info.agent_unavailable } else { &row.info.compute_unavailable };
    let free = max.saturating_sub(slots.used());
    if !row.enabled(agents) {
        text += " (draining)";
    } else if row.load.is_some() && (blocked.is_none() || free == 0) {
        let room = format!("{free} free");
        let available = if free == 0 { ui::warn(room) } else { ui::bold(room) };
        text += &format!(", {available}");
    }
    text
}

pub(super) fn wrap(lines: &mut Vec<String>, text: &str, width: usize, indent: usize) {
    let width = width.saturating_sub(indent).max(1);
    if ui::width(text) <= width {
        lines.push(format!("{:indent$}{text}", ""));
        return;
    }
    // Wrapped rows may be drawn independently. Don't carry style across
    // rows, and preserve the end of a long terminal address in details.
    for line in ui::wrap(&ui::strip(text), width) {
        let mut used = 0;
        let mut start = 0;
        for (i, c) in line.char_indices() {
            let size = c.width().unwrap_or_default();
            if used + size > width && i > start {
                lines.push(format!("{:indent$}{}", "", &line[start..i]));
                start = i;
                used = 0;
            }
            used += size;
        }
        lines.push(format!("{:indent$}{}", "", &line[start..]));
    }
}

fn resources(row: &Computer<'_>, width: usize, expanded: bool) -> Vec<String> {
    let mut lines = Vec::new();
    let sep = ui::g().sep;
    let title = format!("{}  {}", ui::bold(row.name), ui::dim(row.info.role));
    let hardware = row.load.map_or_else(String::new, |l| {
        let mut out = plural(l.ncpu as usize, "core");
        if l.mem_gb > 0.0 {
            out += &format!(" {sep} {:.0} GB", l.mem_gb);
        }
        ui::dim(out)
    });
    if ui::width(&title) + ui::width(&hardware) + 1 > width {
        wrap(&mut lines, &title, width, 0);
        if !hardware.is_empty() {
            lines.push(hardware);
        }
    } else {
        lines.push(sides(&title, &hardware, width));
    }
    if !row.machine.reachable() || row.lost {
        let message = if row.lost {
            "hc connection lost. Last readings are stale."
        } else {
            match row.machine.state.as_str() {
                "needs_login" => "hc needs a login on this computer.",
                "connecting" => "hc is still connecting.",
                _ => "Computer offline. Its capacity is unknown.",
            }
        };
        wrap(&mut lines, &ui::warn(message), width, 0);
        let fix =
            if !row.lost && row.machine.state == "needs_login" { format!("hc machine login {}", row.name) } else { "hc machine ls".into() };
        wrap(&mut lines, &format!("{} {fix}   {sep}   r to retry", ui::g().arrow), width, 0);
        return lines;
    }
    if row.checking {
        lines.push(ui::dim("Checking capacity and agent logins..."));
        return lines;
    }
    if let Some(l) = row.load {
        let cpu = row.load_per_core().unwrap_or(0.0);
        let free = f64::from(l.mem_free) / 100.0;
        let (cpu_pct, ram_pct) = load(row);
        let bar = if expanded {
            width.saturating_sub(17).min(24)
        } else if width >= 58 {
            10
        } else {
            5
        };
        if expanded {
            lines.push(String::new());
            lines.push(format!("CPU       {} {}", ui::meter(cpu, bar, ui::level(cpu)), ui::pad_left(&cpu_pct, 4)));
            lines.push(format!("RAM free  {} {}", ui::meter(free, bar, ui::level(1.0 - free)), ui::pad_left(&ram_pct, 4)));
        } else {
            let cpu = format!("CPU {} {}", ui::meter(cpu, bar, ui::level(cpu)), cpu_pct);
            let ram = format!("RAM free {} {}", ui::meter(free, bar, ui::level(1.0 - free)), ram_pct);
            wrap(&mut lines, &format!("{cpu}   {ram}"), width, 0);
        }
    } else {
        let note = if row.stale { "Stale reading" } else { "Load unavailable" };
        wrap(&mut lines, &ui::warn(format!("{note}. Press r to retry.")), width, 0);
    }
    if !row.info.capacity_known {
        wrap(&mut lines, &ui::warn("Capacity unknown. Check hc machine ls and herdr-pool doctor."), width, 0);
        return lines;
    }
    let limits = row.info.limits;
    if row.python == Some(false) {
        wrap(&mut lines, &ui::warn("Install Python 3 for agent checks."), width, 0);
        wrap(&mut lines, "Run herdr-pool doctor --refresh", width, 0);
    }
    if expanded {
        lines.push(String::new());
        lines.push(ui::accent("Capacity"));
        wrap(&mut lines, &slots(row, true), width, 0);
        wrap(&mut lines, &slots(row, false), width, 0);
        lines.push(String::new());
        lines.push(ui::accent("Limits for new work"));
        lines.push(format!("Min free RAM     {}%", limits.min_free_pct));
        lines.push(format!("Max load/core    {:.2} for jobs", limits.max_load_per_core));
    } else {
        wrap(&mut lines, &format!("{}  {sep}  {}", slots(row, true), slots(row, false)), width, 0);
        wrap(
            &mut lines,
            &ui::dim(format!("Min free RAM {}%  {sep}  Max load/core {:.2}", limits.min_free_pct, limits.max_load_per_core)),
            width,
            0,
        );
    }
    if row.info.paused {
        wrap(&mut lines, &ui::warn("Paused. Current work can finish."), width, 0);
    } else if row.machine.conf.disabled {
        wrap(&mut lines, &ui::warn(format!("Manual placement only. Use --on {}.", row.name)), width, 0);
    } else if row.info.role == "coordinator" {
        wrap(&mut lines, "This computer only sends work.", width, 0);
    } else if matches!(row.info.role, "native" | "not enrolled") {
        wrap(&mut lines, "Set up sharing with herdr-pool init --share.", width, 0);
    } else if row.load.is_some() {
        let mut reasons = Vec::new();
        for (agents, issue) in [(true, &row.info.agent_unavailable), (false, &row.info.compute_unavailable)] {
            if let Some(reason) = issue.as_deref().filter(|_| row.enabled(agents)) {
                if !reasons.contains(&reason) {
                    reasons.push(reason);
                }
            }
        }
        if !reasons.is_empty() {
            let mut note = reasons.join(", ");
            if note == "high CPU load" && row.enabled(true) && row.info.agent_unavailable.is_none() {
                note += " blocks compute only";
            }
            wrap(&mut lines, &ui::warn(note), width, 0);
        }
    }
    if !row.helpers.is_empty() {
        if expanded {
            lines.push(String::new());
        }
        wrap(&mut lines, &format!("{}  {}", ui::accent("Helpers"), row.helpers.join(", ")), width, 0);
    }
    lines
}

fn agent(name: &str, state: AgentState) -> String {
    let label = state.label();
    let colored = match state {
        AgentState::SignedIn => ui::good(label),
        AgentState::SignedOut | AgentState::Expired | AgentState::Missing => ui::bad(label),
        _ => ui::warn(label),
    };
    format!("{} {colored}", ui::bold(name))
}

fn logins(row: &Computer<'_>, width: usize, expanded: bool) -> Vec<String> {
    let mut lines = Vec::new();
    if row.agents.is_empty() {
        return lines;
    }
    let sep = format!("  {}  ", ui::g().sep);
    let list = row.agents.iter().map(|(name, state)| agent(name, *state)).collect::<Vec<_>>().join(&sep);
    if expanded {
        lines.push(ui::accent("Agent logins"));
    } else {
        wrap(&mut lines, &format!("Logins  {list}"), width, 0);
    }
    for (name, state) in &row.agents {
        if expanded {
            wrap(&mut lines, &agent(name, *state), width, 0);
        }
        let fix = match state {
            AgentState::SignedOut | AgentState::Expired => match *name {
                "codex" => "codex login".to_string(),
                "claude" => "claude auth login".to_string(),
                _ => format!("check the {name} login"),
            },
            AgentState::Missing => {
                wrap(&mut lines, &format!("{} Install {name} on {} or check its login PATH.", ui::g().arrow, row.name), width, 0);
                continue;
            }
            AgentState::Unverified if readiness::has_login_check(name) => "herdr-pool doctor --refresh".into(),
            _ => continue,
        };
        wrap(&mut lines, &format!("{} On {} run {fix}", ui::g().arrow, row.name), width, 0);
    }
    lines
}

fn work(row: &Computer<'_>, computers: &[Computer<'_>], width: usize, full: bool, expanded: bool) -> Vec<String> {
    let mut lines = vec![ui::accent(if row.lost { "Last known work" } else { "Work" })];
    if row.work.is_empty() {
        let note = if row.lost || !row.machine.reachable() {
            "Work unknown while disconnected."
        } else if row.checking {
            "Reading activity..."
        } else {
            "No visible pool tasks."
        };
        lines.push(ui::dim(note));
        if row.machine.on.is_none() && computers.len() == 1 {
            wrap(&mut lines, "Connect a computer with herdr-pool init.", width, 0);
        }
        return lines;
    }
    for g in &row.work {
        if expanded {
            lines.push(String::new());
        }
        let mut title = g.task.title();
        if !g.hosted {
            if let Some((name, state)) = g
                .task
                .agent
                .as_deref()
                .and_then(|a| computers.iter().find(|r| r.machine.id == g.task.core_id)?.agents.get(a).map(|state| (a, *state)))
            {
                let place = if g.task.address.contains('/') { g.task.address.clone() } else { format!("local ({})", g.task.address) };
                title = format!("{}  {} on {place} {} {}", ui::bold(&g.task.job), agent(name, state), ui::g().sep, g.task.state_label());
            }
        }
        wrap(&mut lines, &title, width, 0);
        let limit = if full { usize::MAX } else { g.entries.iter().filter(|a| !a.entry.state.complete()).count().max(3) };
        for a in g.entries.iter().take(limit) {
            wrap(&mut lines, &format!("{} {}", ui::g().arrow, a.describe()), width, 2);
        }
        if g.entries.len() > limit {
            lines.push(ui::dim(format!("  {} earlier results in details", g.entries.len() - limit)));
        }
        if g.hosted && g.task.activity_known == Some(false) {
            lines.push(ui::warn("  Local activity unknown"));
        }
    }
    if let Some(task) = row.work.iter().map(|g| g.task).find(|t| t.live && !t.stale && !row.lost) {
        let command = format!("hc attach {}", task.address);
        if expanded {
            lines.push(String::new());
            lines.push(ui::accent(format!("Follow {}", task.job)));
            wrap(&mut lines, &format!("Watch     {command}"), width, 0);
            if matches!(task.kind.as_str(), "agent" | "cmd") && task.job != "unknown" {
                wrap(&mut lines, &format!("Wait      herdr-pool wait {}", task.job), width, 0);
            }
            wrap(&mut lines, "History   herdr-pool ls --all", width, 0);
        } else {
            wrap(&mut lines, &ui::dim(format!("Watch with {command}")), width, 0);
        }
    }
    lines
}

fn details(rows: &[Computer<'_>], index: usize, width: usize, full: bool) -> Vec<String> {
    let row = &rows[index];
    let split = !full && width >= 105;
    // At 120 columns, leave a full line for a fallback and its reason.
    let left = if split { (width * 34 / 100).clamp(38, 60) } else { width };
    let expanded = split || (full && width >= 105);
    let mut about = resources(row, left, expanded);
    let sources = rows
        .iter()
        .filter(|r| r.capacity.and_then(|c| c.policy.as_ref()).is_some_and(|p| p.helpers.contains(&row.machine.id)))
        .map(|r| r.name)
        .collect::<Vec<_>>();
    if row.info.lends_compute && !sources.is_empty() {
        if expanded {
            about.push(String::new());
        }
        wrap(&mut about, &format!("Checks from  {}", sources.join(", ")), left, 0);
    }
    if !row.lost && row.info.capacity_known && !row.info.paused {
        let other_host = rows.iter().find(|h| h.machine.id != row.machine.id && !h.info.hosts.is_empty());
        if row.info.lends_compute && sources.is_empty() && rows.iter().all(|r| r.info.capacity_known) {
            if let Some(host) = other_host {
                wrap(&mut about, &format!("For agent checks, edit {} and add {} to Trusted helpers.", host.name, row.name), left, 0);
            }
        }
        if !row.info.lends_compute && !sources.is_empty() {
            wrap(&mut about, &format!("{} trusts this computer. Turn on Lend compute for checks.", sources[0]), left, 0);
        }
        if let Some(policy) = row.capacity.and_then(|c| c.policy.as_ref()) {
            for h in rows.iter().filter(|h| policy.helpers.contains(&h.machine.id) && h.info.capacity_known && !h.info.lends_compute) {
                wrap(&mut about, &format!("To use {}, edit it and turn on Lend compute.", h.name), left, 0);
            }
        }
    }
    let agents = logins(row, left, expanded);
    if !agents.is_empty() {
        if split || full {
            about.push(String::new());
        }
        about.extend(agents);
    }
    if split {
        let activity = work(row, rows, width - left - 5, false, true);
        about.resize(about.len().max(activity.len()), String::new());
        for (i, line) in about.iter_mut().enumerate() {
            let right = activity.get(i).map_or("", String::as_str);
            *line = format!("{}  {}  {right}", ui::pad(&ui::fit(line, left), left), ui::dim(ui::g().pipe));
        }
    } else {
        about.push(String::new());
        about.extend(work(row, rows, width, full, full));
    }
    about
}

fn help(width: usize) -> Vec<String> {
    let mut lines = vec![ui::bold("Keyboard controls")];
    for line in [
        "Up / Down or k / j    Select a computer, or scroll its details",
        "Enter / Tab           Open details or return to the overview",
        "Left / Right          Change computer without closing details",
        "PgUp / PgDn           Move a page at a time",
        "Home / End            Jump to the start or end",
        "r                     Refresh now and recheck logins",
        "e                     Edit hosting, compute, helpers, pause and limits",
        "s in editor           Review changes before saving to the selected computer",
        "l in editor           Load saved settings and discard the draft",
        "Esc in editor         Cancel an input or discard the draft",
        "Esc                   Back to overview, then quit",
        "q / Ctrl-C            Quit",
    ] {
        wrap(&mut lines, line, width, 0);
    }
    lines.push(String::new());
    lines.push(ui::bold("Reading the pool"));
    for line in [
        "Slots show live + reserved / limit. A pending start uses a slot.",
        "CPU is one-minute load per core. The CPU limit applies to jobs.",
        "Both agents and jobs need enough free RAM. ? means unknown.",
        "An unverified custom agent needs an explicitly selected host.",
        "Use hc machine ls for connections and herdr-pool doctor --refresh for logins.",
        "Use herdr-pool ls --all for earlier results and hc attach <address> to watch.",
    ] {
        wrap(&mut lines, line, width, 0);
    }
    lines
}

fn footer(focus: Focus, width: usize) -> String {
    let short = width < 68;
    let text = match focus {
        Focus::Overview if !short => "Up/Down select   Enter details   e edit   r refresh   ? help   q quit",
        Focus::Overview => "j/k move  e edit  Enter details  ? help  q quit",
        Focus::Details if !short => "Up/Down scroll   Left/Right computer   e edit   Esc back   r refresh   q quit",
        Focus::Details | Focus::Help => "j/k scroll  Esc back  q quit",
    };
    if width < 30 {
        ui::accent("? help  q quit")
    } else {
        ui::accent(text)
    }
}

pub(super) fn frame(p: &mut Panel, width: usize, height: usize) -> Vec<String> {
    if width < 10 || height < 3 {
        p.review_visible = false;
        return vec![if width < ui::width(ui::g().more) { String::new() } else { ui::fit("q quit", width) }];
    }
    let rows = p.computers();
    let mut lines = vec![heading(p, &rows, width)];
    if let Some(editor) = &p.editor {
        let frame = editor.frame(p, &rows, lines, width, height);
        p.scroll = frame.scroll;
        p.page = frame.page;
        p.max_scroll = frame.max;
        p.review_visible = frame.review_visible;
        return frame.lines;
    }
    let body = height.saturating_sub(3);
    let (mut scroll, mut page, mut max) = (0, 1, 0);
    if let Some(note) = &p.notice {
        lines.push(note.line(p, width));
    } else if height >= 27 {
        lines.push(String::new());
    }
    if p.focus == Focus::Help || (p.focus == Focus::Details && !rows.is_empty()) {
        let parts = if p.focus == Focus::Help { help(width) } else { details(&rows, p.selected, width, true) };
        page = (height - 2).saturating_sub(lines.len()).max(1);
        max = parts.len().saturating_sub(page);
        scroll = p.scroll.min(max);
        lines.extend(parts.into_iter().skip(scroll).take(page));
    } else if rows.is_empty() {
        lines.push(String::new());
        if p.lost {
            lines.push(ui::warn("Couldn't reach hc."));
            wrap(&mut lines, "Check hc machine ls or press r to retry.", width, 0);
        } else {
            lines.push(ui::dim("Reading computers and work..."));
        }
    } else {
        if p.notice.is_none() && (19..27).contains(&height) {
            lines.push(String::new());
        }
        let max_rows = if height >= 18 { (height / 3).clamp(4, 10) } else { body.max(2) };
        let (table, count) = table(p, &rows, width, max_rows);
        page = count;
        lines.extend(table);
        let margin = usize::from(height >= 27);
        let available = (height - 2).saturating_sub(lines.len() + 1 + 2 * margin);
        if available > 1 {
            if margin > 0 {
                lines.push(String::new());
            }
            lines.push(rule(width));
            if margin > 0 {
                lines.push(String::new());
            }
            let parts = details(&rows, p.selected, width, false);
            if parts.len() > available {
                lines.extend(parts.into_iter().take(available - 1));
                lines.push(ui::dim("Enter for more"));
            } else {
                lines.extend(parts);
            }
        }
    }
    lines.resize(height - 2, String::new());
    let divider = if max == 0 {
        rule(width)
    } else {
        let position = format!(" {}-{} of {}", scroll + 1, scroll + page, page + max);
        format!("{}{}", rule(width.saturating_sub(ui::width(&position))), ui::dim(position))
    };
    lines.push(divider);
    lines.push(footer(p.focus, width));
    p.scroll = scroll;
    p.page = page;
    p.max_scroll = max;
    lines.into_iter().map(|s| ui::fit(s.trim_end(), width)).collect()
}

pub(super) fn snapshot(p: &Panel, json: bool) -> Result<()> {
    let rows = p.computers();
    let mut out = io::stdout().lock();
    if json {
        let machines: Vec<_> = rows
            .iter()
            .map(|r| {
                let mut item = json!(r.info);
                let extra = json!({
                    "name":r.name, "state":r.status().1, "reachable":r.machine.reachable(),
                    "agents":r.capacity.map(|c|c.agents.live), "jobs":r.capacity.map(|c|c.jobs.live),
                    "readiness":r.agents, "helpers":r.helpers, "python3":r.python, "load":r.load.map(|l|l.load1),
                    "cpus":r.load.map(|l|l.ncpu),"mem_free":r.load.map(|l|l.mem_free),"mem_gb":r.load.map(|l|l.mem_gb)
                });
                if let (Some(row), serde_json::Value::Object(fields)) = (item.as_object_mut(), extra) {
                    row.extend(fields);
                }
                item
            })
            .collect();
        writeln!(out, "{}", json!({"machines":machines,"tasks":p.view.tasks}))?;
    } else {
        writeln!(out, "herdr-pool    {}", plural(rows.len(), "computer"))?;
        for r in &rows {
            writeln!(out, "\n{}    {}    {}", r.name, r.info.role, r.status().1)?;
            let facts = resources(r, 128, false).into_iter().skip(1).chain(logins(r, 128, false));
            for line in facts.filter(|l| !l.is_empty()) {
                writeln!(out, "  {}", ui::strip(&line))?;
            }
        }
        writeln!(out, "\nWork")?;
        let mut any = false;
        for job in rows.iter().flat_map(|r| &r.work).filter(|g| g.hosted) {
            any = true;
            writeln!(out, "  {}", ui::strip(&job.task.title()))?;
            for a in &job.entries {
                writeln!(out, "    {}", ui::strip(&a.describe()))?;
            }
            if job.task.activity_known == Some(false) {
                writeln!(out, "    Local activity unknown")?;
            }
        }
        if !any {
            writeln!(out, "  No visible pool tasks.")?;
        }
        if rows.len() == 1 {
            writeln!(out, "  Connect a computer with herdr-pool init.")?;
        }
    }
    Ok(())
}
