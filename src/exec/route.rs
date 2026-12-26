//! Ask the computer that will actually run the agent. Its hc links, user
//! config and even its architecture can differ from the launcher's.

use crate::hc::{Env, Hc};
use crate::pool::agent::Readiness;
use crate::pool::{self, Machine};
use std::time::Duration;

const LIMIT: Duration = Duration::from_millis(5500);

/// Match launch PATH without writing the cache while previewing.
pub fn path(hc: &mut Hc, m: &Machine) -> Result<Env, Readiness> {
    if let Some(env) = pool::known_env(m) {
        return Ok(env);
    }
    let out = pool::login_path(hc, m, 2).ok_or(Readiness::Unavailable)?;
    if out.timed_out {
        return Err(Readiness::SlowPath);
    }
    Ok(pool::parse_login_path(&out.text()).map(|p| Env::from([("PATH".into(), p)])).unwrap_or_default())
}

#[derive(Clone, Default)]
pub struct Tools {
    pub platform: Option<Vec<u8>>,
    pub git: Option<bool>,
}

/// One round trip for the worker prerequisites we can verify without
/// knowing which command the agent will eventually run.
pub fn tools(hc: &mut Hc, m: &Machine, env: &Env) -> Tools {
    let script = "git --version >/dev/null 2>&1 || exit 125; exec uname -sm";
    let Ok(out) = hc.sh(m.on.as_deref(), script, &[], env, 1.5) else { return Tools::default() };
    match out.code {
        Some(0) if out.ok() && !out.truncated && !out.stdout.is_empty() => {
            Tools { platform: Some(out.stdout), git: Some(true) }
        }
        Some(125) if !out.timed_out => Tools { git: Some(false), ..Tools::default() },
        _ => Tools::default(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Ready(String),
    Missing,
    NoWorker,
    Unknown,
}

impl Route {
    pub fn worker(&self) -> Option<&str> {
        match self {
            Self::Ready(name) => Some(name),
            _ => None,
        }
    }

    pub fn advice(&self, host: &str) -> String {
        match self {
            Self::Ready(worker) => format!(
                "{host} can reach {worker}. Run herdr-pool exec --check inside the agent. If blocked, request one-time approval for that exact command."
            ),
            Self::Missing => format!("Install herdr-pool on {host} and put it on PATH"),
            Self::NoWorker => format!("No worker ready from {host}. Check hc machine ls there"),
            Self::Unknown => format!("Try herdr-pool exec --check on {host}"),
        }
    }
}

/// Never forward diagnostics (including errors parsing private config) or
/// arbitrary stdout. A successful check prints just a worker name.
const CHECK: &str = r#"
command -v herdr-pool >/dev/null 2>&1 || exit 127
worker=$(herdr-pool exec --check "$@" 2>/dev/null) || exit $?
export LC_ALL=C
case "$worker" in ''|local|[!a-z0-9]*|*[!a-z0-9._-]*) exit 2 ;; esac
[ "${#worker}" -le 32 ] || exit 2
printf '%s' "$worker"
"#;

/// The panel already owns a cancellable hc connection. Without a checkout
/// this is a preview only. Launch checks again from the real tree.
pub fn inspect(hc: &mut Hc, m: &Machine, dir: Option<&str>, env: &Env) -> Route {
    let mut argv = vec!["/bin/sh".into(), "-c".into(), CHECK.into(), "herdr-pool".into()];
    if dir.is_none() {
        argv.push("--for-agent".into());
    }
    let path = env.get("PATH").map(|p| Env::from([("PATH".into(), p.clone())])).unwrap_or_default();
    let Ok(out) = hc.exec(m.on.as_deref(), &argv, dir, &path, None, LIMIT.as_secs_f64()) else {
        return Route::Unknown;
    };
    if out.timed_out || out.truncated {
        return Route::Unknown;
    }
    match out.code {
        Some(0) => {
            let worker = out.text();
            if worker == pool::LOCAL || crate::discover::bad_machine_name(&worker).is_some() {
                return Route::Unknown;
            }
            Route::Ready(worker)
        }
        Some(127) => Route::Missing,
        Some(1) => Route::NoWorker,
        _ => Route::Unknown,
    }
}

pub fn check(m: &Machine, dir: Option<&str>, env: &Env, stop: &(dyn Fn() -> bool + Sync)) -> Route {
    Hc::probe_until(LIMIT, Some(stop), |hc| inspect(hc, m, dir, env)).unwrap_or(Route::Unknown)
}
