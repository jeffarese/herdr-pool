//! `~/.config/herdr-pool/config.toml`: what hc doesn't know about your
//! machines (how much each should take, what it is good for) and about your
//! repositories (how to install their dependencies, how to run their tests).
//! Machines themselves are hc's: `hc machine add` (or `hp add`).

use crate::error::{Error, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub defaults: Defaults,
    /// By hc machine name; `local` is this machine.
    pub machine: BTreeMap<String, MachineConf>,
    /// By repository: `org/repo` from its origin, or its folder name.
    pub repo: BTreeMap<String, RepoConf>,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Defaults {
    /// Agents a machine takes at once (yours started by hand count when working).
    pub max_agents: u32,
    /// Commands and test shards a machine takes at once: they use its CPUs.
    pub max_jobs: u32,
    /// Shared work requires at least this percentage of free memory.
    pub min_free_pct: u32,
    /// Only compute is subject to this one-minute load per logical CPU.
    pub max_load_per_core: f64,
    /// Whether this machine is part of the pool.
    pub local: bool,
    /// Programs that are agents: they get a task footer and count as agents.
    pub agents: Vec<String>,
    /// Lines of a failed shard or job to show.
    pub tail: usize,
    /// Let Claude Code and Codex start in pool trees without asking whether
    /// you trust the folder (see trust.rs): your repositories, your machines.
    pub trust: bool,
    /// Files and folders of your home folder that agent hosts keep a copy of
    /// (see mirror.rs).
    pub mirror: Vec<String>,
    /// What agents learn about a project (Claude Code's project memory)
    /// follows the repository to every host and back (see memory.rs).
    pub memory: bool,
    /// `hp go` may start your terminal's agents elsewhere (see go.rs).
    pub go: bool,
    /// Android phones that are never listed or used, by hardware serial.
    pub ignore_phones: Vec<String>,
}

impl Default for Defaults {
    fn default() -> Defaults {
        Defaults {
            max_agents: 8,
            max_jobs: 2,
            min_free_pct: 10,
            max_load_per_core: 1.0,
            local: true,
            agents: [
                "claude", "codex", "pi", "gemini", "opencode", "amp", "cursor-agent", "aider", "goose", "crush", "droid",
                "qwen",
            ]
            .map(String::from)
            .to_vec(),
            tail: 30,
            trust: true,
            mirror: Vec::new(),
            memory: true,
            go: true,
            ignore_phones: Vec::new(),
        }
    }
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct MachineConf {
    pub max_agents: Option<u32>,
    pub max_jobs: Option<u32>,
    pub min_free_pct: Option<u32>,
    pub max_load_per_core: Option<f64>,
    /// What it is good for: `--needs big` only picks machines tagged `big`.
    pub tags: Vec<String>,
    /// Above 1 favours it, below 1 spares it.
    pub weight: Option<f64>,
    /// Never place work here (it stays reachable with `--on`).
    pub disabled: bool,
    /// Not part of the pool at all: never listed, never used, not even with `--on`.
    pub ignore: bool,
    /// Where repositories and work trees live there (default `~/.herdr-pool`).
    pub root: Option<String>,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct RepoConf {
    /// Installs dependencies in a work tree; empty disables the default.
    pub setup: Option<String>,
    /// Files whose change means setup must run again.
    pub setup_when: Option<Vec<String>>,
    /// The test command, with `{shard}` and `{total}`.
    pub test: Option<String>,
    /// Whether project memory follows this repository (default: `memory`).
    pub memory: Option<bool>,
    /// Whether `hp go` may start this repository's agents elsewhere.
    pub go: Option<bool>,
}

pub fn dir() -> PathBuf {
    match std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(d).join("herdr-pool"),
        None => home().join(".config/herdr-pool"),
    }
}

pub fn path() -> PathBuf {
    std::env::var_os("HERDR_POOL_CONFIG").map(PathBuf::from).unwrap_or_else(|| dir().join("config.toml"))
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).unwrap_or_else(|| "/".into()))
}

pub fn load() -> Result<Config> {
    let path = path();
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text).map_err(|e| e.context(&path.display().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(Error::new(format!("{}: {e}", path.display()))),
    }
}

pub fn parse(text: &str) -> Result<Config> {
    let cfg: Config = toml::from_str(text).map_err(|e| Error::new(e.message().to_string()))?;
    // A wifi address or name changes, and then the phone would be used.
    let serial = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b));
    if let Some(bad) = cfg.defaults.ignore_phones.iter().find(|s| !serial(s)) {
        fail!("ignore_phones: {bad:?} is not a hardware serial (adb -s <phone> shell getprop ro.serialno)");
    }
    let limits = |machine: &MachineConf| crate::policy::Limits::for_caller(&cfg.defaults, machine).validate();
    limits(&MachineConf::default())?;
    for (name, machine) in &cfg.machine {
        limits(machine).map_err(|e| e.context(&format!("machine.{name}")))?;
    }
    Ok(cfg)
}

impl Config {
    pub fn machine(&self, name: &str) -> MachineConf {
        self.machine.get(name).cloned().unwrap_or_default()
    }

    /// Repo settings: this config's section wins over the repository's own
    /// `.herdr-pool.toml`, field by field.
    pub fn repo(&self, names: &[String], root: &Path) -> RepoConf {
        let own = std::fs::read_to_string(root.join(".herdr-pool.toml"))
            .ok()
            .and_then(|t| toml::from_str::<RepoConf>(&t).ok())
            .unwrap_or_default();
        self.repo_overrides(names, own)
    }

    pub(crate) fn repo_overrides(&self, names: &[String], own: RepoConf) -> RepoConf {
        let mine = names
            .iter()
            .find_map(|n| self.repo.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.clone()))
            .unwrap_or_default();
        RepoConf {
            setup: mine.setup.or(own.setup),
            setup_when: mine.setup_when.or(own.setup_when),
            test: mine.test.or(own.test),
            memory: mine.memory.or(own.memory),
            go: mine.go.or(own.go),
        }
    }
}

/// A starting config for `hp add`: appends a machine's section unless
/// one is there.
pub fn add_machine(name: &str, max_agents: Option<u32>, max_jobs: Option<u32>, tags: &[String]) -> Result<bool> {
    let path = path();
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    if parse(&text)?.machine.contains_key(name) {
        return Ok(false);
    }
    let mut section = format!("\n[machine.{}]\n", toml_key(name));
    if let Some(n) = max_agents {
        section += &format!("max_agents = {n}\n");
    }
    if let Some(n) = max_jobs {
        section += &format!("max_jobs = {n}\n");
    }
    if !tags.is_empty() {
        let tags: Vec<String> = tags.iter().map(|t| format!("{t:?}")).collect();
        section += &format!("tags = [{}]\n", tags.join(", "));
    }
    let mut text = if text.is_empty() { STARTER.to_string() } else { text };
    text.push_str(&section);
    parse(&text)?; // never write a file we can't read back
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, text)?;
    Ok(true)
}

fn toml_key(name: &str) -> String {
    match name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        true => name.into(),
        false => format!("{name:?}"),
    }
}

const STARTER: &str = "# herdr-pool: see `hp help config`. Machines come from `hc machine ls`;
# a section here only adds pool facts about one.

[defaults]
max_agents = 8   # agents a machine takes at once
max_jobs = 2     # commands and test shards at once (they use its CPUs)
";

pub const HELP: &str = "~/.config/herdr-pool/config.toml (all optional):

  [defaults]
  max_agents = 8          agents a machine takes at once
  max_jobs = 2            concurrent commands, checks, installs and test lanes
  min_free_pct = 10       minimum free memory percentage for shared work
  max_load_per_core = 1.0 maximum one-minute load per logical CPU for compute
  local = true            this machine is part of the pool
  agents = [\"claude\", \"codex\", ...]   programs that are agents
  tail = 30               lines shown from a failed shard
  trust = true            Claude Code and Codex trust pool trees (false: ask)
  mirror = [\"~/.claude/CLAUDE.md\"]   your files and folders agent hosts follow
  memory = true           agents' project memory follows repositories to hosts
  go = true               hp go may start your terminal's agents elsewhere
  ignore_phones = [\"R5CT1ABCDEF\"]   Android phones never used, by serial

  [machine.studio]        an hc machine name (`local` is this one)
  max_agents = 12
  max_jobs = 4
  tags = [\"big\"]          run --needs big / test --needs big
  weight = 1.5            above 1 favours it
  disabled = true         only with --on
  ignore = true           not in the pool: never listed or used, hc keeps it
  root = \"~/.herdr-pool\"  where its trees live

  [repo.\"org/repo\"]       by origin path or folder name
  setup = \"npm ci\"        from the lockfile by default, \"\" to disable
  setup_when = [\"package-lock.json\"]
  test = \"npx vitest run --shard={shard}/{total}\"
  memory = false          this project's memory stays on this computer
  go = false              hp go starts this project's agents here

The four limits can also be set per machine. Shared work uses the stricter
of these limits and the computer's own settings in hp panel.
Repository defaults for setup, setup_when and test go in .herdr-pool.toml.
In .herdr-pool.shared.toml use local_commands = [\"make\"] to keep make on
the agent host or local_only = true for all checks. Declare exact files
with outputs = [\"dist/index.js\"] to return ignored build products.
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_file_is_the_defaults() {
        let c = parse("").unwrap();
        assert_eq!(c.defaults.max_agents, 8);
        assert!(c.defaults.agents.contains(&"claude".to_string()));
    }

    #[test]
    fn machines_and_repos_read_back() {
        let c = parse(
            "[defaults]\nmax_jobs = 3\n[machine.studio]\ntags = [\"big\"]\nweight = 2.0\n[repo.\"Acme/web\"]\ntest = \"npm t\"\n",
        )
        .unwrap();
        assert_eq!(c.defaults.max_jobs, 3);
        assert_eq!(c.defaults.max_agents, 8, "unset fields keep their default");
        assert_eq!(c.machine("studio").tags, vec!["big"]);
        assert_eq!(c.machine("other").tags.len(), 0);
        let dir = std::env::temp_dir();
        assert_eq!(c.repo(&["acme/web".into()], &dir).test.as_deref(), Some("npm t"));
    }

    #[test]
    fn an_ignored_machine_reads_back() {
        let c = parse("[machine.studio]\nignore = true\n").unwrap();
        assert!(c.machine("studio").ignore && !c.machine("mini").ignore);
    }

    #[test]
    fn ignored_phones_are_named_by_a_serial_that_stays() {
        let read = |s: &str| parse(&format!("[defaults]\nignore_phones = [{s:?}]\n"));
        assert_eq!(read("R5CT1").unwrap().defaults.ignore_phones, ["R5CT1"]);
        for s in ["", "192.0.2.7:5555", "adb-R5CT1-x._adb-tls-connect._tcp"] {
            assert!(read(s).is_err_and(|e| e.msg.contains("hardware serial")), "{s}");
        }
    }

    #[test]
    fn a_typo_is_an_error_not_a_silent_default() {
        assert!(parse("[defaults]\nmax_agent = 3\n").is_err());
    }
}
