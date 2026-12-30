//! Capability checks are explicit. Ordinary placement never launches SDK
//! tools. Paths and device identities stay out of public reports.
use crate::args::{self, Args};
use crate::capacity::{self, Capacity};
use crate::config;
use crate::error::{Error, Result};
use crate::hc::{Deadline, Env, Hc};
use crate::pool::{self, Machine, World};
use crate::readiness::{self, Arch, Os, Report};
use crate::{transfer, ui};

use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

mod browser;
mod display;

const HELP: &str = "hp capabilities [--on M,N] [--require FEATURE,...]
                [--tui | --details | --json]

Compare computers in a terminal. Select one with --on for its full inventory.
  --tui        browse with arrows, Enter for details, / to find, r to refresh
               q to quit. Without an interactive terminal, print one table.
  --details    show all tools, versions, device counts and sharing
  --json       emit machine-readable observations

Check the host toolchains and available devices without starting them.
Repeat --require to combine constraints. Use the same options on run and test.
  os=macos|linux|wsl|windows  arch=arm64|x86_64  tool=cargo  jdk=17
  xcode  ios-sdk  ios-runtime  ios-simulator=27.3
  android-sdk=35  android-image  android-accel  android-emulator=35
  android-device=36   a real device that adb is connected to
  android=36          a free real device on any computer, or else an emulator
  gpu=nvidia  cuda  vram-mib=4096
  cores=4  ram-gib=8  free-ram-mib=1024  disk-gib=10
Numeric resources are minimums. SDK, simulator and JDK versions are exact.
Device work needs sharing enabled. Results are observations, not reservations.";

const DEVICE: [&str; 3] = ["ios-simulator", AVD, PHONE];
const PHONE: &str = "android-device";
const AVD: &str = "android-emulator";
/// Either of the two. Placement prefers a phone.
const ANDROID: &str = "android";
const VERSION: [&str; 8] = [
    "jdk",
    "xcode",
    "ios-sdk",
    "ios-runtime",
    "ios-simulator",
    "android-sdk",
    "android-image",
    "android-device",
];
const METRIC: [&str; 5] = ["cores", "ram-gib", "free-ram-mib", "disk-gib", "vram-mib"];
const SCAN: &str = include_str!("capabilities/inspect.py");

fn word(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
        && !transfer::sensitive(s)
}

fn version(s: &str) -> bool {
    s.len() <= 24
        && s.split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn valid(name: &str, value: &str) -> bool {
    match name {
        "os" => matches!(value, "macos" | "linux" | "wsl" | "windows"),
        "arch" => matches!(value, "arm64" | "x86_64"),
        "tool" => word(value),
        "gpu" => value == "nvidia",
        "cuda" | "android-accel" => value == "yes",
        "android-emulator" => version(value),
        name if VERSION.contains(&name) => version(value),
        _ => false,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Requirements(BTreeSet<String>);

impl Requirements {
    pub fn from_args(a: &Args) -> Result<Self> {
        Self::parse(a.values("require").flat_map(|group| group.split(',')))
    }

    fn parse<'a>(items: impl Iterator<Item = &'a str>) -> Result<Self> {
        let mut result = BTreeSet::new();
        let mut unique = BTreeSet::new();
        for item in items.map(str::trim) {
            let (name, value) = item
                .split_once('=')
                .map_or((item, None), |(n, v)| (n, Some(v)));
            let ok = match value {
                None => {
                    VERSION.contains(&name)
                        || matches!(name, "android-accel" | "cuda" | "gpu" | ANDROID | AVD)
                }
                Some(v) if name == ANDROID => version(v),
                Some(v) if METRIC.contains(&name) => v.parse::<u32>().is_ok_and(|n| n > 0),
                Some(v) => valid(name, v),
            };
            if !ok || (name != "tool" && !unique.insert(name)) || result.len() >= 32 {
                return Err(Error::usage(
                    "invalid or duplicate --require. See hp capabilities --help",
                ));
            }
            result.insert(item.to_owned());
        }
        let result = Self(result);
        if result.either_android() && (result.has(PHONE) || result.has(AVD)) {
            return Err(Error::usage(
                "--require android already means a real device or an emulator. Leave out android-device and android-emulator, or ask only for those",
            ));
        }
        Ok(result)
    }

    /// A connected phone, with this API level if one is given.
    #[cfg(unix)]
    pub fn phone(api: Option<&str>) -> Result<Self> {
        Self::parse(std::iter::once(api.map_or(PHONE.into(), |v| format!("{PHONE}={v}")).as_str()))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn device(&self) -> bool {
        !self.families().is_empty()
    }

    /// A phone or an emulator will do.
    pub fn either_android(&self) -> bool {
        self.has(ANDROID)
    }

    /// A phone may be reserved, so other computers' claims on it count.
    pub fn may_use_phone(&self) -> bool {
        self.has(PHONE) || self.either_android()
    }

    /// One device is reserved per family: the kinds that satisfy it, best
    /// first, and the version they must have.
    fn families(&self) -> Vec<(Vec<&'static str>, Option<&str>)> {
        let mut all: Vec<_> = DEVICE
            .into_iter()
            .filter(|name| self.has(name))
            .map(|name| (vec![name], self.expected(name)))
            .collect();
        if self.either_android() {
            all.push((vec![PHONE, AVD], self.expected(ANDROID)));
        }
        all
    }

    // The launcher may live in the SDK we are about to select. Include it
    // in the effective PATH probe and the final pre-dispatch recheck.
    pub fn include_sdk_command(&mut self, exe: &str) {
        let sdk = match exe {
            "java" | "javac" | "jar" | "javadoc" | "jlink" | "keytool" => {
                self.has("jdk") || self.has("android-sdk")
            }
            "adb" | "emulator" | "fastboot" => self.0.iter().any(|s| s.starts_with(ANDROID)),
            _ => false,
        };
        if sdk {
            self.0.insert(format!("tool={exe}"));
        }
    }

    pub fn checks_tool(&self, exe: &str) -> bool {
        self.0.contains(&format!("tool={exe}"))
    }

    fn has(&self, name: &str) -> bool {
        self.0.iter().any(|s| s.split('=').next() == Some(name))
    }

    fn expected(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .filter_map(|s| s.split_once('='))
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Device {
    idle: bool,
    kind: String,
    version: String,
    id: String,
    key: String,
}

impl Device {
    fn serves(&self, kinds: &[&str], version: Option<&str>) -> bool {
        self.idle && kinds.contains(&self.kind.as_str()) && version.is_none_or(|v| self.version == v)
    }
}

/// A phone reserved through one computer is taken on all of them.
pub(crate) fn share_phones<'a>(hosts: impl Iterator<Item = (&'a Inventory, &'a mut Capacity)>, held: &BTreeSet<String>) {
    let mut hosts: Vec<_> = hosts.collect();
    let phones: Vec<String> =
        hosts.iter().flat_map(|(inv, _)| inv.phones()).filter(|key| held.contains(*key)).cloned().collect();
    for (_, cap) in &mut hosts {
        cap.devices.extend(phones.iter().cloned());
    }
}

#[derive(Clone, Default, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Inventory {
    features: BTreeMap<String, BTreeSet<String>>,
    metrics: BTreeMap<String, u64>,
    devices: Vec<Device>,
    env: Env,
    unknown: BTreeSet<String>,
}

impl Inventory {
    fn validate(&self) -> bool {
        self.features
            .iter()
            .all(|(k, values)| !values.is_empty() && values.iter().all(|v| valid(k, v)))
            && self.metrics.keys().all(|k| METRIC.contains(&k.as_str()))
            && self.unknown.iter().all(|k| {
                VERSION.contains(&k.as_str())
                    || matches!(
                        k.as_str(),
                        "android-accel" | "android-emulator" | "gpu" | "vram-mib" | "cuda"
                    )
            })
            && self.env.iter().all(|(k, v)| {
                matches!(k.as_str(), "ANDROID_HOME" | "DEVELOPER_DIR" | "JAVA_HOME")
                    && transfer::valid_path(v)
                    && !v.contains(':')
                    && !v.split('/').any(|p| p == "..")
            })
            && self.devices.len() <= 128
            && self.devices.iter().all(|d| {
                DEVICE.contains(&d.kind.as_str())
                    && version(&d.version)
                    && d.key.len() == 64
                    && d.key.bytes().all(|b| b.is_ascii_hexdigit())
                    && !d.id.is_empty()
                    && d.id.len() <= 90
                    && d.id.as_bytes()[0].is_ascii_alphanumeric()
                    && d.id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
            })
    }

    pub(crate) fn host(&mut self, r: &Report) {
        for key in ["cores", "ram-gib", "free-ram-mib"] {
            self.metrics.remove(key);
        }
        self.features.remove("os");
        self.features.remove("arch");
        for (k, v) in [
            (
                "os",
                match r.os {
                    Os::MacOs => "macos",
                    Os::Wsl => "wsl",
                    Os::Windows => "windows",
                    Os::Linux => "linux",
                    Os::Unknown => "",
                },
            ),
            (
                "arch",
                match r.arch {
                    Arch::X86_64 => "x86_64",
                    Arch::Arm64 => "arm64",
                    Arch::Unknown => "",
                },
            ),
        ] {
            if !v.is_empty() {
                self.features.insert(k.into(), [v.into()].into());
            }
        }
        if let Some(load) = r.fresh_load() {
            self.metrics.insert("cores".into(), u64::from(load.ncpu));
            if load.mem_gb > 0.0 {
                self.metrics.insert("ram-gib".into(), load.mem_gb as u64);
                self.metrics.insert(
                    "free-ram-mib".into(),
                    (load.mem_gb * 1024.0 * f64::from(load.mem_free) / 100.0) as u64,
                );
            }
        }
    }

    fn evaluate(&self, req: &Requirements) -> std::result::Result<(), (&'static str, String)> {
        for item in &req.0 {
            let (key, value) = item
                .split_once('=')
                .map_or((item.as_str(), None), |(k, v)| (k, Some(v)));
            if key == ANDROID {
                // One usable kind is enough, whatever happened to the other.
                if self.devices.iter().any(|d| d.serves(&[PHONE, AVD], value)) {
                    continue;
                }
                return Err(match [PHONE, AVD].iter().find(|kind| self.unknown.contains(**kind)) {
                    Some(kind) => ("unknown", format!("unknown capability {kind}")),
                    None => ("missing", format!("missing capability {item}")),
                });
            }
            if self.unknown.contains(key) {
                return Err(("unknown", format!("unknown capability {key}")));
            }
            if METRIC.contains(&key) {
                let have = self
                    .metrics
                    .get(key)
                    .ok_or_else(|| ("unknown", format!("unknown resource {key}")))?;
                if *have < value.unwrap_or_default().parse::<u64>().unwrap_or(u64::MAX) {
                    return Err((
                        "insufficient",
                        format!("requires {item} (available {have})"),
                    ));
                }
            } else if !self
                .features
                .get(key)
                .is_some_and(|vs| value.is_none_or(|v| vs.contains(v)))
            {
                return Err(("missing", format!("missing capability {item}")));
            }
        }
        if req.device() && self.choices(req).iter().any(Vec::is_empty) {
            return Err((
                "missing",
                "no available device matches the requested version".into(),
            ));
        }
        Ok(())
    }

    pub fn check(&self, req: &Requirements) -> Result<()> {
        self.evaluate(req).map_err(|(_, msg)| Error::new(msg))
    }

    fn matching(&self, kinds: &[&str], version: Option<&str>) -> Vec<String> {
        kinds
            .iter()
            .flat_map(|kind| self.devices.iter().filter(move |d| d.serves(&[kind], version)))
            .map(|d| d.key.clone())
            .collect()
    }

    pub fn choices(&self, req: &Requirements) -> Vec<Vec<String>> {
        req.families()
            .iter()
            .map(|(kinds, version)| self.matching(kinds, *version))
            .collect()
    }

    /// The choices for everything but the family placement plans itself,
    /// the one a phone can serve.
    pub fn other_choices(&self, req: &Requirements) -> Vec<Vec<String>> {
        req.families()
            .iter()
            .filter(|(kinds, _)| !kinds.contains(&PHONE))
            .map(|(kinds, version)| self.matching(kinds, *version))
            .collect()
    }

    /// Matching phones, and the emulators that could stand in for one.
    pub fn androids(&self, req: &Requirements) -> (Vec<String>, Vec<String>) {
        let families = req.families();
        let Some((kinds, version)) = families.iter().find(|(kinds, _)| kinds.contains(&PHONE)) else {
            return Default::default();
        };
        let emulators = if kinds.contains(&AVD) { self.matching(&[AVD], *version) } else { vec![] };
        (self.matching(&[PHONE], *version), emulators)
    }

    /// Phone keys come from the hardware serial, so they are the same on
    /// every computer. Other keys only mean something on their own host.
    pub fn phones(&self) -> impl Iterator<Item = &String> {
        self.devices.iter().filter(|d| d.kind == PHONE).map(|d| &d.key)
    }

    /// What a job gets with `--require android` when it's this phone.
    #[cfg(unix)]
    pub fn phone_env(&self, key: &str) -> Option<Env> {
        let phone = self.devices.iter().find(|d| d.kind == PHONE && d.key == key)?;
        let vars = [
            ("ANDROID_SERIAL", &phone.id),
            ("HERDR_POOL_ANDROID_SERIAL", &phone.id),
            ("HERDR_POOL_ANDROID_TARGET", &phone.kind),
            ("HERDR_POOL_ANDROID_API", &phone.version),
        ];
        Some(vars.map(|(k, v)| (k.into(), v.clone())).into())
    }

    pub fn busy(&self, req: &Requirements, cap: &Capacity) -> bool {
        self.choices(req)
            .iter()
            .any(|keys| keys.iter().all(|key| cap.devices.contains(key)))
    }

    pub fn assessment(&self, req: &Requirements, capacity: Option<&Capacity>) -> &'static str {
        match self.evaluate(req) {
            Err((code, _)) => code,
            Ok(()) if capacity.is_some_and(|c| self.busy(req, c)) => "reserved",
            Ok(()) => "ready",
        }
    }

    fn public(&self, cap: Option<&Capacity>) -> Value {
        let mut available = BTreeMap::new();
        let mut free = BTreeMap::new();
        for device in self.devices.iter().filter(|d| d.idle) {
            *available.entry(&device.kind).or_insert(0_u32) += 1;
            if let Some(c) = cap.filter(|c| c.policy.is_some()) {
                let count = free.entry(&device.kind).or_insert(0_u32);
                *count += u32::from(!c.devices.contains(&device.key));
            }
        }
        json!({"features":self.features,"resources":self.metrics,"available_devices":available,
            "unreserved_devices":cap.and_then(|c|c.policy.as_ref()).map(|_|free),"unknown":self.unknown})
    }
}

pub(crate) fn deadline(until: Option<Instant>) -> Deadline {
    let end = Instant::now() + Duration::from_secs(8);
    Deadline::new(until.unwrap_or(end).min(end))
}

/// Use the same login path as the launch. All output other than one
/// bounded, schema-checked JSON document is a failed observation.
pub(crate) fn inspect(
    m: &Machine,
    req: &Requirements,
    report: &Report,
    limit: &Deadline,
) -> Result<Inventory> {
    if report.core_id != m.id || report.failure.is_some() || !m.reachable() {
        fail!("host readiness unavailable");
    }
    let mut inv = Inventory::default();
    let simple = !req.is_empty()
        && req.0.iter().all(|s| {
            matches!(
                s.split('=').next(),
                Some("os" | "arch" | "cores" | "ram-gib" | "free-ram-mib")
            )
        });
    if !simple {
        let mut hc =
            Hc::connect_until(limit).map_err(|_| Error::new("capability probe unavailable"))?;
        let path = pool::env_for(&mut hc, m);
        let script=concat!(include_str!("readiness/python.sh"),"\nexec 2>/dev/null\nhp_find_python || exit 1\nexec \"$hp_python\" -I -S -c \"$1\" \"$2\" \"$3\" </dev/null");
        let requested = json!(req.0).to_string();
        // Read here, so that no way of placing or rechecking work can miss it.
        let ignored = json!(config::load()?.defaults.ignore_phones).to_string();
        let reply = hc
            .sh(
                m.on.as_deref(),
                script,
                &[SCAN, &requested, &ignored],
                &path,
                limit.remaining().as_secs_f64(),
            )
            .map_err(|_| Error::new("capability probe unavailable"))?;
        if !reply.ok() || reply.truncated || reply.stdout.len() > 65536 {
            fail!("capability probe failed (requires Python 3 on the login PATH)");
        }
        inv = serde_json::from_slice(&reply.stdout)
            .map_err(|_| Error::new("invalid capability report"))?;
        if !inv.validate() {
            fail!("invalid capability report");
        }
    }
    inv.host(report);
    Ok(inv)
}

pub(crate) fn command(argv: &[String]) -> Result<i32> {
    let modes = ["json", "details", "tui"];
    let args = args::parse(argv, &modes, &["on", "require"], false)?;
    if args.flag("help") {
        println!("{HELP}");
        return Ok(0);
    }
    if !args.rest.is_empty() || modes.iter().filter(|m| args.flag(m)).count() > 1 {
        return Err(Error::usage(HELP));
    }
    let req = Requirements::from_args(&args)?;
    let pretty = ui::pretty() && !args.flag("json");
    if args.flag("tui") && pretty && ui::can_ask() {
        return browser::run(&args, &req);
    }
    let details = args.flag("details");
    let spinner = pretty.then(|| ui::spin("Checking computers and toolchains"));
    let rows = scan(&args, &req, &deadline(None))?;
    if let Some(spinner) = spinner {
        spinner.clear();
    }
    if args.flag("json") {
        println!("{}", json!({"machines":rows}));
    } else if pretty || details || args.flag("tui") {
        let details = details || (rows.len() == 1 && args.value("on").is_some());
        let report = display::snapshot(&rows, &req, ui::columns() - 1, details);
        println!("{}", if pretty { report } else { ui::strip(&report) });
    } else {
        for row in &rows {
            println!("{}", plain(row, &req));
        }
    }
    Ok(exit_code(&rows, &req))
}

fn exit_code(rows: &[Value], req: &Requirements) -> i32 {
    i32::from(!req.is_empty() && !rows.iter().any(|r| r["matches"] == true))
}

// Preserve the original line protocol for callers that capture stdout.
fn plain(row: &Value, req: &Requirements) -> String {
    let reason = row["reason"]
        .as_str()
        .or_else(|| row["compute"]["reason"].as_str())
        .unwrap_or(if req.device() && row["sharing"] != true {
            "device work needs sharing"
        } else {
            "ready"
        });
    let summary = ["features", "resources"]
        .into_iter()
        .filter_map(|key| row[key].as_object())
        .flatten()
        .map(|(key, value)| {
            let text = match value.as_array() {
                Some(items) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(","),
                None => value.to_string(),
            };
            format!("{key}={text}")
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{}  {reason}  {summary}",
        row["name"].as_str().unwrap_or_default()
    )
}

fn scan(args: &Args, req: &Requirements, limit: &Deadline) -> Result<Vec<Value>> {
    let cfg = config::load()?;
    let world = World::discover(&mut Hc::connect_until(limit)?, &cfg)?;
    let machines = crate::fleet::wanted(&world, args)?;
    let mut reports = BTreeMap::new();
    readiness::Cache::default().probe(&machines, &Default::default(), limit, |m, r| {
        reports.insert(m.name.clone(), r);
    });
    let mut rows = vec![];
    let world = &world;
    let mut held = BTreeSet::new();
    for group in machines.chunks(8) {
        let mut results = std::thread::scope(|scope| {
            let handles: Vec<_> = group
                .iter()
                .map(|&m| {
                    let r = reports.get(&m.name);
                    (
                        m,
                        scope.spawn(move || {
                            let inspected = r
                                .ok_or_else(|| Error::new("no readiness report"))
                                .and_then(|r| inspect(m, req, r, limit));
                            // Read-only. Reconciliation belongs to the scheduler.
                            let cap = m
                                .reachable()
                                .then(|| {
                                    let snap = crate::sharing::snapshot(
                                        &mut Hc::connect_until(limit).ok()?,
                                        m,
                                    )
                                    .ok()?;
                                    capacity::inspect(world, m, &snap).ok()
                                })
                                .flatten();
                            (inspected, cap)
                        }),
                    )
                })
                .collect();
            handles
                .into_iter()
                .map(|(m, h)| {
                    let result = h
                        .join()
                        .unwrap_or_else(|_| (Err("probe failed".into()), None));
                    (m, result)
                })
                .collect::<Vec<_>>()
        });
        held.extend(results.iter().filter_map(|(_, (_, cap))| cap.as_ref()).flat_map(|c| c.devices.iter().cloned()));
        share_phones(
            results.iter_mut().filter_map(|(_, (inv, cap))| Some((inv.as_ref().ok()?, cap.as_mut()?))),
            &held,
        );
        // Even a quick host may have waited for a slow peer. Refresh the
        // batch in parallel once, without rerunning the SDK probes.
        if limit.cancelled() {
            return Err(Error::cancelled());
        }
        if group
            .iter()
            .filter_map(|m| reports.get(&m.name))
            .any(Report::refresh_after_discovery)
        {
            readiness::Cache::default().probe(
                group,
                &Default::default(),
                &limit.renewed(readiness::BUDGET),
                |m, r| {
                    reports.insert(m.name.clone(), r);
                },
            );
        }
        for (m, (mut inspected, cap)) in results {
            let r = reports.get(&m.name);
            if let (Ok(inv), Some(report)) = (&mut inspected, r) {
                inv.host(report);
            }
            let reason = match &inspected {
                Ok(i) => i.check(req).err().map(|e| e.msg),
                Err(e) => Some(e.msg.clone()),
            };
            let mut row = inspected
                .as_ref()
                .map(|inv| inv.public(cap.as_ref()))
                .unwrap_or_else(|_| json!({}));
            row["name"] = json!(m.name);
            row["state"] = json!(m.state);
            row["disabled"] = json!(m.conf.disabled);
            row["matches"] = json!(reason.is_none());
            row["reason"] = json!(reason);
            row["assessment"] = json!(inspected
                .as_ref()
                .map_or("unknown", |inv| inv.assessment(req, cap.as_ref())));
            row["sharing"] = json!(cap.as_ref().map(|c| c.policy.is_some()));
            row["compute"] = match (&cap, r) {
                (Some(c), Some(report)) if c.policy.is_some() => {
                    let caller = crate::policy::Limits::for_caller(&cfg.defaults, &m.conf);
                    let request = capacity::Request {
                        work: crate::policy::Work::Compute,
                        report,
                        caller,
                        needs: &[],
                        pinned: args.value("on").is_some(),
                    };
                    let blocked = c
                        .score(m, request)
                        .err()
                        .map(|e| e.msg)
                        .or_else(|| {
                            (row["assessment"] == "reserved")
                                .then(|| "matching devices reserved".into())
                        })
                        .or_else(|| reason.clone());
                    json!({"ready":blocked.is_none(),"reason":blocked,"jobs":c.jobs.used(),"agents":c.agents.used()})
                }
                _ => Value::Null,
            };
            row["age_ms"] = json!(r.map(|r| r.observed_at.elapsed().as_millis()));
            rows.push(row);
        }
    }
    Ok(rows)
}

/// A launch inherits only paths discovered on its own host and the
/// devices reserved in that host's capacity document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Binding {
    request: Requirements,
    tools: Env,
    devices: Env,
}

impl Inventory {
    pub fn bind(&self, req: &Requirements, keys: &BTreeSet<String>) -> Result<Binding> {
        self.check(req)?;
        let mut tools = self.env.clone();
        if let Some(root) = tools.get("ANDROID_HOME").cloned() {
            tools.insert("ANDROID_SDK_ROOT".into(), root);
        }
        let mut devices = Env::new();
        let mut target = None;
        for (kinds, version) in req.families() {
            let item = self
                .devices
                .iter()
                .find(|d| keys.contains(&d.key) && d.serves(&kinds, version))
                .ok_or("reserved device no longer available")?;
            let key = match item.kind.as_str() {
                "ios-simulator" => "HERDR_POOL_IOS_UDID",
                PHONE => "HERDR_POOL_ANDROID_SERIAL",
                _ => "HERDR_POOL_ANDROID_AVD",
            };
            devices.insert(key.into(), item.id.clone());
            if kinds.len() > 1 {
                target = Some(item);
            }
        }
        if keys.len() != devices.len() {
            fail!("reserved device mismatch");
        }
        // The job asked for either kind. Tell it which one it got.
        if let Some(item) = target {
            devices.insert("HERDR_POOL_ANDROID_TARGET".into(), item.kind.clone());
            devices.insert("HERDR_POOL_ANDROID_API".into(), item.version.clone());
        }
        // adb and Gradle then use this device and no other.
        if let Some(serial) = devices.get("HERDR_POOL_ANDROID_SERIAL").cloned() {
            devices.insert("ANDROID_SERIAL".into(), serial);
        }
        if !tools.is_empty() {
            let mut identity = Vec::new();
            for k in ["xcode", "ios-sdk", "jdk", "android-sdk"] {
                if let Some(v) = self.features.get(k) {
                    let versions = req
                        .expected(k)
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.iter().cloned().collect::<Vec<_>>().join(","));
                    identity.push(format!("{k}={versions}"));
                }
            }
            tools.insert("HERDR_POOL_TOOLCHAIN".into(), identity.join("/"));
        }
        Ok(Binding {
            request: req.clone(),
            tools,
            devices,
        })
    }
}

impl Binding {
    fn paths(&self) -> Vec<String> {
        let mut paths = Vec::new();
        if let Some(root) = self.tools.get("JAVA_HOME") {
            paths.push(format!("{root}/bin"));
        }
        if let Some(root) = self.tools.get("ANDROID_HOME") {
            paths.push(format!("{root}/platform-tools"));
            paths.push(format!("{root}/emulator"));
        }
        paths
    }

    /// The existing setup marker hashes the command, so the selected SDK
    /// and JVM are part of the warm-cache identity as well as the install.
    pub fn setup(&self, command: &str) -> String {
        if self.tools.is_empty() {
            return command.into();
        }
        let mut exports = String::new();
        for (key, value) in &self.tools {
            exports.push_str(&format!("export {key}={}\n", crate::out::quote(value)));
        }
        let paths = self.paths();
        if !paths.is_empty() {
            exports.push_str(&format!(
                "export PATH={}:\"$PATH\"\n",
                crate::out::quote(&paths.join(":"))
            ));
        }
        exports.push_str(command);
        exports
    }

    pub fn verify(
        &self,
        m: &Machine,
        held: &BTreeSet<String>,
        continuing: bool,
        env: &Env,
        params: &mut Value,
    ) -> Result<()> {
        let limit = deadline(None);
        let read_load = || {
            readiness::fresh(
                &mut Hc::connect_until(&limit)?,
                m,
                &Default::default(),
                env,
                &limit,
            )
            .map_err(|_| Error::new("could not recheck capabilities"))
        };
        let fresh = read_load()?;
        let mut inventory = inspect(m, &self.request, &fresh, &limit)?;
        if fresh.refresh_after_discovery() {
            inventory.host(&read_load()?);
        }
        if continuing {
            // A previous shard may have booted its device. Never admit a
            // busy device on the first step, or substitute another device.
            for device in inventory
                .devices
                .iter_mut()
                .filter(|d| held.contains(&d.key))
            {
                device.idle = true;
                inventory
                    .features
                    .entry(device.kind.clone())
                    .or_default()
                    .insert(device.version.clone());
            }
        }
        let now = inventory.bind(&self.request, held)?;
        if now != *self {
            fail!("the selected SDK or device changed before launch");
        }
        self.export(params)
    }

    fn export(&self, params: &mut Value) -> Result<()> {
        let env = params["env"]
            .as_object_mut()
            .ok_or("missing launch environment")?;
        for (key, value) in self.tools.iter().chain(&self.devices) {
            env.insert(key.clone(), value.clone().into());
        }
        let mut paths = self.paths();
        if !paths.is_empty() {
            let existing = env
                .get("PATH")
                .and_then(Value::as_str)
                .ok_or("missing login PATH")?;
            paths.push(existing.into());
            let path = paths.join(":");
            if !transfer::valid_path(&path) {
                fail!("invalid toolchain path");
            }
            env.insert("PATH".into(), path.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
