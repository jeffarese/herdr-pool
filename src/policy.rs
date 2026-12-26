//! Participation belongs to a core, independent of the name each caller uses.
//! A single CAS covers policy and reservations so an admission racing a pause
//! or limit edit must reconsider it. Tree leases stay in sync::DOC.

use crate::config::{Defaults, MachineConf};
use crate::error::{Error, Result};
use crate::hc::Hc;
use crate::pool::{Kind, Load, Machine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const DOC: &str = "herdr-pool-capacity";
const SCHEMA: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_agents: u32,
    pub max_jobs: u32,
    pub min_free_pct: u32,
    pub max_load_per_core: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Self::for_caller(&Defaults::default(), &MachineConf::default())
    }
}

impl Limits {
    pub fn for_caller(d: &Defaults, m: &MachineConf) -> Self {
        Self {
            max_agents: m.max_agents.unwrap_or(d.max_agents),
            max_jobs: m.max_jobs.unwrap_or(d.max_jobs),
            min_free_pct: m.min_free_pct.unwrap_or(d.min_free_pct),
            max_load_per_core: m.max_load_per_core.unwrap_or(d.max_load_per_core),
        }
    }

    pub fn validate(self) -> Result<()> {
        if self.min_free_pct > 100 {
            fail!("min_free_pct must be between 0 and 100");
        }
        if !self.max_load_per_core.is_finite() || self.max_load_per_core <= 0.0 {
            fail!("max_load_per_core must be finite and positive");
        }
        Ok(())
    }

    /// Intersect at every hop. More free memory is a stricter requirement.
    pub fn narrow(self, other: Self) -> Self {
        Self {
            max_agents: self.max_agents.min(other.max_agents),
            max_jobs: self.max_jobs.min(other.max_jobs),
            min_free_pct: self.min_free_pct.max(other.min_free_pct),
            max_load_per_core: self.max_load_per_core.min(other.max_load_per_core),
        }
    }

    pub fn cap(self, kind: Kind) -> u32 {
        match kind {
            Kind::Agent => self.max_agents,
            Kind::Job => self.max_jobs,
        }
    }
}

/// A present policy means sharing was explicitly configured. Neither role
/// nor a route to another computer is granted by default.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// Resolved agent program names, including custom agents.
    pub agents: BTreeSet<String>,
    pub lend_compute: bool,
    pub paused: bool,
    /// Core IDs this host can send checks to. Each must also lend compute.
    pub helpers: BTreeSet<String>,
    pub limits: Limits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Work<'a> {
    Agent(&'a str),
    /// A check, command, test lane or dependency install.
    Compute,
}

impl Work<'_> {
    pub fn kind(self) -> Kind {
        match self {
            Self::Agent(_) => Kind::Agent,
            Self::Compute => Kind::Job,
        }
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\'])
        && !name.chars().any(|c| c.is_control() || c.is_whitespace())
}

impl Policy {
    pub fn validate(&self) -> Result<()> {
        self.limits.validate()?;
        if self.agents.iter().chain(&self.helpers).any(|s| !valid_name(s)) {
            fail!("expected agent names and helper core IDs");
        }
        Ok(())
    }

    /// Supply current occupancy of this kind, including pending starts,
    /// and a fresh reading (None for stale or missing readings).
    pub fn check(&self, work: Work<'_>, caller: Limits, used: u32, load: Option<&Load>) -> Result<()> {
        self.validate()?;
        caller.validate()?;
        if self.paused {
            fail!("paused");
        }
        let kind = match work {
            Work::Agent(name) if self.agents.contains(name) => Kind::Agent,
            Work::Agent(_) => fail!("does not host this agent"),
            Work::Compute if self.lend_compute => Kind::Job,
            Work::Compute => fail!("does not lend compute"),
        };
        let limits = self.limits.narrow(caller);
        if used >= limits.cap(kind) {
            fail!("{} limit reached", if kind == Kind::Agent { "agent" } else { "job" });
        }
        let load = load.ok_or_else(|| Error::new("missing or stale load"))?;
        if load.mem_free > 100 {
            fail!("invalid free memory reading");
        }
        if load.mem_free < limits.min_free_pct {
            fail!("low free memory");
        }
        if kind == Kind::Job {
            if load.ncpu == 0 || !load.load1.is_finite() || load.load1 < 0.0 {
                fail!("invalid CPU reading");
            }
            if load.load1 / f64::from(load.ncpu) > limits.max_load_per_core {
                fail!("high CPU load");
            }
        }
        Ok(())
    }
}

/// False on write means a competing writer won. Never retry a policy edit
/// automatically. Re-read before proposing another change.
pub trait Documents {
    fn get(&mut self, on: Option<&str>, name: &str) -> Result<(Value, u64)>;
    fn set(&mut self, on: Option<&str>, name: &str, value: &Value, version: u64) -> Result<bool>;
}

impl Documents for Hc {
    fn get(&mut self, on: Option<&str>, name: &str) -> Result<(Value, u64)> {
        Ok(self.doc_get(on, name)?)
    }

    fn set(&mut self, on: Option<&str>, name: &str, value: &Value, version: u64) -> Result<bool> {
        match self.doc_set(on, name, value, version) {
            Ok(next) if next > version => Ok(true),
            Ok(_) => fail!("hc did not confirm the new capacity document version"),
            Err(e) if e.kind == "conflict" => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

/// Keyed by operation ID. Policy editors preserve reservation records verbatim.
/// Only admission and reconciliation need to interpret their contents.
pub type Reservations = BTreeMap<String, Value>;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema: u32,
    core_id: String,
    policy: Option<Policy>,
    reservations: Reservations,
}

/// Only a successful read yields a snapshot. Its core and version cannot be
/// supplied separately by a UI, or confused with a worktree lease version.
pub struct Snapshot {
    doc: Document,
    version: u64,
}

impl Snapshot {
    pub fn read(hc: &mut impl Documents, m: &Machine) -> Result<Self> {
        if !valid_name(&m.id) {
            fail!("missing or invalid hc core ID");
        }
        let (value, version) = hc.get(m.on.as_deref(), DOC)?;
        let doc = if version == 0 && value.is_null() {
            Document { schema: SCHEMA, core_id: m.id.clone(), policy: None, reservations: BTreeMap::new() }
        } else {
            if version == 0 || value["schema"] != SCHEMA || value.get("policy").is_none() {
                fail!("unsupported capacity document version on {}", m.name);
            }
            let doc: Document = serde_json::from_value(value)
                .map_err(|_| Error::new(format!("invalid capacity document on {}", m.name)))?;
            if doc.core_id != m.id {
                fail!("capacity document belongs to a different core");
            }
            if let Some(policy) = &doc.policy {
                policy.validate()?;
            }
            doc
        };
        Ok(Self { doc, version })
    }

    pub fn policy(&self) -> Option<&Policy> {
        self.doc.policy.as_ref()
    }

    pub fn core_id(&self) -> &str {
        &self.doc.core_id
    }

    pub fn reservations(&self) -> &Reservations {
        &self.doc.reservations
    }

    /// Passing None opts out while retaining any live reservations.
    pub fn save_policy(&self, hc: &mut impl Documents, m: &Machine, policy: Option<Policy>) -> Result<()> {
        if !self.try_save_policy(hc, m, policy)? {
            fail!("capacity changed on {}. Reload before saving again", m.name);
        }
        Ok(())
    }

    /// False is a confirmed conflict. A transport error may mean a lost
    /// acknowledgment, so a caller must check before offering to retry.
    pub(crate) fn try_save_policy(&self, hc: &mut impl Documents, m: &Machine, policy: Option<Policy>) -> Result<bool> {
        if let Some(p) = &policy {
            p.validate()?;
        }
        self.save(hc, m, Document { policy, ..self.doc.clone() })
    }

    /// On conflict, re-read and re-evaluate policy and occupancy.
    pub fn save_reservations(&self, hc: &mut impl Documents, m: &Machine, reservations: Reservations) -> Result<bool> {
        self.save(hc, m, Document { reservations, ..self.doc.clone() })
    }

    fn save(&self, hc: &mut impl Documents, m: &Machine, doc: Document) -> Result<bool> {
        if doc.core_id != m.id {
            fail!("capacity edit belongs to a different core");
        }
        let value = serde_json::to_value(doc).map_err(|_| Error::new("cannot encode capacity document"))?;
        hc.set(m.on.as_deref(), DOC, &value, self.version)
    }
}
