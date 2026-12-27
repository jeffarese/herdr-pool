//! Consent, role selection and live prerequisites for shared pools.
//! No transfer or enrollment happens during discovery.

mod plan;
mod routes;
#[cfg(test)]
mod tests;
use crate::args::Args;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::fleet;
use crate::hc::{Deadline, Env, Hc};
use crate::policy::{self, Documents, Policy, Snapshot};
use crate::pool::{Machine, World};
use crate::readiness::{self, AgentState, Request};
use crate::ui::{self, Item, Tone};
pub(crate) use plan::validate_flags;
use plan::{Change, Selection};
pub(crate) use routes::{check_here, direct};
pub use routes::{routes, Route};
use std::collections::{BTreeMap, BTreeSet};

/// Reuse verbatim in the panel before saving a new sharing choice.
pub const DISCLOSURE: &[&str] = &[
    "Hosts and helpers may keep Git history, edits, untracked files and builds.",
    "Hosts lending compute accept installs, checks and direct pool commands.",
    "Trusted helpers may run setup, tests, lint, type checks and pool commands.",
    "Output and declared files can return. Keep secrets out of code and output.",
    "Only hosts get templates. Logins and profiles stay on the signed-in host.",
];

pub(crate) const WALKTHROUGH: &str = "One agent login, extra computers for checks
Live signed-in Codex and Claude Code sessions remain unverified.

Connect trusted computers with hc. They can keep Git history, edits and builds.
Sign in on the agent host only. Use the same herdr-pool build there and on
the laptop. The host needs a direct hc link to each helper. Match OS, CPU
architecture and project tools. Helpers need Git and Python 3 for checks.

  herdr-pool init --share      # choose local or studio as host, mini as helper
  herdr-pool doctor --refresh  # check sign-in and direct connections
  herdr-pool run --name parser codex \"Check the parser\"
  herdr-pool panel             # see where checks run, e to pause or edit
  herdr-pool ls --all          # find the agent address for hc attach
  herdr-pool wait parser --tail 20
  herdr-pool diff parser --stat
  herdr-pool pull parser       # collect branch pool/parser on the laptop
  herdr-pool rm parser         # release the tree after collecting the work

In the agent tree, an approved check like pytest -q can use mini automatically.
Check the shell's PATH with herdr-pool doctor --checks. See help config to
keep checks local. Use herdr-pool results for changes held on a helper.
For scripts see init --help and panel --json. To restore native launches,
use herdr-pool init --unshare. Existing copies and hc links remain.";

pub(crate) const HELP: &str = "herdr-pool init --share [--host MACHINE=AGENTS ...] [--helper MACHINE ...]
                        [--require TOOL ...] [--yes]
herdr-pool init --unshare [--on MACHINE,...] [--yes]

Use existing hc connections. Run init --share at a terminal to pick hosts
and trusted helpers. To script the same setup, name them explicitly.

  --host studio=codex,claude   run signed-in agents here, or use local
  --helper mini                lend compute and approve it for the named hosts
  --require cargo              check a tool on all named helpers before saving
  --unshare                    restore native launches on all or --on machines
  --yes                        accept these explicit choices without prompting

A new host also takes compute for installs, local checks and direct pool
commands. Repeating --host preserves saved compute opt-outs, pauses and
limits. To grant compute explicitly, also pass --helper for that host.
The laptop coordinates unless you select it. Other unnamed peers keep
their policies. Without --yes a script previews changes and exits 2.
Helpers without working Python 3 can run commands and test lanes only.
Use --require python3 to stop setup if a helper cannot take agent checks.

Choose the line matching your login. The host needs a direct hc link to mini.
  herdr-pool init --share --host local=codex --helper mini --yes
  herdr-pool init --share --host studio=codex --helper mini --yes
See herdr-pool help sharing for requirements and a first run.";

pub(crate) fn snapshot(hc: &mut impl Documents, m: &Machine) -> Result<Snapshot> {
    Snapshot::read(hc, m).map_err(|e| {
        let fix = if e.msg.contains("unsupported capacity document") || e.msg.contains("invalid capacity document") {
            "update herdr-pool before changing roles"
        } else {
            "check hc machine ls and retry"
        };
        Error::new(format!("couldn't read participation on {}. {fix}", m.name))
    })
}

pub(crate) fn uses_skill(hc: &mut Hc, world: &World) -> Result<bool> {
    Ok(snapshot(hc, &world.machines[0])?.policy().is_none_or(|p| p.agents.contains("claude")))
}

/// The two roles are independent. Compute on the host is needed only for a
/// cold install or other CPU work. A ready agent tree can still be used.
pub fn role(policy: &Policy) -> &'static str {
    match (policy.agents.is_empty(), policy.lend_compute) {
        (false, true) => "agent host + compute",
        (false, false) => "agent host",
        (true, true) => "compute only",
        (true, false) => "coordinator",
    }
}

pub fn cold_install_note(policy: &Policy, max_jobs: u32) -> Option<&'static str> {
    if policy.agents.is_empty() {
        return None;
    }
    if !policy.lend_compute {
        Some("Compute is off. A cold install needs compute here. Ready trees still work.")
    } else if max_jobs == 0 || policy.limits.max_jobs == 0 {
        Some("max_jobs is 0. A cold install needs a slot here. Ready trees still work.")
    } else {
        None
    }
}

pub fn login_fix(agent: &str) -> String {
    match readiness::basename(agent) {
        "agp" | "agp-codex" => "check the selected provider in agp status on the host".into(),
        "codex" => "sign in on that computer with codex login".into(),
        "claude" => "sign in on that computer with claude auth login".into(),
        _ => "check that agent's login on that computer".into(),
    }
}

fn usable(executable: &str, state: AgentState) -> bool {
    state == AgentState::SignedIn || (state == AgentState::Unverified && !readiness::has_login_check(executable))
}

fn guided(hc: &mut Hc, world: &World, cfg: &Config) -> Result<Selection> {
    let mut candidates = Vec::new();
    let mut existing = BTreeMap::new();
    let mut peers = Vec::new();
    for (i, m) in world.machines.iter().enumerate() {
        if !m.reachable() {
            ui::step(Tone::Warn, &format!("{} is {}", m.name, m.state.replace('_', " ")), &[fleet::remedy(m).0]);
            continue;
        }
        if existing.contains_key(&m.id) {
            continue;
        }
        let current = snapshot(hc, m)?;
        peers.push(i);
        // A coordinator can later become a signed-in host. Never inspect
        // agent logins on a machine explicitly set to compute only.
        if current.policy().is_none_or(|p| !p.lend_compute || !p.agents.is_empty()) {
            candidates.push(m);
        }
        existing.insert(&m.id, current);
    }
    let mut selection = Selection::default();
    let scanning = ui::spin("Looking for installed agents and signed-in hosts");
    let request = Request { agents: cfg.defaults.agents.iter().cloned().collect(), refresh: true, ..Request::default() };
    let mut reports = BTreeMap::new();
    readiness::Cache::default().probe(&candidates, &request, &readiness::deadline(), |m, r| {
        reports.insert(&m.id, r);
    });
    scanning.clear();
    let mut choices = Vec::new();
    let mut items = Vec::new();
    let mut checked = Vec::new();
    for &i in &peers {
        let m = &world.machines[i];
        let Some(report) = reports.get(&m.id) else { continue };
        if report.failure.is_some() {
            ui::step(Tone::Warn, &format!("Couldn't check {}", m.name), &["herdr-pool doctor --refresh".into()]);
            continue;
        }
        for program in &request.agents {
            let state = report.agent(program);
            if state == AgentState::Missing {
                continue;
            }
            let name = readiness::basename(program);
            let host = if i == 0 { format!("local ({})", world.me.name) } else { m.name.clone() };
            let allowed = usable(program, state);
            let already = existing[&m.id].policy().is_some_and(|p| p.agents.contains(name));
            let select = allowed && (already || (state == AgentState::SignedIn && existing[&m.id].policy().is_none()));
            choices.push((i, program));
            checked.push(select);
            items.push(Item {
                label: format!("{name} on {host}"),
                hint: state.label().into(),
                off: (!allowed).then(|| format!("{} · {}", state.label(), login_fix(program))),
            });
        }
    }
    if !items.iter().any(|i| i.off.is_none()) {
        fail!("no usable agent host. Sign in on one computer with codex login or claude auth login, then retry init --share");
    }
    for i in ui::pick("Which agents should each computer host?", &items, &checked)? {
        let (index, program) = choices[i];
        selection.hosts.entry(index).or_default().insert(program.clone());
    }
    if selection.hosts.is_empty() {
        return Err(Error::cancelled());
    }
    let mut helpers = Vec::new();
    let mut items = Vec::new();
    let mut checked = Vec::new();
    for i in peers {
        let m = &world.machines[i];
        let others: Vec<_> = selection.hosts.keys().filter(|&&host| host != i).copied().collect();
        if others.is_empty() {
            continue;
        }
        let approved = others.iter().all(|&host| existing[&world.machines[host].id].policy().is_some_and(|p| p.helpers.contains(&m.id)));
        helpers.push(i);
        items.push(Item { label: m.name.clone(), hint: "run checks and keep a working copy".into(), off: None });
        checked.push(approved);
    }
    if !helpers.is_empty() {
        for i in ui::pick("Which helpers do you trust with this work?", &items, &checked)? {
            selection.helpers.insert(helpers[i]);
        }
    }
    Ok(selection)
}

pub(crate) fn prerequisites(m: &Machine, mut request: Request, helper: bool, caller_version: &str, limit: &Deadline) -> Result<Vec<String>> {
    if m.version != caller_version {
        let fix = if crate::onboard::older(&m.version, caller_version) {
            format!("run hc machine update {}", m.name)
        } else {
            "update hc on this computer".to_string()
        };
        fail!("{} has a different hc version. {fix} and retry", m.name);
    }
    let check = || Error::new(format!("couldn't check {}. Run herdr-pool doctor --refresh --on {}", m.name, m.name));
    let mut hc = Hc::connect_until(limit).map_err(|_| check())?;
    // Implicit checks can be unavailable on a commands-only helper. An
    // explicit --require python3 is a prerequisite for the whole plan.
    let optional = helper && request.tools.insert("python3".into());
    let report = readiness::fresh(&mut hc, m, &request, &Env::new(), limit).map_err(|_| check())?;
    let mut notes = Vec::new();
    for (name, installed) in &report.tools {
        if !installed {
            if name == "python3" {
                if optional {
                    notes.push(ui::warn(format!("Commands and test lanes only. {}", readiness::PYTHON_HINT)));
                    continue;
                }
                fail!("{} needs a working python3. {}", m.name, readiness::PYTHON_HINT);
            }
            let remedy = match (name.as_str(), report.os) {
                ("git", readiness::Os::MacOs) => "xcode-select --install or brew install git".into(),
                ("git", readiness::Os::Windows) => "winget install -e --id Git.Git".into(),
                ("git", _) => "apt install git or dnf install git".into(),
                _ => format!("install {name} and check its login PATH"),
            };
            fail!("{} is missing {name}. On {} run {remedy}, then retry", m.name, m.name);
        }
    }
    for program in &request.agents {
        let state = report.agent(program);
        let name = readiness::basename(program);
        if state == AgentState::Missing {
            fail!("{name} is missing on {}. Install {name} on its login PATH, then run herdr-pool doctor --refresh", m.name);
        }
        if !usable(program, state) {
            fail!("{name} on {} is {}. {}", m.name, state.label(), login_fix(name));
        }
        let label = if state == AgentState::SignedIn { ui::good(state.label()) } else { ui::warn(state.label()) };
        notes.push(format!("{name} ({label})"));
    }
    Ok(notes)
}

fn review(world: &World, cfg: &Config, selection: &Selection, changes: &[Change<'_>], ask: bool) -> Result<()> {
    let stopping = !selection.remove.is_empty();
    // Validate the entire selection before offering to install anything
    // or change a host's outgoing connections.
    let mut agents_by_machine = BTreeMap::new();
    for change in changes {
        let Some(policy) = &change.after else { continue };
        if policy.lend_compute || !policy.agents.is_empty() {
            let mut tools = BTreeSet::from(["git".to_string()]);
            let helper = selection.helpers.contains(&change.index);
            if helper {
                tools.extend(selection.required.iter().cloned());
            }
            let agents = selection.hosts.get(&change.index).cloned().unwrap_or_default();
            let request = Request { agents, tools, refresh: true };
            agents_by_machine.insert(change.index, prerequisites(change.machine, request, helper, &world.me.version, &readiness::deadline())?);
        }
    }
    let width = if ui::live() { ui::columns().saturating_sub(6).max(20) } else { usize::MAX };
    let mut display: Vec<_> = changes.iter().collect();
    display.sort_by_key(|c| c.index);
    let column = changes.iter().map(|c| ui::width(&c.machine.name)).max().unwrap_or(0).min(width / 2);
    let indent = " ".repeat(column + 3);
    let mut list = Vec::new();
    for change in display {
        let m = change.machine;
        let mut line = ui::pad(&ui::bold(ui::fit(&m.name, column)), column);
        let Some(policy) = &change.after else {
            list.push(format!("{line}   {}", if change.changed() { "turn sharing off" } else { "already off" }));
            continue;
        };
        line += &format!("   {}", role(policy));
        if policy.paused {
            line += " (paused)";
        }
        if !change.changed() {
            line += " · unchanged";
        }
        list.push(line);
        let mut detail = |text: &str| {
            list.extend(ui::wrap(text, width.saturating_sub(indent.len())).into_iter().map(|l| format!("{indent}{l}")));
        };
        if let Some(labels) = agents_by_machine.get(&change.index) {
            if !labels.is_empty() {
                detail(&labels.join(" · "));
            }
        }
        if !policy.agents.is_empty() {
            let ids: Vec<_> = policy.helpers.iter().cloned().collect();
            let checked = routes::verify(world, m, &ids, ask)?;
            for (id, route) in ids.iter().zip(checked) {
                let helper = name_for(world, id);
                if !route.connected() {
                    fail!("{} to {helper} has {}. {}", m.name, route.label(), route.remedy(&m.name, helper));
                }
                detail(&format!("{} {helper} · direct hc link", ui::accent(ui::g().arrow)));
            }
            if let Some(note) = cold_install_note(policy, m.cap(crate::pool::Kind::Job, &cfg.defaults)) {
                detail(note);
            }
        }
    }
    if stopping {
        ui::step(Tone::Accent, "Restore native launches", &list);
        ui::note(&["Running work can finish. Existing files and hc connections stay in place.".into()]);
    } else {
        ui::step(Tone::Accent, &ui::bold("Sharing plan"), &list);
        let notes: Vec<_> = DISCLOSURE.iter().flat_map(|line| ui::wrap(line, width)).map(ui::dim).collect();
        ui::step(Tone::Accent, &ui::bold("What you share"), &notes);
    }
    Ok(())
}

pub fn name_for<'a>(world: &'a World, id: &'a str) -> &'a str {
    if world.me.id == id {
        return &world.me.name;
    }
    world.machines.iter().find(|m| m.id == id).map_or(id, |m| m.name.as_str())
}

/// A script must specify each host and helper and supply --yes. Guided
/// setup always ends with a separate confirmation, defaulting to No.
pub(crate) fn configure(hc: &mut Hc, world: &World, cfg: &Config, args: Option<&Args>) -> Result<()> {
    let yes = args.is_some_and(|a| a.flag("yes"));
    let ask = !yes && ui::can_ask();
    let selection = match args {
        Some(a) if a.flag("unshare") || a.value("host").is_some() => {
            let templates = if a.flag("unshare") {
                serde_json::Value::Null
            } else {
                hc.call("templates.list", serde_json::json!({}))
                    .map_err(|_| Error::new("couldn't resolve hc templates. Check hc and retry"))?
            };
            Selection::from_args(a, world, cfg, &templates)?
        }
        _ if ask => guided(hc, world, cfg)?,
        _ => return Err(Error::usage("name a host and use --yes to enable sharing without a terminal")),
    };
    let changes = selection.changes(hc, world)?;
    review(world, cfg, &selection, &changes, ask)?;
    if !changes.iter().any(Change::changed) {
        ui::done("Already configured. No changes needed.");
        return Ok(());
    }
    if !yes {
        if !ask {
            return Err(Error::usage("preview only. Repeat with --yes to save these choices"));
        }
        if !ui::confirm("Save these participation settings?", "Other computers keep their current roles.", false)? {
            return Err(Error::cancelled());
        }
    }
    let saved = plan::save(hc, &changes)?;
    ui::done(&format!("Saved participation on {}", crate::out::plural(saved, "computer")));
    // Only the consented policy may authorize a template transfer. Re-read
    // it at the destination as part of prepare, after every save succeeded.
    let mut templates = None;
    for change in changes.iter().filter(|c| c.new_agents() && c.machine.on.is_some()) {
        let m = change.machine;
        let templates = templates.get_or_insert_with(fleet::local_templates);
        let message = fleet::prepare_for(hc, &world.machines[0], m, templates, change.after.as_ref())
            .map_err(|_| Error::new(format!("participation saved. Retry templates with herdr-pool refresh --on {}", m.name)))?;
        ui::done(&format!("{} · {message}", m.name));
    }
    Ok(())
}
