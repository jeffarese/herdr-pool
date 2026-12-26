//! Verify a host from inside that host's own hc session. An alias here can
//! refer to a different core there. Only fixed result words leave the host.

use crate::config::Config;
use crate::error::{Error, Result};
use crate::hc::{Deadline, Env, Hc};
use crate::policy::{self, Snapshot};
use crate::pool::{self, Machine, World};
use crate::readiness::{self, Request};
use serde_json::json;

const PROTOCOL: &str = concat!("sharing-1-", env!("CARGO_PKG_VERSION"));

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HostIssue {
    Missing,
    Incompatible,
    WrongCore,
    Session,
    Unreachable,
    InvalidIds,
}

impl HostIssue {
    fn error(self) -> Error {
        Error::new(match self {
            Self::Missing => "herdr-pool is missing from the login PATH. Run brew install jeffarese/tap/herdr-pool or install the same build as the caller",
            Self::Incompatible => "incompatible herdr-pool. Run brew upgrade herdr-pool or install the same build as the caller",
            Self::WrongCore => "the host's hc session has a different core ID. Check HC_SESSION and hc server status there",
            Self::Session => "couldn't check the host's own hc. Check hc server status and hc machine ls there",
            Self::Unreachable => "host check did not finish. Check hc machine ls and the host's login PATH, then retry",
            Self::InvalidIds => "expected distinct host and helper core IDs",
        })
    }
}

type HostResult = std::result::Result<Vec<Route>, HostIssue>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Route {
    Direct,
    NotLending,
    Paused,
    Missing,
    NeedsLogin,
    Offline,
    Version,
    MissingGit,
    Unknown,
}

impl Route {
    pub fn connected(self) -> bool {
        matches!(self, Self::Direct | Self::NotLending | Self::Paused)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::NotLending => "direct, compute off",
            Self::Paused => "direct, paused",
            Self::Missing => "no direct link",
            Self::NeedsLogin => "hc needs login",
            Self::Offline => "offline",
            Self::Version => "different hc versions",
            Self::MissingGit => "git missing",
            Self::Unknown => "couldn't verify",
        }
    }

    pub fn remedy(self, host: &str, helper: &str) -> String {
        match self {
            Self::Missing => format!("on {host} run hc machine add --name {helper} <ssh-target-for-{helper}>, then retry"),
            Self::NeedsLogin => format!("on {host} use hc machine ls to find {helper}'s name there, then hc machine login <name>"),
            Self::Offline => format!("on {host} check hc machine ls and reconnect {helper}"),
            Self::Version => format!("compare hc --version on {host} and {helper}, then update the older hc with doctor --fix"),
            Self::MissingGit => format!("install git on {helper} and run herdr-pool refresh --on {helper}"),
            Self::Unknown => format!("on {host} check hc machine ls and access to {helper}, then retry"),
            Self::NotLending => format!("include --helper {helper} when you run herdr-pool init --share"),
            Self::Paused => format!("resume {helper} to accept new work"),
            Self::Direct => String::new(),
        }
    }

    fn word(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::NotLending => "off",
            Self::Paused => "paused",
            Self::Missing => "missing",
            Self::NeedsLogin => "login",
            Self::Offline => "offline",
            Self::Version => "version",
            Self::MissingGit => "git",
            Self::Unknown => "unknown",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        [
            Self::Direct,
            Self::NotLending,
            Self::Paused,
            Self::Missing,
            Self::NeedsLogin,
            Self::Offline,
            Self::Version,
            Self::MissingGit,
            Self::Unknown,
        ]
        .into_iter()
        .find(|r| r.word() == word)
    }
}

/// A missing or older binary might print a usage screen or arbitrary error.
/// Filter on the destination before any of it reaches the laptop.
const CHECK: &str = r#"exec 2>/dev/null
command -v herdr-pool >/dev/null || { echo absent; exit; }
reply=$(herdr-pool __sharing-check "$@" </dev/null) || { echo incompatible; exit; }
set -f
for word in $reply; do
  case $word in
    ready|wrong|core|incompatible|direct|off|paused|missing|login|offline|version|git|unknown) ;;
    *) echo incompatible; exit ;;
  esac
done
printf '%s\n' "$reply"
"#;

// Keep startup output and the login PATH on the host. A cached PATH can
// miss a just-installed program or select an old build after an upgrade.
fn login_script(command: &str) -> String {
    [
        "exec 2>/dev/null\nhp_login=$(\n",
        pool::LOGIN_PATH,
        "\n)\ncase $hp_login in\n  __HERDR_POOL_PATH__*__) p=${hp_login#__HERDR_POOL_PATH__}; export PATH=${p%__} ;;\n  *) exit 1 ;;\nesac\n",
        command,
    ]
    .concat()
}

/// Check the actual herdr-pool on the host's login PATH, and a direct
/// connection there for each requested helper ID, in the supplied order.
pub fn routes(host: &Machine, ids: &[String], limit: &Deadline) -> Result<Vec<Route>> {
    check_host(host, ids, limit).map_err(HostIssue::error)
}

fn check_host(host: &Machine, ids: &[String], limit: &Deadline) -> HostResult {
    if !policy::valid_name(&host.id) || ids.iter().any(|id| !policy::valid_name(id) || id == &host.id) {
        return Err(HostIssue::InvalidIds);
    }
    let mut hc = Hc::connect_until(limit).map_err(|_| HostIssue::Unreachable)?;
    if host.on.is_none() {
        return inspect(&mut hc, &host.id, ids, limit);
    }
    let mut args = vec![PROTOCOL, &host.id];
    args.extend(ids.iter().map(String::as_str));
    let out = hc
        .sh(host.on.as_deref(), &login_script(CHECK), &args, &Env::new(), limit.remaining().as_secs_f64())
        .map_err(|_| HostIssue::Unreachable)?;
    if !out.ok() || out.truncated {
        return Err(HostIssue::Unreachable);
    }
    decode(&out.text(), ids.len())
}

fn decode(text: &str, count: usize) -> HostResult {
    let mut words = text.split_whitespace();
    match words.next() {
        Some("absent") if text.trim() == "absent" => return Err(HostIssue::Missing),
        Some("core") => return Err(HostIssue::Session),
        Some("wrong") => return Err(HostIssue::WrongCore),
        Some("ready") => {}
        _ => return Err(HostIssue::Incompatible),
    }
    words.map(Route::parse).collect::<Option<Vec<_>>>().filter(|v| v.len() == count).ok_or(HostIssue::Incompatible)
}

/// The private entry point must never act as a general command runner or
/// serialize terminal records, machine targets, policies or diagnostics.
pub(crate) fn check_here(args: &[String]) -> Result<i32> {
    let [protocol, id, ids @ ..] = args else { return Ok(2) };
    if protocol != PROTOCOL || !policy::valid_name(id) || !ids.iter().all(|i| policy::valid_name(i)) {
        println!("incompatible");
        return Ok(0);
    }
    let limit = readiness::deadline();
    let result = Hc::connect_until(&limit).map_err(|_| HostIssue::Session).and_then(|mut hc| inspect(&mut hc, id, ids, &limit));
    match result {
        Ok(routes) => {
            let words = routes.into_iter().map(Route::word).collect::<Vec<_>>().join(" ");
            println!("ready {words}");
        }
        Err(HostIssue::WrongCore) => println!("wrong"),
        Err(_) => println!("core"),
    }
    Ok(0)
}

fn inspect(hc: &mut Hc, host: &str, ids: &[String], limit: &Deadline) -> HostResult {
    let world = World::discover(hc, &Config::default()).map_err(|_| HostIssue::Session)?;
    if world.me.id != host {
        return Err(HostIssue::WrongCore);
    }
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let targets = direct(hc, &world, ids).map_err(|_| HostIssue::Session)?;
    let mut routes = vec![Route::Unknown; ids.len()];
    let git = Request { tools: ["git".into()].into(), ..Request::default() };
    std::thread::scope(|s| {
        for (target, result) in targets.into_iter().zip(&mut routes) {
            let Some(m) = target else {
                *result = Route::Missing;
                continue;
            };
            if !m.reachable() {
                *result = if m.state == "needs_login" { Route::NeedsLogin } else { Route::Offline };
            } else if m.version != world.me.version {
                *result = Route::Version;
            } else {
                let git = &git;
                s.spawn(move || {
                    // A round trip from this core tests the direction the
                    // check will really use, even after the laptop leaves.
                    let Ok(mut hc) = Hc::connect_until(limit) else { return };
                    let Ok(snapshot) = Snapshot::read(&mut hc, m) else { return };
                    let Ok(report) = readiness::fresh(&mut hc, m, git, &Env::new(), limit) else { return };
                    *result = match snapshot.policy() {
                        _ if report.tools.get("git") != Some(&true) => Route::MissingGit,
                        Some(p) if p.paused => Route::Paused,
                        Some(p) if p.lend_compute => Route::Direct,
                        _ => Route::NotLending,
                    };
                });
            }
        }
    });
    Ok(routes)
}

pub(crate) fn direct<'a>(hc: &mut Hc, world: &'a World, ids: &[String]) -> Result<Vec<Option<&'a Machine>>> {
    // Incoming connections alone are not durable outgoing routes. Require a
    // machine added on this host and the matching live ID in terminal.list.
    let list = hc.call("machine.list", json!({}))?;
    let outgoing = list["machines"].as_array().ok_or("missing outgoing machine list")?;
    let targets: Vec<_> = ids
        .iter()
        .map(|id| {
            world
                .machines
                .iter()
                .filter(|m| {
                    m.on.is_some()
                        && m.id == *id
                        && outgoing.iter().any(|record| record["name"] == m.name && (record.get("id").is_none() || record["id"] == *id))
                })
                .max_by_key(|m| m.reachable())
        })
        .collect();
    Ok(targets)
}

fn repair(host: &Machine, command: &str, args: &[&str]) -> Result<()> {
    use std::time::{Duration, Instant};
    let limit = Deadline::new(Instant::now() + Duration::from_secs(180));
    let mut hc = Hc::connect_until(&limit)?;
    let (script, env) =
        if host.on.is_some() { (login_script(command), Env::new()) } else { (command.to_string(), pool::env_for(&mut hc, host)) };
    let ok = hc.sh(host.on.as_deref(), &script, args, &env, 175.0).is_ok_and(|o| o.ok());
    if !ok {
        fail!("couldn't confirm that change on {}. Check it there before retrying", host.name);
    }
    Ok(())
}

fn target_ok(target: &str) -> bool {
    let name = |s: &str| {
        !matches!(s, "" | "." | "..") && !s.starts_with('-') && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    let host = match target.split_once('@') {
        Some((user, host)) if name(user) => host,
        Some(_) => return false,
        None => target,
    };
    !crate::transfer::sensitive(target) && (name(host) || host.parse::<std::net::Ipv6Addr>().is_ok())
}

/// Never install, change a connection or reuse the laptop's ssh options in
/// unattended setup. A manual repair also works with --via or a named session.
pub(super) fn verify(world: &World, host: &Machine, ids: &[String], ask: bool) -> Result<Vec<Route>> {
    use crate::ui;
    use std::time::{Duration, Instant};
    let check = || check_host(host, ids, &Deadline::new(Instant::now() + Duration::from_secs(5)));
    let explain = |e: HostIssue| e.error().context(&host.name);
    let mut results = match check() {
        Ok(v) => v,
        Err(e @ (HostIssue::Missing | HostIssue::Incompatible)) if ask && host.on.is_some() => {
            let update = e == HostIssue::Incompatible;
            let action = if update { "upgrade" } else { "install" };
            let formula = if update { "herdr-pool" } else { "jeffarese/tap/herdr-pool" };
            ui::note(&ui::wrap(&format!("On {} run brew {action} {formula}", host.name), ui::columns().saturating_sub(6)));
            if !ui::confirm("Run this command now?", "Changes the host immediately. You can also install it yourself.", false)? {
                return Err(explain(e));
            }
            repair(
                host,
                r#"exec >/dev/null 2>&1
NONINTERACTIVE=1 brew "$1" "$2" </dev/null"#,
                &[action, formula],
            )?;
            check().map_err(explain)?
        }
        Err(e) => return Err(explain(e)),
    };
    if !ask {
        return Ok(results);
    }
    let mut changed = false;
    for (id, status) in ids.iter().zip(&results) {
        if *status != Route::Missing {
            continue;
        }
        let name = super::name_for(world, id);
        if crate::discover::bad_machine_name(name).is_some() {
            continue;
        }
        let question = format!("Add a direct connection from {} to {name}?", host.name);
        if !ui::confirm(&question, "Use an existing ssh login on the host. No keys will be copied.", false)? {
            continue;
        }
        let target = ui::input(&format!("How does {} reach {name} over ssh?", host.name), "", "user@host or ssh alias", |s| {
            if target_ok(s) {
                Ok(())
            } else {
                Err("type an ssh target without options".into())
            }
        })?;
        let command = format!("hc machine add --json --name {name} {target}");
        ui::note(&ui::wrap(&command, ui::columns().saturating_sub(6)));
        if !ui::confirm(&format!("Run on {}?", host.name), "Changes the host's connections immediately.", false)? {
            continue;
        }
        repair(
            host,
            r#"exec >/dev/null 2>&1
p=$(command -v herdr-core) || p=$HOME/.local/bin/herdr-core
[ -x "$p" ] || p=$(command -v hc) || exit 1
"$p" machine add --json --name "$1" "$2" </dev/null"#,
            &[name, &target],
        )?;
        changed = true;
    }
    if changed {
        results = check().map_err(explain)?;
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_only_a_single_ssh_target() {
        for target in ["dev@mini.local", "my-box", "user_name@192.0.2.1", "dev@2001:db8::1"] {
            assert!(target_ok(target));
        }
        for target in ["", "-oTest", "dev@-oTest", "user:value@box", "a@b@c", "a@", "@box", "a b", "a;cmd", "../file", "bad\nname"] {
            assert!(!target_ok(target));
        }
    }

    #[test]
    fn require_a_complete_reply_for_each_requested_helper() {
        assert_eq!(decode("ready paused direct", 2), Ok(vec![Route::Paused, Route::Direct]));
        assert_eq!(decode("wrong", 0), Err(HostIssue::WrongCore));
        for invalid in ["ready direct", "ready extra direct", "ready direct direct direct", "banner"] {
            assert_eq!(decode(invalid, 2), Err(HostIssue::Incompatible));
        }
    }
}
