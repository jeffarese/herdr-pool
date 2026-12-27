//! The job's private routing context, passed from the caller to the host.
//! Carry only what the host needs to prepare and run checks. In particular
//! no agent argv, prompt, origin URL, login, template, PATH or environment.

use crate::config::{Config, Defaults, RepoConf};
use crate::error::{Error, Result};
use crate::git::Repo;
use crate::hc::Hc;
use crate::policy::{valid_name, Limits, Policy};
use crate::pool::Machine;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub const RULES_FILE: &str = ".herdr-pool.shared.toml";
const SCHEMA: u32 = 1;

/// Keep the older setup/test file readable by existing clients. These rules
/// can veto a recognized command or declare files, never grant permission.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RepoRules {
    pub local_only: bool,
    pub local_commands: BTreeSet<String>,
    /// Required local inputs, e.g. an ignored .env file.
    pub requires: BTreeSet<String>,
    /// Exact, relative build artifacts. Check links again at collection.
    pub outputs: BTreeSet<String>,
}

pub(crate) fn relative_file(s: &str) -> bool {
    !s.contains('\\')
        && !s.chars().any(char::is_control)
        && s.split('/').all(|c| !matches!(c, "" | "." | "..") && !c.eq_ignore_ascii_case(".git"))
}

/// Outputs are literal repo files. A declaration cannot turn a credential,
/// pool metadata or a directory into a transferable build product.
pub(crate) fn output_file(s: &str) -> bool {
    relative_file(s)
        && !crate::transfer::sensitive(s)
        && !s.split('/').any(|part| {
            let name = part.to_ascii_lowercase();
            name == ".env"
                || name.starts_with(".env.")
                || matches!(name.as_str(), ".aws" | ".ssh" | ".claude" | ".codex" | ".npmrc" | ".netrc" | ".herdr-pool")
        })
}

pub(crate) fn open_regular(path: std::path::PathBuf) -> std::io::Result<File> {
    let mut opt = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opt.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opt.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = opt.read(true).open(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if file.metadata()?.file_attributes() & 0x0400 != 0 {
            return Err(std::io::Error::other("unexpected reparse point"));
        }
    }
    Ok(file)
}

/// Job settings may travel. Never follow a repo link to a file outside the
/// tree or expose its contents in a parse error.
fn read_settings<T: serde::de::DeserializeOwned + Default>(root: &Path, name: &str) -> Result<T> {
    let file = open_regular(root.join(name));
    let file = match file {
        Ok(f) if f.metadata()?.is_file() => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        _ => return Err(Error::new(format!("cannot read {name} as a regular file"))),
    };
    let mut text = String::new();
    const MAX: u64 = 64 * 1024;
    file.take(MAX + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX {
        fail!("{name} exceeds 64 KiB");
    }
    toml::from_str(&text).map_err(|_| Error::new(format!("invalid {name}")))
}

impl RepoRules {
    pub fn read(root: &Path) -> Result<Self> {
        let rules: Self = read_settings(root, RULES_FILE)?;
        rules.validate()?;
        Ok(rules)
    }

    fn validate(&self) -> Result<()> {
        if self.local_commands.iter().any(|name| !valid_name(name))
            || self.requires.iter().any(|s| !relative_file(s))
            || self.outputs.iter().any(|s| !output_file(s))
        {
            fail!("expected program names and repository-relative file paths in {RULES_FILE}");
        }
        Ok(())
    }

    pub fn requires_local(&self, program: &str) -> bool {
        let name = Path::new(program).file_name().and_then(|n| n.to_str());
        self.local_only || name.is_none_or(|n| self.local_commands.contains(n))
    }
}

/// Resolve the original repo's overrides once. A helper tree's folder name
/// may just be a slot number and its origin may be a local mirror.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    pub key: String,
    pub fresh: bool,
    /// As in RepoConf, None selects lockfile detection, "" disables setup.
    pub setup: Option<String>,
    pub setup_when: Option<Vec<String>>,
    pub rules: RepoRules,
}

impl Repository {
    pub fn capture(repo: &Repo, cfg: &Config, fresh: bool, setup: bool) -> Result<Self> {
        let conf = if setup {
            cfg.repo_overrides(&repo.names, read_settings(&repo.root, ".herdr-pool.toml")?)
        } else {
            RepoConf { setup: Some(String::new()), ..RepoConf::default() }
        };
        let mut rules = RepoRules::read(&repo.root)?;
        // An ignored .env will be absent even on the first hop. Carry its
        // presence as a prerequisite, never read it or add it to Git.
        if repo.root.join(".env").symlink_metadata().is_ok() {
            rules.requires.insert(".env".into());
        }
        let settings = Self {
            key: repo.key.clone(),
            fresh,
            setup: conf.setup,
            setup_when: conf.setup_when,
            rules,
        };
        settings.validate()?;
        Ok(settings)
    }

    fn validate(&self) -> Result<()> {
        if !crate::repos::is_key(&self.key) {
            fail!("invalid repository key");
        }
        crate::transfer::check_setup(self.setup.as_deref().unwrap_or(""), self.setup_when.as_deref().unwrap_or_default())?;
        self.rules.validate()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub root: String,
    pub limits: Limits,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobContext {
    schema: u32,
    pub parent_id: String,
    pub operation_id: String,
    pub caller_id: String,
    pub host_id: String,
    pub repo: Option<Repository>,
    /// The host and the caller's approved candidates, keyed by core ID.
    /// Always recheck the current host and destination policies at admission.
    pub targets: BTreeMap<String, Target>,
}

/// Operation IDs must also be unique across processes, cores and restarts.
pub(crate) fn new_id() -> Result<String> {
    let mut bytes = [0; 16];
    #[cfg(unix)]
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    #[cfg(windows)]
    crate::windows::random(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

impl Target {
    /// Expand only on the owning computer, as in sync's shell prelude.
    pub(crate) fn local_root(&self) -> std::path::PathBuf {
        expand_root(&self.root)
    }
}

pub(crate) fn expand_root(root: &str) -> std::path::PathBuf {
    match root {
        "~" => crate::config::home(),
        path if path.starts_with("~/") => crate::config::home().join(&path[2..]),
        path => path.into(),
    }
}

impl JobContext {
    pub fn new(caller_id: &str, host: &Machine, d: &Defaults, repo: Option<Repository>) -> Result<Self> {
        let mut job = Self {
            schema: SCHEMA,
            parent_id: new_id()?,
            operation_id: new_id()?,
            caller_id: caller_id.into(),
            host_id: host.id.clone(),
            repo,
            targets: BTreeMap::new(),
        };
        job.add_target(host, d)?;
        job.validate()?;
        Ok(job)
    }

    pub fn add_helper(&mut self, policy: &Policy, helper: &Machine, d: &Defaults) -> Result<()> {
        policy.validate()?;
        if helper.conf.disabled
            || (helper.on.is_none() && !d.local)
            || !policy.helpers.contains(&helper.id)
            || helper.id == self.host_id
        {
            fail!("helper is outside the approved pool");
        }
        self.add_target(helper, d)
    }

    fn add_target(&mut self, m: &Machine, d: &Defaults) -> Result<()> {
        if !valid_name(&m.id) || m.root().is_empty() || m.root().contains('\0') {
            fail!("invalid target core ID or root");
        }
        let limits = Limits::for_caller(d, &m.conf);
        limits.validate()?;
        let target = self.targets.entry(m.id.clone()).or_insert_with(|| Target { root: m.root().into(), limits });
        if target.root != m.root() {
            fail!("conflicting roots for the same core");
        }
        target.limits = target.limits.narrow(limits);
        Ok(())
    }

    /// A retry of the same operation must instead reuse its existing ID.
    pub fn next_operation(&self) -> Result<Self> {
        Ok(Self { operation_id: new_id()?, ..self.clone() })
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.schema != SCHEMA
            || !is_id(&self.parent_id)
            || !is_id(&self.operation_id)
            || self.parent_id == self.operation_id
            || !valid_name(&self.caller_id)
            || !self.targets.contains_key(&self.host_id)
        {
            fail!("invalid or unsupported job context");
        }
        for (id, target) in &self.targets {
            if !valid_name(id) || target.root.is_empty() || target.root.contains('\0') {
                fail!("invalid target core ID or root");
            }
            target.limits.validate()?;
        }
        if let Some(repo) = &self.repo {
            repo.validate()?;
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        serde_json::to_vec(self).map_err(|_| Error::new("cannot encode job context"))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let job: Self = serde_json::from_slice(bytes).map_err(|_| Error::new("invalid job context"))?;
        job.validate()?;
        Ok(job)
    }

    /// One private document per operation on its host. The terminal carries
    /// only stable IDs, never the serialized context or the setup command.
    pub fn publish(&self, hc: &mut Hc, host: &Machine) -> Result<()> {
        self.validate()?;
        if self.host_id != host.id {
            fail!("job context belongs to a different core");
        }
        let value = serde_json::to_value(self).map_err(|_| Error::new("cannot encode job context"))?;
        let name = document("hpjob-", &self.operation_id);
        match hc.doc_set(host.on.as_deref(), &name, &value, 0) {
            Ok(version) if version > 0 => Ok(()),
            _ => fail!("couldn't save the private job context on {}", host.name),
        }
    }

    pub fn read(hc: &mut Hc, host: &Machine, operation: &str) -> Result<Option<Self>> {
        Ok(Self::stored(hc, host, operation)?.map(|(job, _)| job))
    }

    fn stored(hc: &mut Hc, host: &Machine, operation: &str) -> Result<Option<(Self, u64)>> {
        if !is_id(operation) {
            fail!("invalid job operation ID");
        }
        let name = document("hpjob-", operation);
        let (value, version) = hc.doc_get(host.on.as_deref(), &name)
            .map_err(|_| Error::new("couldn't read the private job context"))?;
        if value.is_null() {
            return Ok(None);
        }
        let job: Self = serde_json::from_value(value).map_err(|_| Error::new("invalid job context"))?;
        job.validate()?;
        if version == 0 || job.host_id != host.id || job.operation_id != operation {
            fail!("unexpected job context on {}", host.name);
        }
        Ok(Some((job, version)))
    }

    pub fn forget(hc: &mut Hc, host: &Machine, operation: &str) -> Result<()> {
        if let Some((job, version)) = Self::stored(hc, host, operation)? {
            #[cfg(unix)]
            crate::wrappers::forget(hc, host, &job);
            crate::activity::forget(hc, host, &job);
            let name = document("hpjob-", operation);
            hc.doc_set(host.on.as_deref(), &name, &serde_json::Value::Null, version)
                .map_err(|_| Error::new("couldn't clear the private job context"))?;
        }
        Ok(())
    }
}

pub(crate) fn is_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// hc accepts at most 32 lowercase name characters. Six for the namespace
/// and 26 unpadded Base32 symbols keep all 128 bits of the original ID.
/// The payload, labels, tree names and operation comparisons stay hex.
pub(crate) fn document(prefix: &str, id: &str) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let Ok(mut bits) = u128::from_str_radix(id, 16) else { return String::new() };
    if !is_id(id) {
        return String::new();
    }
    let mut name = String::with_capacity(32);
    name.push_str(prefix);
    for _ in 0..26 {
        name.push(ALPHABET[(bits >> 123) as usize] as char);
        bits <<= 5;
    }
    name
}

#[test]
fn private_document_names_fit_hc_and_preserve_low_bits() {
    let last = document("hpjob-", "ffffffffffffffffffffffffffffffff");
    assert_eq!(last, format!("hpjob-{}4", "7".repeat(25)));
    assert_eq!(last.len(), 32);
    assert_ne!(last, document("hpjob-", "fffffffffffffffffffffffffffffffe"));
    assert_ne!(last, document("hpact-", "ffffffffffffffffffffffffffffffff"));
}
