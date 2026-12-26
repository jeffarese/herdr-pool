//! Build a complete proposal before writing anything. A role belongs to the
//! core even if this caller has more than one alias for it.

use super::*;
use crate::args::Args;
use crate::policy::{Documents, Policy};
use crate::pool::Kind;
use crate::readiness::Program;
use serde_json::Value;

#[derive(Default)]
pub(super) struct Selection {
    /// Actual executable paths, resolved from the configured list or a template.
    pub hosts: BTreeMap<usize, BTreeSet<String>>,
    pub helpers: BTreeSet<usize>,
    pub required: BTreeSet<String>,
    pub remove: BTreeSet<usize>,
}

fn values<'a>(a: &'a Args, key: &'a str) -> impl Iterator<Item = &'a str> {
    a.values(key).flat_map(|group| group.split(',')).map(str::trim)
}

fn tool_name(name: &str) -> bool {
    policy::valid_name(name)
        && !name.starts_with('-')
        && !crate::transfer::sensitive(name)
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'))
}

pub(crate) fn validate_flags(a: &Args) -> Result<()> {
    for flag in ["share", "unshare", "yes"] {
        if a.value(flag).is_some() {
            return Err(Error::usage(format!("--{flag} takes no value")));
        }
    }
    let share = a.flag("share");
    let remove = a.flag("unshare");
    if (share && remove)
        || (a.value("on").is_some() && !remove)
        || (!share && ["host", "helper", "require"].iter().any(|k| a.value(k).is_some()))
        || ((share || remove) && !a.rest.is_empty())
    {
        return Err(Error::usage(
            "use init --share [--host MACHINE=AGENTS --helper MACHINE] or init --unshare [--on MACHINE] with existing hc connections",
        ));
    }
    if share && a.value("host").is_none() && (a.flag("yes") || a.value("helper").is_some() || !ui::can_ask()) {
        return Err(Error::usage(
            "name the agent host explicitly, for example herdr-pool init --share --host studio=codex,claude --helper mini --yes",
        ));
    }
    if values(a, "require").any(|t| !tool_name(t)) || (a.value("require").is_some() && a.value("helper").is_none()) {
        return Err(Error::usage("use --require with executable names and at least one --helper"));
    }
    if values(a, "on").chain(values(a, "helper")).any(str::is_empty) {
        return Err(Error::usage("a machine name cannot be empty"));
    }
    Ok(())
}

impl Selection {
    pub fn from_args(a: &Args, world: &World, cfg: &Config, templates: &Value) -> Result<Self> {
        let mut pick = Self::default();
        if a.flag("unshare") {
            if a.value("on").is_some() {
                for name in values(a, "on") {
                    pick.remove.insert(world.find(name)?);
                }
            } else {
                let mut unique = BTreeMap::<_, usize>::new();
                for (i, m) in world.machines.iter().enumerate() {
                    let preferred = unique.entry(&m.id).or_insert(i);
                    if !world.machines[*preferred].reachable() && m.reachable() {
                        *preferred = i;
                    }
                }
                pick.remove.extend(unique.into_values());
            }
            return Ok(pick);
        }
        for pair in a.values("host") {
            let (name, agents) = pair.split_once('=').ok_or_else(|| Error::usage("expected --host MACHINE=AGENT[,AGENT]"))?;
            let at = world.find(name)?;
            for requested in agents.split(',').map(str::trim) {
                let program = Program::resolve(requested, templates, &cfg.defaults);
                if program.kind != Kind::Agent
                    || !tool_name(program.name())
                    || crate::transfer::sensitive(&program.executable)
                    || (program.executable.contains('/') && !program.executable.starts_with('/'))
                {
                    return Err(Error::usage(
                        "unknown or unresolved agent. Use a configured defaults.agents program or a literal hc agent template",
                    ));
                }
                pick.hosts.entry(at).or_default().insert(program.executable);
            }
        }
        for name in values(a, "helper") {
            pick.helpers.insert(world.find(name)?);
        }
        pick.required.extend(values(a, "require").map(String::from));
        Ok(pick)
    }

    pub fn changes<'w>(&self, hc: &mut impl Documents, world: &'w World) -> Result<Vec<Change<'w>>> {
        let sharing = self.remove.is_empty();
        if sharing && self.hosts.is_empty() {
            fail!("choose at least one agent host");
        }
        let mut selected = self.remove.clone();
        if sharing {
            selected.insert(0); // A laptop can coordinate without taking work.
            selected.extend(self.hosts.keys());
            selected.extend(&self.helpers);
        }
        let mut seen = BTreeMap::new();
        let mut changes = Vec::new();
        for index in selected {
            let m = &world.machines[index];
            if !m.reachable() {
                let (fix, _) = fleet::remedy(m);
                fail!("{} is {}. {fix}", m.name, m.state.replace('_', " "));
            }
            if let Some(other) = seen.insert(&m.id, &m.name) {
                fail!("{other} and {} are the same hc core. Use one name per computer", m.name);
            }
            let before = snapshot(hc, m)?;
            let after = if sharing {
                let mut policy = before.policy().cloned().unwrap_or_default();
                // A new host needs compute for its own cold installs. Never
                // add it to another host's helper list by implication.
                policy.lend_compute =
                    self.helpers.contains(&index) || (self.hosts.contains_key(&index) && before.policy().is_none_or(|p| p.lend_compute));
                policy.agents.clear();
                policy.helpers.clear();
                if let Some(agents) = self.hosts.get(&index) {
                    policy.agents.extend(agents.iter().map(|p| readiness::basename(p).to_string()));
                    if policy.agents.len() != agents.len() {
                        fail!("choose a single executable per agent name on {}", m.name);
                    }
                    policy.helpers.extend(self.helpers.iter().filter(|&&i| i != index).map(|&i| world.machines[i].id.clone()));
                }
                policy.validate()?;
                Some(policy)
            } else {
                None
            };
            changes.push(Change { index, machine: m, before, after });
        }
        // Enable the dependencies first, and the caller last. Remove in
        // reverse order so a host stops delegating before helpers opt out.
        changes.sort_by_key(|c| {
            let host = c.after.as_ref().or(c.before.policy()).is_some_and(|p| !p.agents.is_empty());
            let order = if c.index == 0 {
                2
            } else if host {
                1
            } else {
                0
            };
            if sharing {
                order
            } else {
                2 - order
            }
        });
        Ok(changes)
    }
}

pub(super) struct Change<'w> {
    pub index: usize,
    pub machine: &'w Machine,
    pub before: Snapshot,
    pub after: Option<Policy>,
}

impl Change<'_> {
    pub fn changed(&self) -> bool {
        self.before.policy() != self.after.as_ref()
    }

    pub fn new_agents(&self) -> bool {
        self.after.as_ref().is_some_and(|p| !p.agents.is_empty() && self.before.policy().is_none_or(|old| old.agents != p.agents))
    }
}

/// hc has a CAS per core. Undo our earlier writes on a partial failure only
/// if their policies still match, preserving all current reservations. Never
/// retry a contested edit or claim success for an unconfirmed reply.
pub(super) fn save(hc: &mut impl Documents, changes: &[Change<'_>]) -> Result<usize> {
    let mut saved: Vec<&Change<'_>> = Vec::new();
    for change in changes.iter().filter(|c| c.changed()) {
        if change.before.save_policy(hc, change.machine, change.after.clone()).is_err() {
            let mut verify = vec![change.machine.name.clone()];
            for previous in saved.iter().rev() {
                let restore = Snapshot::read(hc, previous.machine).and_then(|current| {
                    if current.policy() != previous.after.as_ref() {
                        fail!("another policy edit won");
                    }
                    current.save_policy(hc, previous.machine, previous.before.policy().cloned())
                });
                if restore.is_err() {
                    verify.push(previous.machine.name.clone());
                }
            }
            fail!(
                "couldn't confirm sharing on {}. Reload with herdr-pool doctor --on {} before retrying",
                change.machine.name,
                verify.join(",")
            );
        }
        saved.push(change);
    }
    Ok(saved.len())
}
