//! The machines themselves: how much room each has, a command on all of them,
//! getting them ready, and checking that they are.

use crate::activity::{MachineInfo, View};
use crate::args;
use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::hc::{self, Env, Hc};
use crate::out::{self, plural};
use crate::pool::{self, Kind, Machine, World, JOB};
use crate::readiness::{self, AgentState};
use crate::sharing::{self, Route};
use crate::ui::{self, Tone};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub fn status(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["json"], &[], false)?;
    if a.flag("help") {
        println!("hp status [--json]\n\nShow roles, load, memory, live and reserved slots, and where each agent's checks run.");
        return Ok(0);
    }
    let cfg = config::load()?;
    let limit = readiness::deadline();
    let mut hc = Hc::connect_until(&limit)?;
    let mut world = World::discover(&mut hc, &cfg)?;
    let s = ui::spin("Asking every machine how busy it is");
    let (view, loads) = std::thread::scope(|s| {
        let worker = s.spawn(|| View::collect(&world, &limit, true));
        let mut loads = std::collections::BTreeMap::new();
        let candidates: Vec<_> = world.machines.iter().collect();
        readiness::Cache::default().probe(&candidates, &Default::default(), &limit, |m, r| {
            loads.insert(m.name.clone(), r);
        });
        (worker.join().expect("activity worker"), loads)
    });
    s.clear();
    let d = &cfg.defaults;
    let shared = view.shared(&world.me.id);
    for m in &mut world.machines {
        m.load = loads.get(&m.name).and_then(|r| r.fresh_load()).cloned();
        if let Some(cap) = view.peers.get(&m.id).and_then(|p| p.capacity.as_ref()).filter(|_| m.reachable()) {
            m.agents = cap.agents.live;
            m.jobs = cap.jobs.live;
        }
        // hc error text and ssh targets can contain private diagnostics.
        // Expose only the connection category and a local recovery command.
        if m.host.contains('@') || m.host.chars().any(char::is_control) || crate::transfer::sensitive(&m.host) {
            m.host = "unknown".into();
        }
        if m.why.is_some() {
            m.why = Some(match m.state.as_str() {
                "needs_login" => "hc needs login", "connecting" => "connecting", _ => "connection unavailable",
            }.into());
        }
    }
    let info: Vec<_> = world.machines.iter().map(|m| view.machine(m, d, shared)).collect();
    let live_jobs = world.terminals.iter().filter(|t| pool::is_live(t) && pool::label(t, JOB).is_some())
        .filter_map(|t| t["address"].as_str())
        .filter_map(|addr| world.machine_of(addr).filter(|m| m.reachable()).map(|m| (&m.id, pool::split_address(addr).1)))
        .collect::<std::collections::BTreeSet<_>>().len();
    if a.flag("json") {
        let machines: Vec<Value> = world
            .machines
            .iter()
            .zip(&info)
            .map(|(m, detail)| {
                let l = m.load.as_ref();
                let mut row = json!({
                    "name": m.name, "host": m.host, "state": m.state, "why": m.why, "hc": m.version,
                    "disabled": m.conf.disabled, "tags": m.conf.tags,
                    "cpus": l.map(|l| l.ncpu), "load": l.map(|l| l.load1), "mem_free": l.map(|l| l.mem_free),
                    "mem_gb": l.map(|l| l.mem_gb), "model": l.map(|l| l.model.clone()),
                    "agents": m.agents, "max_agents": m.cap(Kind::Agent, d), "jobs": m.jobs, "max_jobs": m.cap(Kind::Job, d),
                });
                if let (Value::Object(row), Value::Object(extra)) = (&mut row, json!(detail)) {
                    row.extend(extra);
                }
                row
            })
            .collect();
        println!("{}", json!({"machines": machines, "live_jobs": live_jobs, "tasks": view.tasks}));
        return Ok(0);
    }
    if ui::pretty() {
        status_cards(&world, &info, &view, live_jobs);
        return Ok(0);
    }
    let mut rows = vec![["MACHINE", "STATE", "CPU", "MEM FREE", "AGENTS", "JOBS", "TAGS"].map(String::from).to_vec()];
    for (m, detail) in world.machines.iter().zip(&info) {
        let state = match () {
            _ if !m.reachable() => m.state.clone(),
            _ if m.conf.disabled => "disabled".into(),
            _ if m.on.is_some() && m.version != world.me.version => format!("ok (hc {})", m.version),
            _ => "ok".into(),
        };
        let (cpu, mem) = match &m.load {
            Some(l) => (format!("{:.0}% of {}", l.load1 / f64::from(l.ncpu.max(1)) * 100.0, l.ncpu), format!("{}%", l.mem_free)),
            None => ("-".into(), "-".into()),
        };
        let tags = if m.conf.tags.is_empty() { "-".into() } else { m.conf.tags.join(",") };
        let name = if m.on.is_none() { format!("local ({})", m.host) } else { m.name.clone() };
        rows.push(vec![
            name,
            state,
            cpu,
            mem,
            detail.slots(true, m.agents),
            detail.slots(false, m.jobs),
            tags,
        ]);
    }
    print!("{}", out::table(&rows));
    for (m, detail) in world.machines.iter().zip(&info).filter(|(m,_)| m.reachable()) {
        let message = detail.summary();
        if !message.is_empty() {
            println!("{}  {message}", m.name);
        }
    }
    show_tasks(&view);
    for m in world.machines.iter().filter(|m| !m.reachable()) {
        println!("{}: {}{}", m.name, m.state, m.why.as_ref().map(|w| format!(" ({w})")).unwrap_or_default());
    }
    if world.machines.len() == 1 {
        println!("only this machine so far: hp init (or hp add <ssh-host>)");
    }
    println!("{live_jobs} pool job(s) running · hp ls");
    Ok(0)
}

/// What the pool calls a machine: `local` for this one.
pub fn label(m: &Machine, _world: &World) -> String {
    m.name.clone()
}

/// `M2 Max · 12 cores · 32 GB`, from what its probe said.
pub fn about(m: &Machine) -> String {
    let Some(l) = &m.load else { return String::new() };
    let mut parts = Vec::new();
    let model = l.model.trim_start_matches("Apple ").trim();
    if !model.is_empty() {
        parts.push(model.split(" @ ").next().unwrap_or(model).replace("(R)", "").replace("(TM)", "").replace(" CPU", ""));
    }
    parts.push(format!("{} cores", l.ncpu));
    if l.mem_gb > 0.0 {
        parts.push(format!("{:.0} GB", l.mem_gb));
    }
    parts.join(&format!(" {} ", ui::sep()))
}

/// A card per machine: what it is, its CPU and memory as meters, its room.
fn status_cards(world: &World, info: &[MachineInfo], view: &View, live_jobs: usize) {
    let cols = ui::columns();
    let name_w = world.machines.iter().map(|m| ui::width(&m.name)).max().unwrap_or(5).max(5);
    let g = ui::g();
    println!();
    for (m, detail) in world.machines.iter().zip(info) {
        let (glyph, state) = match () {
            _ if !m.reachable() => (ui::bad(g.ring), m.state.replace('_', " ")),
            _ if m.conf.disabled => (ui::dim(g.ring), "disabled: only with --on".into()),
            _ if detail.paused || detail.stale_load || !detail.capacity_known => (ui::warn(g.ring), String::new()),
            _ => (ui::good(g.dot), String::new()),
        };
        let mut what = Vec::new();
        if m.reachable() {
            let summary = detail.summary();
            if !summary.is_empty() {
                what.push(summary);
            }
        }
        if m.on.is_none() {
            what.push(format!("this machine ({})", m.host));
        }
        if m.reachable() {
            let a = about(m);
            if !a.is_empty() {
                what.push(a);
            }
            if m.on.is_some() {
                let hc = format!("hc {}", m.version);
                what.push(if m.version == world.me.version { hc } else { ui::warn(format!("{hc}, {} here", world.me.version)) });
            }
        } else {
            what.push(ui::bad(&state));
        }
        if m.conf.disabled {
            what.push(ui::dim(&state));
        }
        let tags = m.conf.tags.iter().map(ui::accent).collect::<Vec<_>>().join(" ");
        let head = format!("  {glyph} {}  {}", ui::pad(&ui::bold(&m.name), name_w), ui::dim(what.join(&format!(" {} ", g.sep))));
        let room = cols.saturating_sub(ui::width(&head) + 4);
        match tags.is_empty() || ui::width(&tags) > room {
            true => println!("{}", ui::fit(&head, cols - 1)),
            false => println!("{head}{}{tags}", " ".repeat(cols.saturating_sub(ui::width(&head) + ui::width(&tags) + 2).clamp(2, 6))),
        }
        let lead = " ".repeat(4 + name_w + 2);
        if !m.reachable() {
            let text = match m.state.as_str() {
                "needs_login" => format!("hc machine login {}", m.name),
                _ => "Check the connection with hc machine ls".into(),
            };
            for (i, l) in ui::wrap(&text, cols.saturating_sub(lead.len() + 3)).iter().enumerate() {
                let arrow = if i == 0 { ui::accent(g.arrow) } else { " ".into() };
                println!("{lead}{arrow} {l}");
            }
            println!();
            continue;
        }
        let rooms = format!("{} {} {}", detail.slots(true, m.agents), ui::dim(g.sep), detail.slots(false, m.jobs));
        // The widest meters that leave the line on one row.
        let line = |w: usize| {
            let mut line = Vec::new();
            if let Some(l) = &m.load {
                let cpu = l.load1 / f64::from(l.ncpu.max(1));
                let mem = f64::from(100 - l.mem_free.min(100)) / 100.0;
                for (what, share) in [("cpu", cpu), ("mem", mem)] {
                    let pct = ui::pad_left(&format!("{:.0}%", share * 100.0), 4);
                    line.push(match w {
                        0 => format!("{} {}", ui::dim(what), ui::paint(ui::level(share), pct)),
                        w => format!("{} {} {}", ui::dim(what), ui::meter(share, w, ui::level(share)), ui::paint(ui::level(share), pct)),
                    });
                }
            }
            line.push(rooms.clone());
            line.join("   ")
        };
        let shown = [16, 10, 6, 0].into_iter().map(line).find(|l| lead.len() + ui::width(l) < cols);
        println!("{lead}{}", shown.unwrap_or_else(|| ui::fit(&line(0), cols.saturating_sub(lead.len() + 1))));
        println!();
    }
    show_tasks(view);
    let up: Vec<&Machine> = world.machines.iter().filter(|m| m.reachable() && !m.conf.disabled).collect();
    let cores: u32 = up.iter().filter_map(|m| m.load.as_ref()).map(|l| l.ncpu).sum();
    let mem: f64 = up.iter().filter_map(|m| m.load.as_ref()).map(|l| l.mem_gb).sum();
    let mut foot = vec![format!("{} up", plural(up.len(), "machine"))];
    let reporting = up.iter().filter(|m| m.load.is_some()).count();
    if reporting < up.len() {
        foot.push(format!("{reporting} reporting"));
    }
    if cores > 0 {
        foot.push(format!("{cores} cores"));
    }
    if mem > 0.0 {
        foot.push(format!("{mem:.0} GB"));
    }
    foot.push(format!("{} running", plural(live_jobs, "terminal")));
    println!("  {}", ui::dim(foot.join(&format!(" {} ", g.sep))));
    if world.machines.len() == 1 {
        println!("  {} add your other machines: {}", ui::accent(g.arrow), ui::bold("hp init"));
    } else if live_jobs > 0 {
        println!("  {} {}", ui::accent(g.arrow), ui::dim("hp ls"));
    }
    println!();
}

fn show_tasks(view: &View) {
    let mut tasks: Vec<_> = view.tasks.iter().filter(|t| t.live || t.activity.iter().any(|a| !a.entry.state.complete())).collect();
    if tasks.is_empty() {
        return;
    }
    tasks.sort_by_key(|t| t.kind != "agent");
    for task in tasks {
        let title = task.title();
        if ui::pretty() {
            println!("  {}", ui::fit(&title, ui::columns().saturating_sub(3)));
        } else {
            println!("{title}");
        }
        task.details(4, false);
    }
    if ui::pretty() {
        println!();
    }
}

/// What to do about a machine the pool can't use, and a note on it.
pub fn remedy(m: &Machine) -> (String, Option<String>) {
    match (m.state.as_str(), &m.ssh) {
        ("needs_login", _) => (format!("hc machine login {}", m.name), Some("ssh needs you once: a password, a code or its host key".into())),
        ("connecting", _) => ("it is connecting: try again in a moment".into(), None),
        (_, Some(target)) => ("is it on and online? The pool reconnects once it answers".into(), Some(format!("check with ssh {target}"))),
        (_, None) => ("is it on? The pool reconnects once its --via command reaches it".into(), None),
    }
}

/// Machines `--on`/`--needs` keep (disabled ones too: these are your
/// commands, not placement), reachable or not.
pub fn wanted<'w>(world: &'w World, a: &args::Args) -> Result<Vec<&'w Machine>> {
    let on = a.list("on");
    let needs = a.list("needs");
    for name in &on {
        world.find(name)?;
    }
    Ok(world
        .machines
        .iter()
        .filter(|m| on.is_empty() || on.contains(&m.name) || (m.on.is_none() && on.contains(&world.me.name)))
        .filter(|m| needs.iter().all(|t| m.conf.tags.contains(t)))
        .collect())
}

/// The reachable ones of those.
fn chosen<'w>(world: &'w World, a: &args::Args) -> Result<Vec<&'w Machine>> {
    Ok(wanted(world, a)?.into_iter().filter(|m| m.reachable()).collect())
}

pub fn each(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["json"], &["on", "needs", "timeout", "lines"], true)?;
    if a.flag("help") || a.rest.is_empty() {
        println!(
            "hp each [--on M,N] [--needs T] [--timeout S] [--lines N] -- <command>\n\nRuns a shell command on every machine at once (with each one's login PATH)\nand prints the end of what each wrote. Exits 1 if any failed."
        );
        return Ok(if a.flag("help") { 0 } else { 2 });
    }
    let line = match a.rest.len() {
        1 => a.rest[0].clone(),
        _ => out::shell_join(&a.rest),
    };
    let cfg = config::load()?;
    let mut hc = Hc::connect()?;
    let world = World::discover(&mut hc, &cfg)?;
    let machines = chosen(&world, &a)?;
    let timeout = a.num::<f64>("timeout")?.unwrap_or(120.0);
    let lines = a.num::<usize>("lines")?.unwrap_or(20);
    let s = ui::spin(format!("Running on {}: {line}", plural(machines.len(), "machine")));
    let results: Vec<(&Machine, Result<hc::ExecOut>)> = std::thread::scope(|s| {
        let handles: Vec<_> = machines
            .iter()
            .map(|m| {
                let line = &line;
                (*m, s.spawn(move || -> Result<hc::ExecOut> {
                    let mut hc = Hc::connect()?;
                    let env = pool::env_for(&mut hc, m);
                    let argv = ["sh".to_string(), "-c".into(), line.clone()];
                    Ok(hc.exec(m.on.as_deref(), &argv, None, &env, None, timeout)?)
                }))
            })
            .collect();
        handles.into_iter().map(|(m, h)| (m, h.join().unwrap_or_else(|_| Err(Error::new("crashed"))))).collect()
    });
    s.clear();
    let mut code = 0;
    let mut json_out = Vec::new();
    let pretty = ui::pretty() && !a.flag("json");
    for (m, r) in results {
        match r {
            Ok(o) => {
                if !o.ok() {
                    code = 1;
                }
                let status = match (o.timed_out, o.code) {
                    (true, _) => "timed out".to_string(),
                    (_, Some(c)) => format!("exit {c}"),
                    _ => "killed".into(),
                };
                if a.flag("json") {
                    json_out.push(json!({"machine": m.name, "ok": o.ok(), "result": status, "stdout": o.text(), "stderr": String::from_utf8_lossy(&o.stderr)}));
                    continue;
                }
                let text = out::tail(&o.text(), lines);
                let err = if o.ok() { String::new() } else { out::tail(&String::from_utf8_lossy(&o.stderr), lines) };
                if pretty {
                    let glyph = if o.ok() { ui::good(ui::g().ok) } else { ui::bad(ui::g().bad) };
                    let status = if o.ok() { ui::dim(&status) } else { ui::bad(&status) };
                    println!("{glyph} {}  {status}", ui::bold(&m.name));
                    for l in text.lines().chain(err.lines()) {
                        println!("  {} {}", ui::dim(ui::g().pipe), ui::fit(&l.replace('\t', "  "), ui::columns().saturating_sub(5)));
                    }
                    continue;
                }
                println!("== {}  {status}", m.name);
                if !text.is_empty() {
                    println!("{text}");
                }
                if !err.is_empty() {
                    println!("{err}");
                }
            }
            Err(e) => {
                code = 1;
                match (a.flag("json"), pretty) {
                    (true, _) => json_out.push(json!({"machine": m.name, "ok": false, "result": "error", "error": e.msg})),
                    (false, true) => println!("{} {}  {}", ui::bad(ui::g().bad), ui::bold(&m.name), ui::bad(&e.msg)),
                    (false, false) => println!("== {}  error: {e}", m.name),
                }
            }
        }
    }
    // Machines it couldn't run on: said, though they don't fail the run.
    for m in wanted(&world, &a)?.into_iter().filter(|m| !m.reachable()) {
        let state = m.state.replace('_', " ");
        match (a.flag("json"), pretty) {
            (true, _) => json_out.push(json!({"machine": m.name, "ok": false, "result": "skipped", "why": state})),
            (false, true) => println!("{} {}  {}", ui::dim(ui::g().ring), ui::bold(&m.name), ui::dim(format!("skipped: {state}"))),
            (false, false) => println!("== {}  skipped: {state}", m.name),
        }
    }
    if a.flag("json") {
        println!("{}", Value::Array(json_out));
    }
    Ok(code)
}

/// Reduce version output and Git identity on the target. Neither a CLI's
/// arbitrary first line nor personal author details belong in a reply.
const CHECK: &str = r#"for c in "$@"; do
  bin=$c
  case ${c##*/} in agp-codex) bin=${c%-codex} ;; esac
  if command -v "$bin" >/dev/null 2>&1; then
    v=$("$bin" --version </dev/null 2>/dev/null | awk 'NR==1 {
      for (i=1; i<=NF; i++) if ($i ~ /^v?[0-9]+(\.[0-9]+)+$/ && length($i)<32) {print $i; exit}
      exit
    }')
    printf '%s\t%s\n' "$c" "${v:-?}"
  fi
done
# A compute-only check requests just git. Skip the author probe there.
if [ "$#" -gt 1 ] && git config --global user.email 2>/dev/null | grep -q .; then printf '@identity\t1\n'; fi
printf '@disk\t%s\n' "$(df -Pk "$HOME" 2>/dev/null | awk 'NR==2{printf "%d", $4/1048576}')"
os=$(uname -s 2>/dev/null)
case $os in MINGW*|MSYS*) os=Windows ;; esac
printf '@os\t%s\n' "$os"
"#;

pub struct Health {
    /// Programs found, with their versions: git first, then the agents.
    pub tools: Vec<(String, String)>,
    pub has_identity: bool,
    pub hosts_agents: bool,
    readiness: Option<readiness::Report>,
    participation: Option<crate::policy::Policy>,
    routes: Option<Result<Vec<Route>>>,
    pub disk_gb: Option<u64>,
    /// `uname -s` there: `Darwin`, `Linux`.
    pub os: String,
}

impl Health {
    pub fn has_git(&self) -> bool {
        self.tools.iter().any(|(t, _)| t == "git")
    }

    pub fn agents(&self) -> Vec<(String, String)> {
        self.tools.iter().filter(|(t, _)| t != "git").cloned().collect()
    }
}

fn parse_health(text: &str) -> Health {
    let mut h = Health {
        tools: Vec::new(), has_identity: false, hosts_agents: true, readiness: None, participation: None,
        routes: None, disk_gb: None, os: String::new(),
    };
    for line in text.lines() {
        let Some((k, v)) = line.split_once('\t') else { continue };
        match k {
            "@identity" => h.has_identity = v == "1",
            "@os" => h.os = v.trim().into(),
            "@disk" => h.disk_gb = v.trim().parse().ok(),
            _ if k.starts_with('@') => {}
            _ => h.tools.push((k.into(), version_of(v))),
        }
    }
    h
}

/// Every machine in `ms` checked at once (`refresh`: its login PATH asked
/// again first).
pub fn health_of<'m>(ms: &[&'m Machine], cfg: &Config, refresh: bool) -> Vec<(&'m Machine, Result<Health>)> {
    check_health(ms, cfg, refresh, None, false)
}

/// How long doctor waits for a machine. A launch gives up much sooner
/// (readiness::BUDGET), but a slow machine isn't a broken one.
const DOCTOR: Duration = Duration::from_secs(10);

/// Doctor checks each host's installed agents while its connection is open.
/// One stalled diagnostic must not use up another computer's login budget.
fn check_health<'m>(
    ms: &[&'m Machine],
    cfg: &Config,
    refresh: bool,
    doctor: Option<&readiness::Deadline>,
    shared: bool,
) -> Vec<(&'m Machine, Result<Health>)> {
    let mut programs = vec!["git".to_string()];
    programs.extend(cfg.defaults.agents.iter().cloned());
    std::thread::scope(|s| {
        let handles: Vec<_> = ms
            .iter()
            .map(|m| {
                let programs = &programs;
                (*m, s.spawn(move || -> Result<Health> {
                    let mut hc = match doctor {
                        Some(limit) => Hc::connect_until(limit)?,
                        None => Hc::connect()?,
                    };
                    if refresh && m.on.is_some() {
                        pool::capture_path(&mut hc, m);
                    }
                    let env = pool::env_for(&mut hc, m);
                    let roles = sharing::snapshot(&mut hc, m)?;
                    let hosts_agents = roles.policy().map_or(!shared, |p| !p.agents.is_empty());
                    let mut args: Vec<&str> = programs.iter().map(String::as_str).filter(|&p| {
                        p == "git" || roles.policy().map_or(hosts_agents, |policy| policy.agents.contains(readiness::basename(p)))
                    }).collect();
                    if let Some(policy) = roles.policy() {
                        for name in &policy.agents {
                            if !args.iter().any(|arg| readiness::basename(arg) == name) {
                                args.push(name);
                            }
                        }
                    }
                    let timeout = doctor.map_or(60.0, |d| d.remaining().as_secs_f64());
                    let o = hc.sh(m.on.as_deref(), CHECK, &args, &env, timeout)
                        .map_err(|_| Error::new("couldn't run the machine check"))?;
                    if !o.ok() || o.truncated {
                        fail!("machine check failed");
                    }
                    let mut health = parse_health(&o.text());
                    health.hosts_agents = hosts_agents;
                    health.participation = roles.policy().cloned();
                    if let Some(limit) = doctor {
                        let agents = health.agents().into_iter().map(|(name, _)| name).collect();
                        let mut request = readiness::Request { agents, ..Default::default() };
                        if roles.policy().is_some_and(|p| p.lend_compute) {
                            request.tools.insert("python3".into());
                        }
                        if !request.agents.is_empty() || !request.tools.is_empty() {
                            health.readiness = readiness::fresh(&mut hc, m, &request, &env, &limit.capped(readiness::BUDGET)).ok();
                        }
                        if let Some(policy) = roles.policy().filter(|_| hosts_agents) {
                            let ids: Vec<_> = policy.helpers.iter().cloned().collect();
                            health.routes = Some(sharing::routes(m, &ids, &limit.capped(readiness::BUDGET)));
                        }
                    }
                    Ok(health)
                }))
            })
            .collect();
        handles.into_iter().map(|(m, h)| (m, h.join().unwrap_or_else(|_| Err(Error::new("crashed"))))).collect()
    })
}

/// Who git commits as here: (name, email), when both are set.
pub fn git_identity() -> Option<(String, String)> {
    let get = |k: &str| {
        let out = std::process::Command::new("git").args(["config", "--global", k]).output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
            .filter(|v| !v.is_empty() && !v.chars().any(char::is_control) && !crate::transfer::sensitive(v))
    };
    Some((get("user.name")?, get("user.email")?))
}

pub fn set_identity(hc: &mut Hc, m: &Machine, name: &str, email: &str) -> Result<()> {
    let env = pool::env_for(hc, m);
    let o = hc.sh(m.on.as_deref(), r#"git config --global user.name "$1" && git config --global user.email "$2""#, &[name, email], &env, 30.0)?;
    match o.ok() {
        true => Ok(()),
        false => Err(Error::new(o.why())),
    }
}

/// One finding of `doctor`: how bad, about what, and what puts it right.
struct Finding {
    tone: Tone,
    what: String,
    fix: Option<String>,
}

/// Keep an agent's version and readiness together when a summary wraps.
fn doctor_lines(summary: &str, room: usize) -> Vec<String> {
    let sep = format!(" {} ", ui::sep());
    let mut lines: Vec<String> = Vec::new();
    for part in summary.split(&sep) {
        if let Some(line) = lines.last_mut().filter(|l| ui::width(l) + ui::width(&sep) + ui::width(part) <= room) {
            line.push_str(&sep);
            line.push_str(part);
        } else {
            lines.extend(ui::wrap(part, room));
        }
    }
    lines
}

pub fn doctor(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &["refresh", "fix", "yes"], &["on", "needs"], false)?;
    if a.flag("help") {
        println!(
            "hp doctor [--on M,N] [--needs T] [--refresh] [--fix [--yes]]
hp doctor --checks

Check roles, hc, Git, disk, agent logins, helper Python 3 and direct links.
--refresh reads the login PATH again. --fix offers to update hc, repair hc
logins, set Git identities and install the agent skill. Scripts need
--yes for changes. Sign in to agents on their hosts.

In the agent shell, --checks reports which tools find the job wrapper
first on PATH. Use ls --all to see where a check actually ran."
        );
        return Ok(0);
    }
    let (cfg, config_problem) = match config::load() {
        Ok(c) => (c, None),
        Err(e) => (Config::default(), Some(e.msg)),
    };
    let mut hc = Hc::connect()?;
    let world = World::discover(&mut hc, &cfg)?;
    if a.flag("fix") {
        let names: Vec<String> = wanted(&world, &a)?.iter().map(|m| m.name.clone()).collect();
        fix(&mut hc, &world, &cfg, a.flag("yes"), &names)?;
        if ui::live() {
            eprintln!();
        }
    }
    let world = World::discover(&mut hc, &cfg)?;
    let wanted = wanted(&world, &a)?;
    let reachable: Vec<&Machine> = wanted.iter().copied().filter(|m| m.reachable()).collect();
    let s = ui::spin(format!("Checking {}", plural(wanted.len(), "machine")));
    let local_policy = sharing::snapshot(&mut hc, &world.machines[0])?;
    let shared = local_policy.policy().is_some();
    let reports = check_health(&reachable, &cfg, a.flag("refresh"), Some(&readiness::Deadline::new(Instant::now() + DOCTOR)), shared);
    s.clear();
    let need_skill = wanted.iter().any(|m| m.on.is_none())
        && local_policy.policy().is_none_or(|p| p.agents.contains("claude"));
    let skills = if need_skill { installed_skills() } else { Vec::new() };
    let stale_skill = skills.iter().any(|p| std::fs::read_to_string(p).is_ok_and(|s| s != SKILL));
    // Findings per machine, in the pool's order, then this machine's own.
    let mut found: Vec<(String, Vec<Finding>, String)> = Vec::new();
    let mut agent_issues = 0;
    for m in &wanted {
        let mut f = Vec::new();
        if !m.reachable() {
            let fix = match remedy(m) {
                (fix, _) if m.state == "needs_login" => format!("{fix} (or doctor --fix)"),
                (fix, Some(more)) => format!("{fix} ({more})"),
                (fix, None) => fix,
            };
            let state = m.state.replace('_', " ");
            f.push(Finding { tone: Tone::Bad, what: m.why.clone().unwrap_or_else(|| state.clone()), fix: Some(fix) });
            found.push((m.name.clone(), f, state));
            continue;
        }
        let Some((_, report)) = reports.iter().find(|(r, _)| r.name == m.name) else { continue };
        let h = match report {
            Ok(h) => h,
            Err(e) => {
                f.push(Finding { tone: Tone::Bad, what: format!("couldn't check it: {e}"), fix: None });
                found.push((m.name.clone(), f, "error".into()));
                continue;
            }
        };
        // hc, git and disk first: the agents' list can be long.
        let mut parts = vec![format!("hc {}", if m.on.is_some() { &m.version } else { &world.me.version })];
        if let Some(policy) = &h.participation {
            parts.push(sharing::role(policy).into());
            if policy.paused {
                parts.push("paused".into());
            }
            if let Some(note) = sharing::cold_install_note(policy, m.cap(Kind::Job, &cfg.defaults)) {
                parts.push(note.into());
            }
            if policy.lend_compute {
                match h.readiness.as_ref().and_then(|r| r.tools.get("python3")) {
                    Some(true) => {}
                    Some(false) => f.push(Finding { tone: Tone::Warn,
                        what: "Python 3 unavailable for agent checks".into(),
                        fix: Some(readiness::PYTHON_HINT.into()) }),
                    None => f.push(Finding { tone: Tone::Warn, what: "Couldn't check the Python 3 runtime".into(),
                        fix: Some("Check the connection and run hp doctor --refresh.".into()) }),
                }
            }
            for name in &policy.agents {
                if !h.tools.iter().any(|(t, _)| readiness::basename(t) == name) {
                    parts.push(format!("{name} (missing)"));
                    f.push(Finding { tone: Tone::Bad, what: format!("{name} is missing from the login PATH"),
                        fix: Some(format!("install {name} on {} and run hp doctor --refresh", m.name)) });
                }
            }
            match &h.routes {
                Some(Ok(routes)) => {
                    parts.push(format!("herdr-pool {}", env!("CARGO_PKG_VERSION")));
                    for (id, route) in policy.helpers.iter().zip(routes) {
                        let name = sharing::name_for(&world, id);
                        parts.push(format!("helper {name} ({})", route.label()));
                        if *route != Route::Direct && *route != Route::Paused {
                            f.push(Finding { tone: Tone::Bad, what: format!("{name} has {}", route.label()),
                                fix: Some(route.remedy(&m.name, name)) });
                        }
                    }
                }
                Some(Err(e)) => f.push(Finding { tone: Tone::Bad, what: e.msg.clone(), fix: None }),
                None => {}
            }
        } else if shared {
            parts.push("not enrolled".into());
        }
        parts.extend(h.tools.iter().filter(|(t, _)| t == "git").map(|(t, v)| format!("{t} {v}")));
        if let Some(gb) = h.disk_gb {
            parts.push(format!("{gb} GB free"));
        }
        for (t, v) in h.agents() {
            let state = h.readiness.as_ref().map_or(AgentState::Unavailable, |r| r.agent(&t));
            parts.push(format!("{t} {v} ({})", state.label()));
            let sign_in = sharing::login_fix(&t);
            let (what, fix) = match state {
                AgentState::SignedOut => (format!("{t} is signed out"), sign_in.as_str()),
                AgentState::Expired => (format!("the {t} session expired"), sign_in.as_str()),
                AgentState::Unverified if readiness::has_login_check(&t) => {
                    (format!("couldn't verify the {t} login"), "check that agent's login on that computer")
                }
                AgentState::Missing | AgentState::Unavailable => {
                    (format!("couldn't check {t}"), "check its login PATH and run hp doctor --refresh")
                }
                _ => continue,
            };
            agent_issues += 1;
            f.push(Finding { tone: Tone::Warn, what, fix: Some(fix.into()) });
        }
        let summary = parts.join(&format!(" {} ", ui::sep()));
        if !h.has_git() {
            f.push(Finding { tone: Tone::Bad, what: "git is missing (or not on its login PATH)".into(), fix: Some("install git there".into()) });
        }
        if h.hosts_agents && h.participation.is_none() && h.agents().is_empty() {
            let names = cfg.defaults.agents.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
            f.push(Finding {
                tone: Tone::Bad,
                what: format!("none of the agents ({names}, ...) is on its login PATH"),
                fix: Some("install one there and log in once; doctor --refresh if it is installed".into()),
            });
        }
        if h.hosts_agents && !h.has_identity {
            f.push(Finding {
                tone: Tone::Bad,
                what: "git user.email is unset there, so agents can't commit".into(),
                fix: Some("git config --global user.email ... (or doctor --fix)".into()),
            });
        }
        if h.disk_gb.is_some_and(|gb| gb < 10) {
            f.push(Finding { tone: Tone::Warn, what: "under 10 GB free".into(), fix: Some("hp gc --purge frees warm trees".into()) });
        }
        if m.on.is_some() && m.version != world.me.version {
            f.push(Finding {
                tone: Tone::Warn,
                what: format!("hc {} there, {} here", m.version, world.me.version),
                fix: Some(format!("hc machine update {} (or doctor --fix)", m.name)),
            });
        }
        found.push((m.name.clone(), f, summary));
    }
    let mut local = Vec::new();
    if let Some(e) = &config_problem {
        local.push(Finding { tone: Tone::Bad, what: format!("config: {e}"), fix: Some(format!("fix {}", config::path().display())) });
    }
    if need_skill && skills.is_empty() {
        local.push(Finding { tone: Tone::Warn, what: "the agent skill isn't installed".into(), fix: Some("hp skill install".into()) });
    } else if stale_skill {
        local.push(Finding { tone: Tone::Warn, what: "the agent skill is out of date".into(), fix: Some("hp skill install".into()) });
    }
    let problems: usize = found.iter().map(|(_, f, _)| f.len()).sum::<usize>() + local.len();
    if !ui::pretty() {
        // Plain: one line per machine, then the problems, as agents expect.
        println!("hc {} ({}) · config {}", world.me.version, hc::binary().display(), config::path().display());
        if !skills.is_empty() {
            println!("skill: {}", skills.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", "));
        }
        let mut lines = Vec::new();
        for (name, f, summary) in &found {
            match reports.iter().find(|(m, _)| m.name == *name).and_then(|(_, r)| r.as_ref().ok()) {
                Some(health) if health.participation.is_some() && !f.is_empty() => println!("{name}  needs attention · {summary}"),
                Some(_) => println!("{name}  ok{}", if summary.is_empty() { String::new() } else { format!(" · {summary}") }),
                None => println!("{name}  {summary}"),
            }
            lines.extend(f.iter().map(|x| format!("{name}: {}{}", x.what, x.fix.as_ref().map(|f| format!(": {f}")).unwrap_or_default())));
        }
        lines.extend(local.iter().map(|x| format!("{}{}", x.what, x.fix.as_ref().map(|f| format!(": {f}")).unwrap_or_default())));
        match lines.is_empty() {
            true => println!("all good"),
            false => lines.iter().for_each(|l| println!("- {l}")),
        }
        return Ok(if problems == 0 { 0 } else { 1 });
    }
    let g = ui::g();
    let cols = ui::columns();
    let mark = |tone: Tone| match tone {
        Tone::Bad => ui::bad(g.bad),
        Tone::Warn => ui::warn(g.warn),
        _ => ui::good(g.ok),
    };
    let worst = |f: &[Finding]| f.iter().map(|x| x.tone).find(|t| *t == Tone::Bad).or_else(|| f.first().map(|x| x.tone)).unwrap_or(Tone::Good);
    // A finding: wrapped under its mark, what puts it right under that.
    let show = |x: &Finding| {
        let room = cols.saturating_sub(12).max(24);
        for (i, l) in ui::wrap(&x.what, room).iter().enumerate() {
            println!("      {} {l}", if i == 0 { mark(x.tone) } else { " ".into() });
        }
        for (i, l) in x.fix.iter().flat_map(|f| ui::wrap(f, room)).enumerate() {
            println!("        {} {}", if i == 0 { ui::accent(g.arrow) } else { " ".into() }, ui::dim(l));
        }
    };
    let name_w = found.iter().map(|(n, _, _)| ui::width(n)).max().unwrap_or(0);
    println!();
    for (name, f, summary) in &found {
        let head = format!("  {} {}  ", mark(worst(f)), ui::pad(&ui::bold(name), name_w));
        let indent = " ".repeat(ui::width(&head));
        let checked = reports.iter().any(|(m, r)| m.name == *name && r.is_ok());
        for (i, line) in doctor_lines(summary, cols.saturating_sub(indent.len() + 1).max(12)).iter().enumerate() {
            let lead = if i == 0 { &head } else { &indent };
            println!("{lead}{}", if checked { ui::dim(line) } else { ui::bad(line) });
        }
        f.iter().for_each(show);
    }
    // This machine's own part: the skill, the config.
    let mut here = Vec::new();
    if !skills.is_empty() {
        here.push(format!("agent skill in {}", plural(skills.len(), "folder")));
    }
    here.push(format!("config {}", crate::onboard::tilde(&config::path().to_string_lossy())));
    println!();
    println!("  {} {}", mark(worst(&local)), ui::dim(ui::fit(&here.join(&format!(" {} ", g.sep)), cols.saturating_sub(5))));
    local.iter().for_each(show);
    println!();
    match problems {
        0 => println!("  {} {}", ui::good(g.ok), ui::good("All checks passed")),
        n => println!(
            "  {} {}  {}",
            ui::bad(g.bad),
            ui::bad(plural(n, "problem")),
            ui::dim(if n == agent_issues || a.flag("fix") { "follow the steps above" } else { "hp doctor --fix puts right what it can" })
        ),
    }
    println!();
    Ok(if problems == 0 { 0 } else { 1 })
}

/// `doctor --fix`: logins, git identities, hc versions, the skill.
/// Only on the machines named in `only`. Nothing changes without a yes:
/// `--yes`, or the person's answer at a terminal.
fn fix(hc: &mut Hc, world: &World, cfg: &Config, yes: bool, only: &[String]) -> Result<()> {
    let ask = !yes && ui::can_ask();
    for m in world.machines.iter().filter(|m| m.state == "needs_login" && only.contains(&m.name)) {
        let go = match ask {
            true => ui::confirm(&format!("Log in to {} again?", m.name), "hc machine login: ssh may ask for a password or a code", true)?,
            false => false,
        };
        if go {
            let _ = std::process::Command::new(hc::binary()).args(["machine", "login", &m.name]).status();
        } else {
            ui::step(Tone::Warn, &format!("{} needs you to log in: hc machine login {}", m.name, m.name), &[]);
        }
    }
    let world = World::discover(hc, cfg)?;
    crate::onboard::tune(hc, &world, cfg, yes, Some(only))?;
    if only.iter().any(|name| name == pool::LOCAL) && sharing::uses_skill(hc, &world)? {
        crate::onboard::skill(yes)?;
    }
    Ok(())
}

/// `git version 2.39.5 (Apple Git-154)` -> `2.39.5`.
fn version_of(text: &str) -> String {
    text.split_whitespace()
        .find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()) && w.contains('.'))
        .unwrap_or(text.trim())
        .trim_start_matches('v')
        .to_string()
}

/// Ask for the login PATH again and copy eligible templates to agent hosts.
pub fn refresh(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &[], &["on", "needs"], false)?;
    if a.flag("help") {
        println!("hp refresh [--on M,N]: refresh login PATH, copy eligible hc templates to agent hosts and update the files in mirror there");
        return Ok(0);
    }
    let cfg = config::load()?;
    let mut hc = Hc::connect()?;
    let world = World::discover(&mut hc, &cfg)?;
    let templates = local_templates();
    let mut code = 0;
    for m in chosen(&world, &a)?.into_iter().filter(|m| m.on.is_some()) {
        let s = ui::spin(format!("Refreshing {}", m.name));
        let done = prepare(&mut hc, &world.machines[0], m, &templates).and_then(|msg| {
            // Without sharing, a launch brings them where they are needed.
            if !sharing::snapshot(&mut hc, m)?.policy().is_some_and(|p| !p.agents.is_empty()) {
                return Ok(msg);
            }
            let env = pool::env_for(&mut hc, m);
            let files = crate::mirror::sync(&mut hc, m, &cfg, &world.me.id, &env)?;
            Ok(files.map_or(msg.clone(), |files| format!("{msg} {} {files}", ui::sep())))
        });
        match done {
            Ok(msg) if ui::live() => s.ok(format!("{}  {}", m.name, ui::dim(msg))),
            Ok(msg) => println!("{}: {msg}", m.name),
            Err(e) => {
                code = 1;
                match ui::live() {
                    true => s.fail(format!("{}: {e}", m.name)),
                    false => println!("{}: {e}", m.name),
                }
            }
        }
    }
    Ok(code)
}

pub struct Template {
    name: String,
    agent: String,
    body: Vec<u8>,
}

pub fn prepare(hc: &mut Hc, local: &Machine, m: &Machine, templates: &[Template]) -> Result<String> {
    prepare_for(hc, local, m, templates, None)
}

pub(crate) fn prepare_for(
    hc: &mut Hc, local: &Machine, m: &Machine, templates: &[Template], expected: Option<&crate::policy::Policy>,
) -> Result<String> {
    let target = sharing::snapshot(hc, m)?;
    if expected.is_some() && target.policy() != expected {
        fail!("participation changed on {}. Check its roles before retrying", m.name);
    }
    let caller = sharing::snapshot(hc, local)?;
    let legacy = target.policy().is_none() && caller.policy().is_none();
    let role = target.policy().map(sharing::role).unwrap_or(if legacy { "native" } else { "not enrolled" });
    let path = pool::capture_path(hc, m).ok_or("couldn't read its login shell's PATH")?;
    let mut count = 0;
    let skipped = if target.policy().is_some_and(|p| p.agents.is_empty()) { "no templates copied" } else { "no hc templates to copy" };
    if !templates.is_empty() {
        // Keep legacy copies only between two unconfigured computers.
        // An unknown role or document error must never grant access.
        let selected: Vec<_> = templates.iter().filter(|t| {
            legacy || target.policy().is_some_and(|p| p.agents.contains(&t.agent))
        }).collect();
        if !selected.is_empty() {
            let names: Vec<_> = selected.iter().map(|t| t.name.as_str()).collect();
            let check = r#"dir="${XDG_CONFIG_HOME:-$HOME/.config}/herdr-core/templates"
[ ! -L "$dir" ] || exit 1
for name do [ ! -L "$dir/$name" ] || exit 1; done
printf '%s' "$dir""#;
            let out = hc.sh(m.on.as_deref(), check, &names, &Env::new(), 30.0)
                .map_err(|_| Error::new("couldn't check the template destination"))?;
            let dir = out.text();
            if !out.ok() || out.truncated || !dir.starts_with('/') || dir.chars().any(char::is_control)
                || crate::transfer::sensitive(&dir) {
                fail!("couldn't safely locate hc templates there");
            }
            for t in selected {
                hc.write_file(m.on.as_deref(), &format!("{dir}/{}", t.name), &t.body)
                    .map_err(|_| Error::new("couldn't copy the hc template"))?;
                count += 1;
            }
        }
    }
    let copied = match count {
        0 => skipped.to_string(),
        n => format!("{} copied", plural(n, "hc template")),
    };
    Ok(format!("login PATH has {} entries {} {role}, {copied}", path.split(':').count(), ui::sep()))
}

fn template(name: String, body: Vec<u8>) -> Option<Template> {
    let text = std::str::from_utf8(&body).ok()?;
    if !crate::policy::valid_name(&name) || !name.ends_with(".md")
        || crate::transfer::sensitive(&name) || crate::transfer::sensitive(text) || text.contains('\0') {
        return None;
    }
    // Only copy simple declarative templates. Do not copy environment
    // assignments, profile selectors, a second command or unknown metadata.
    let mut lines = text.lines();
    if lines.next()? != "---" {
        return None;
    }
    let mut agent = None;
    loop {
        let line = lines.next()?.trim();
        if line == "---" { break; }
        if line.is_empty() || line.starts_with('#') { continue; }
        match line.split_once(':')? {
            ("description", _) | ("name", _) => {}
            ("command", cmd) if agent.is_none() => {
                if cmd.contains(['=', '$', ';', '|', '&', '>', '<', '\x60'])
                    || cmd.contains("--profile") || cmd.contains("--session") || cmd.contains("--resume") {
                    return None;
                }
                let prog = cmd.split_whitespace().find(|p| !matches!(*p, "exec" | "env"))?;
                let base = std::path::Path::new(prog).file_name()?.to_str()?;
                if !crate::policy::valid_name(base) { return None; }
                agent = Some(base.to_string());
            }
            _ => return None,
        }
    }
    Some(Template { name, agent: agent?, body })
}

pub fn local_templates() -> Vec<Template> {
    use std::io::Read;
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| config::home().join(".config"));
    let dir = base.join("herdr-core/templates");
    if dir.is_symlink() { return Vec::new(); }
    let Ok(dir) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<_> = dir.flatten().filter_map(|e| {
        let name = e.file_name().into_string().ok()?;
        if !name.ends_with(".md") || !e.file_type().ok()?.is_file() { return None; }
        let file = crate::context::open_regular(e.path()).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > 65536 { return None; }
        let mut bytes = vec![];
        file.take(65537).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 65536 { return None; }
        template(name, bytes)
    }).collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub const SKILL: &str = include_str!("../skills/herdr-pool/SKILL.md");

/// The skill without its frontmatter: what an agent reads.
pub fn skill_body() -> &'static str {
    SKILL.strip_prefix("---").and_then(|r| r.split_once("\n---\n")).map(|(_, body)| body.trim_start()).unwrap_or(SKILL)
}

/// Every `~/.claude*/skills` folder: one per Claude Code config you use.
pub fn claude_dirs() -> Vec<PathBuf> {
    let home = config::home();
    let Ok(entries) = std::fs::read_dir(&home) else { return Vec::new() };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".claude"))
        .map(|e| e.path().join("skills"))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// `~/.agents/skills`, which Codex and other agents read. Only when it is
/// there already or Codex is set up: the pool doesn't make it for nobody.
fn shared_dir(home: &Path) -> Option<PathBuf> {
    let dir = home.join(".agents/skills");
    (dir.is_dir() || home.join(".codex").is_dir()).then_some(dir)
}

/// Every folder the skill belongs in.
pub fn skill_dirs() -> Vec<PathBuf> {
    claude_dirs().into_iter().chain(shared_dir(&config::home())).collect()
}

pub fn installed_skills() -> Vec<PathBuf> {
    skill_dirs().into_iter().map(|d| d.join("herdr-pool/SKILL.md")).filter(|p| p.is_file()).collect()
}

pub fn skill(argv: &[String]) -> Result<i32> {
    let a = args::parse(argv, &[], &["dir"], false)?;
    match a.rest.first().map(String::as_str) {
        None if !a.flag("help") => {
            println!("{}", skill_body());
            Ok(0)
        }
        Some("install") => {
            let mut dirs: Vec<PathBuf> = a.list("dir").into_iter().map(PathBuf::from).collect();
            if dirs.is_empty() {
                dirs = skill_dirs();
            }
            if dirs.is_empty() {
                dirs.push(config::home().join(".claude/skills"));
            }
            for d in dirs {
                let file = d.join("herdr-pool/SKILL.md");
                std::fs::create_dir_all(file.parent().expect("has a parent"))?;
                std::fs::write(&file, SKILL)?;
                match ui::pretty() {
                    true => println!("{} {}", ui::good(ui::g().ok), crate::onboard::tilde(&file.to_string_lossy())),
                    false => println!("{}", file.display()),
                }
            }
            Ok(0)
        }
        _ => {
            println!(
                "hp skill            print the agent skill (also: hp --skill)\nhp skill install    install it in every ~/.claude*/skills and, for Codex, in\n                    ~/.agents/skills (or --dir D)"
            );
            Ok(if a.flag("help") { 0 } else { 2 })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_doctor_keeps_each_agent_with_its_readiness() {
        let summary = format!("claude 1.2 (signed in) {} gemini 2.3 (unverified)", ui::sep());
        assert_eq!(doctor_lines(&summary, 35), ["claude 1.2 (signed in)", "gemini 2.3 (unverified)"]);
        assert_eq!(doctor_lines(&summary, 80), [summary]);
    }

    #[test]
    fn versions_come_out_of_version_lines() {
        assert_eq!(version_of("git version 2.39.5 (Apple Git-154)"), "2.39.5");
        assert_eq!(version_of("2.1.314 (Claude Code)"), "2.1.314");
        assert_eq!(version_of("codex-cli 0.165.0"), "0.165.0");
        assert_eq!(version_of("?"), "?");
    }

    #[test]
    fn health_reads_tools_and_identity() {
        let h = parse_health("git\tgit version 2.39.5\nclaude\t2.1.314 (Claude Code)\n@identity\t1\n@disk\t120\n");
        assert!(h.has_git());
        assert_eq!(h.agents(), vec![("claude".to_string(), "2.1.314".to_string())]);
        assert!(h.has_identity && h.disk_gb == Some(120));
        let bare = parse_health("@disk\t\n");
        assert!(!bare.has_git() && !bare.has_identity && bare.disk_gb.is_none());
        assert_eq!(parse_health("@os\tLinux\n").os, "Linux");
    }

    /// The health script runs as it is on this machine, macOS or Linux.
    #[test]
    fn health_script_runs_here() {
        let out = std::process::Command::new(crate::windows_peer::LOCAL_SHELL).args(["-c", CHECK, "sh", "git"]).output().unwrap();
        let h = parse_health(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(h.os, if cfg!(target_os = "macos") { "Darwin" } else if cfg!(windows) { "Windows" } else { "Linux" });
        assert!(h.has_git() && h.disk_gb.is_some(), "{}", String::from_utf8_lossy(&out.stdout));
    }

    #[test]
    fn the_shared_skill_folder_needs_an_agent_that_reads_it() {
        let home = std::env::temp_dir().join(format!("herdr-skills-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(shared_dir(&home), None);
        std::fs::create_dir(home.join(".codex")).unwrap();
        assert_eq!(shared_dir(&home), Some(home.join(".agents/skills")));
        std::fs::remove_dir(home.join(".codex")).unwrap();
        std::fs::create_dir_all(home.join(".agents/skills")).unwrap();
        assert_eq!(shared_dir(&home), Some(home.join(".agents/skills")));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_skill_has_frontmatter_and_a_body() {
        assert!(SKILL.starts_with("---\nname: herdr-pool\n"));
        assert!(skill_body().starts_with("# herdr-pool"));
        assert!(SKILL.len() < 6000, "the skill stays small: it costs context in every session that loads it");
    }

    #[test]
    fn only_declarative_host_templates_are_copied() {
        let make = |cmd, body| {
            let text = format!("---\ndescription: Check work\ncommand: {cmd}\n---\n{body}\n");
            template("reviewer.md".into(), text.into_bytes())
        };
        assert_eq!(make("/opt/tools/claude --model opus", "Review the changes").unwrap().agent, "claude");
        assert_eq!(make("codex --model gpt-5", "Check the diff").unwrap().agent, "codex");
        for cmd in ["env A=private claude", "claude --resume session", "claude --profile local",
                    "codex\nsettings: account", "codex; cat data", "codex --key sk-example12345"] {
            assert!(make(cmd, "Review changes").is_none(), "{cmd}");
        }
        for text in ["API_KEY: private", "https://me:opaque@example.org", "Authorization: Bearer abc",
                     "-----BEGIN OPENSSH PRIVATE KEY-----", "ghp_example1234"] {
            assert!(make("codex", text).is_none());
        }
    }
}
