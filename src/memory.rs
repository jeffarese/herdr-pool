//! What an agent learns about a project follows the repository, not the
//! machine or the folder. Claude Code keeps it in
//! `<config>/projects/<key>/memory`, keyed by the repository's path, so an
//! agent in a pool tree (another computer, another path) would start without
//! what your own sessions learned, and what it learned would stay there.
//!
//! Before an agent starts, the pool brings that folder on its host up to date
//! with yours here, and at pull or rm it brings back what the agent wrote.
//! Merges happen only on this computer, one at a time per repository, against
//! the last copy both sides agreed on: a file changed on one side wins; when
//! both changed it, MEMORY.md (the index) keeps the lines of both and another
//! file keeps yours, the other side's copy saved beside it. A file deleted on
//! the host is kept aside here before it goes. Writes on the host only replace
//! what was read, so an agent writing meanwhile wins that round.

use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::hc::{Env, Hc};
use crate::pool::Machine;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// With AGP, the folder of the account it would pick now.
const RUN: &str = concat!(include_str!("readiness/python.sh"), r#"
hp_find_python || exit 127
if [ -n "$2" ]; then
  account=$("$2" pick --json 2>/dev/null </dev/null | "$hp_python" -I -S -c '
import json, sys
name = json.load(sys.stdin)["chosen"]
print(name if isinstance(name, str) and not name.startswith("-") else "")' 2>/dev/null)
  [ -n "$account" ] || { echo '{"error":"account"}'; exit 0; }
  config=$("$2" exec "$account" -- sh -c 'printf %s "${CLAUDE_CONFIG_DIR:-$HOME/.claude}"' 2>/dev/null </dev/null)
  case $config in /*) ;; *) echo '{"error":"account"}'; exit 0 ;; esac
  CLAUDE_CONFIG_DIR=$config
  export CLAUDE_CONFIG_DIR
fi
# Only the script's one line of JSON travels: never a noisy shim's chatter.
out=$("$hp_python" -I -S -c "$1" 2>/dev/null)
case $out in
  *"
"*) out='{"error": "unavailable"}' ;;
  '{"dir": "'*'}'|'{"error": "'*'"}') ;;
  *) out='{"error": "unavailable"}' ;;
esac
printf '%s\n' "$out""#);
const SCRIPT: &str = include_str!("memory.py");
/// Bytes of file content per request to the host.
const BATCH: usize = 3 << 20;
const INDEX: &str = "MEMORY.md";

/// Who starts Claude Code there, and so whose folder it reads.
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub enum Reader {
    Claude,
    /// This AGP executable, asked which account it would use.
    Agp(String),
    /// The folder a sync found there: where a running agent writes.
    At(String),
}

/// What a sync did, for a line on screen.
#[derive(Default, Debug, PartialEq)]
pub struct Report {
    pub sent: usize,
    pub brought: usize,
    pub merged: usize,
    /// Changed on both sides: the other side's copy is saved beside yours.
    pub both: usize,
    /// Looks like it holds a key: stays here.
    pub withheld: usize,
    /// The memory folder there.
    pub dir: String,
}

impl Report {
    pub fn line(&self) -> Option<String> {
        let parts: Vec<String> = [
            (self.sent, "sent"),
            (self.brought, "brought back"),
            (self.merged, "merged"),
            (self.both, "changed on both sides, both kept"),
            (self.withheld, "kept here (looks like a key)"),
        ]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, w)| format!("{n} {w}"))
        .collect();
        (!parts.is_empty()).then(|| format!("project memory: {}", parts.join(", ")))
    }
}

/// Claude Code's name for a project folder: every other character a dash.
pub fn key(path: &str) -> String {
    path.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// Where Claude Code here keeps what it learns about the repository at
/// `dir`: its main work tree (or bare folder), whichever work tree you are in.
pub fn local_dir(dir: &Path) -> Option<PathBuf> {
    let common = PathBuf::from(crate::git::git(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).ok()?);
    let root = match common.file_name()?.to_str()? {
        ".git" => common.parent()?.to_path_buf(),
        _ => common,
    };
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| config::home().join(".claude"));
    let projects = config.join("projects");
    let projects = std::fs::canonicalize(&projects).unwrap_or(projects);
    Some(projects.join(key(root.to_str()?)).join("memory"))
}

/// Whether memory follows a repository (by its config names) at all.
pub fn wanted(cfg: &Config, names: &[String], root: &Path) -> bool {
    cfg.repo(names, root).memory.unwrap_or(cfg.defaults.memory)
}

/// The last copy both sides agreed on, per host.
#[derive(Serialize, Deserialize, Default)]
struct Base {
    dir: String,
    files: BTreeMap<String, String>,
    /// The index as agreed, for merging its lines.
    index: Option<String>,
}

fn folder(local: &Path) -> PathBuf {
    let name = local.to_string_lossy();
    let state = crate::state::path();
    state.parent().unwrap_or(Path::new(".")).join("memory").join(&hex(&sha256(name.as_bytes()))[..16])
}

fn load_base(local: &Path, host: &str) -> Base {
    std::fs::read(folder(local).join(format!("{host}.json"))).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_base(local: &Path, host: &str, base: &Base) -> Result<()> {
    let dir = folder(local);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{host}.json"));
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(base).unwrap_or_default())?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// One sync per repository here at a time: many turns can start at once.
#[cfg(unix)]
struct Lock(#[allow(dead_code)] std::fs::File);

#[cfg(unix)]
fn lock(local: &Path) -> Result<Lock> {
    use std::os::unix::io::AsRawFd;
    let dir = folder(local);
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("lock"))?;
    // SAFETY: the descriptor stays open as long as the file; the lock goes with it.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        fail!("project memory: couldn't take its lock");
    }
    Ok(Lock(file))
}

/// The files of a memory folder here: names below it, dot names left out.
fn read_local(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut todo = vec![(dir.to_path_buf(), String::new(), 0)];
    while let Some((path, rel, depth)) = todo.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else { continue };
        for e in entries.flatten() {
            let Ok(name) = e.file_name().into_string() else { continue };
            if name.starts_with('.') {
                continue;
            }
            let rel = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let Ok(meta) = std::fs::metadata(e.path()) else { continue };
            if meta.is_dir() && depth < 4 {
                todo.push((e.path(), rel, depth + 1));
            } else if meta.is_file() {
                if let Ok(data) = std::fs::read(e.path()) {
                    files.insert(rel, data);
                }
            }
        }
    }
    files
}

fn safe(name: &str) -> bool {
    !name.is_empty() && name.split('/').all(|p| !p.is_empty() && !p.starts_with('.')) && !name.contains(['\\', '\0'])
}

fn write_local(dir: &Path, name: &str, data: &[u8]) -> Result<()> {
    let path = dir.join(name);
    let parent = path.parent().unwrap_or(dir);
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".herdr-memory-{}", std::process::id()));
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Kept aside here, not deleted: an agent there may have been wrong.
fn set_aside(local: &Path, name: &str) -> Result<()> {
    let from = local.join(name);
    let stamp = crate::state::now_ms();
    let to = folder(local).join("removed").join(format!("{stamp}-{}", name.replace('/', "-")));
    std::fs::create_dir_all(to.parent().unwrap_or(Path::new(".")))?;
    std::fs::rename(&from, &to)?;
    Ok(())
}

/// What to do with one file, from its digest here, there and as agreed.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Step {
    Same,
    Gone,
    Pull,
    Push,
    DropHere,
    DropThere,
    /// Changed on both sides.
    Both,
}

fn plan(here: Option<&str>, there: Option<&str>, base: Option<&str>) -> Step {
    match (here, there) {
        (None, None) => Step::Gone,
        (h, t) if h == t => Step::Same,
        (Some(_), None) if base.is_none() => Step::Push,
        (None, Some(_)) if base.is_none() => Step::Pull,
        (h, t) if h == base => match t {
            None => Step::DropHere,
            Some(_) => Step::Pull,
        },
        (h, t) if t == base => match h {
            None => Step::DropThere,
            Some(_) => Step::Push,
        },
        // Deleted on one side and changed on the other: the change stays.
        (None, Some(_)) => Step::Pull,
        (Some(_), None) => Step::Push,
        _ => Step::Both,
    }
}

/// The index's lines from both sides: yours in order, then theirs that are
/// new; a line removed on one side and untouched on the other goes.
fn merge_index(base: Option<&str>, here: &str, there: &str) -> String {
    let lines = |s: &str| s.lines().map(str::to_string).collect::<Vec<_>>();
    let (b, h, t) = (base.map(lines).unwrap_or_default(), lines(here), lines(there));
    let (bs, hs, ts): (BTreeSet<_>, BTreeSet<_>, BTreeSet<_>) = (b.iter().collect(), h.iter().collect(), t.iter().collect());
    let mut out: Vec<&String> = h.iter().filter(|l| !bs.contains(l) || ts.contains(l)).collect();
    let mut seen: BTreeSet<&String> = out.iter().copied().collect();
    for l in &t {
        if !hs.contains(l) && !bs.contains(l) && seen.insert(l) {
            out.push(l);
        }
    }
    let mut text = out.iter().map(|l| l.as_str()).collect::<Vec<_>>().join("\n");
    text.push('\n');
    text
}

/// The name a copy from another computer gets beside yours.
fn beside(name: &str, host: &str, digest: &str) -> String {
    let host: String = host.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    let tag = format!("{host}-{}", &digest[..8.min(digest.len())]);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.contains('/') => format!("{stem}.from-{tag}.{ext}"),
        _ => format!("{name}.from-{tag}"),
    }
}

struct Host<'a> {
    hc: &'a mut Hc,
    m: &'a Machine,
    env: &'a Env,
    reader: Reader,
    key: &'a str,
}

impl Host<'_> {
    fn ask(&mut self, mut request: Value) -> Result<Value> {
        request["root"] = self.m.root().into();
        request["key"] = self.key.into();
        let agp = match &self.reader {
            Reader::Claude => String::new(),
            Reader::Agp(program) => program.clone(),
            Reader::At(dir) => {
                request["dir"] = dir.as_str().into();
                String::new()
            }
        };
        let argv = ["sh".into(), "-c".into(), RUN.into(), "herdr-pool".into(), SCRIPT.into(), agp];
        let input = request.to_string();
        let out = self
            .hc
            .exec(self.m.on.as_deref(), &argv, None, self.env, Some(input.as_bytes()), 120.0)
            .map_err(|_| Error::new(format!("project memory: couldn't reach {}", self.m.name)))?;
        if out.code == Some(127) {
            fail!("project memory: {} needs Python 3", self.m.name);
        }
        let reply: Value = serde_json::from_slice(&out.stdout)
            .ok()
            .filter(|_| out.ok() && !out.truncated)
            .ok_or_else(|| Error::new(format!("project memory: no answer from {}", self.m.name)))?;
        match reply["error"].as_str() {
            None => Ok(reply),
            Some("missing") => fail!("project memory: the repository isn't on {} yet", self.m.name),
            Some("account") => fail!("project memory: AGP has no Claude account ready on {}", self.m.name),
            Some(_) => fail!("project memory: couldn't read it on {}", self.m.name),
        }
    }
}

fn digests(v: &Value) -> BTreeMap<String, String> {
    v.as_object()
        .map(|o| o.iter().filter_map(|(k, h)| Some((k.clone(), h.as_str()?.to_string()))).filter(|(k, _)| safe(k)).collect())
        .unwrap_or_default()
}

fn blobs(v: &Value, into: &mut BTreeMap<String, Vec<u8>>) {
    if let Some(o) = v.as_object() {
        for (k, b) in o {
            if let Some(data) = b.as_str().and_then(|b| B64.decode(b).ok()).filter(|_| safe(k)) {
                into.insert(k.clone(), data);
            }
        }
    }
}

/// Brings the memory of repository `key` on `m` and the folder `local` here
/// to the same files. The report names the folder there.
pub fn sync(hc: &mut Hc, m: &Machine, env: &Env, reader: &Reader, local: &Path, key: &str) -> Result<Report> {
    if crate::windows_peer::known(m.on.as_deref()) {
        fail!("project memory: Windows hosts don't take part yet");
    }
    if !crate::repos::is_key(key) {
        fail!("invalid repository key");
    }
    #[cfg(unix)]
    let _lock = lock(local)?;
    let mut base = load_base(local, &m.id);
    let here_files = read_local(local);
    let here: BTreeMap<String, String> = here_files.iter().map(|(k, v)| (k.clone(), hex(&sha256(v)))).collect();
    let mut host = Host { hc, m, env, reader: reader.clone(), key };
    let first = host.ask(json!({"op": "read", "base": base.files}))?;
    let dir = first["dir"].as_str().unwrap_or_default().to_string();
    if !dir.starts_with('/') {
        fail!("project memory: no folder on {}", m.name);
    }
    // The account is asked once.
    host.reader = Reader::At(dir.clone());
    if base.dir != dir {
        base = Base { dir: dir.clone(), ..Base::default() };
    }
    let there = digests(&first["files"]);
    let mut theirs = BTreeMap::new();
    blobs(&first["data"], &mut theirs);
    let names: BTreeSet<String> = here.keys().chain(there.keys()).cloned().collect();
    let steps: BTreeMap<String, Step> = names
        .iter()
        .map(|n| (n.clone(), plan(here.get(n).map(String::as_str), there.get(n).map(String::as_str), base.files.get(n).map(String::as_str))))
        .collect();
    // Contents still needed from there.
    let mut missing: Vec<String> = steps
        .iter()
        .filter(|(n, s)| matches!(s, Step::Pull | Step::Both) && there.contains_key(*n) && !theirs.contains_key(*n))
        .map(|(n, _)| n.clone())
        .collect();
    while !missing.is_empty() {
        let got = host.ask(json!({"op": "fetch", "names": missing}))?;
        let before = theirs.len();
        blobs(&got["data"], &mut theirs);
        missing = got["more"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
        if theirs.len() == before {
            break;
        }
    }
    let mut report = Report::default();
    let mut agreed: BTreeMap<String, String> = BTreeMap::new();
    let mut send: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut drop: Vec<String> = Vec::new();
    let mut index = base.index.clone();
    for (name, step) in &steps {
        match step {
            Step::Gone => {}
            Step::Same => {
                agreed.insert(name.clone(), here[name].clone());
                if name == INDEX {
                    index = Some(String::from_utf8_lossy(&here_files[name]).into_owned());
                }
            }
            Step::Pull => {
                let Some(data) = theirs.get(name) else { continue };
                write_local(local, name, data)?;
                report.brought += 1;
                agreed.insert(name.clone(), hex(&sha256(data)));
                if name == INDEX {
                    index = Some(String::from_utf8_lossy(data).into_owned());
                }
            }
            Step::Push => {
                let data = &here_files[name];
                if crate::transfer::holds_key(&String::from_utf8_lossy(data)) {
                    report.withheld += 1;
                    continue;
                }
                send.insert(name.clone(), data.clone());
            }
            Step::DropHere => {
                set_aside(local, name)?;
                report.brought += 1;
            }
            Step::DropThere => drop.push(name.clone()),
            Step::Both => {
                let (Some(mine), Some(other)) = (here_files.get(name), theirs.get(name)) else { continue };
                if name == INDEX {
                    let merged = merge_index(base.index.as_deref(), &String::from_utf8_lossy(mine), &String::from_utf8_lossy(other));
                    write_local(local, name, merged.as_bytes())?;
                    send.insert(name.clone(), merged.into_bytes());
                    report.merged += 1;
                } else {
                    let copy = beside(name, &m.name, &there[name]);
                    write_local(local, &copy, other)?;
                    if !there.contains_key(&copy) {
                        send.insert(copy, other.clone());
                    }
                    if crate::transfer::holds_key(&String::from_utf8_lossy(mine)) {
                        report.withheld += 1;
                    } else {
                        send.insert(name.clone(), mine.clone());
                    }
                    report.both += 1;
                }
            }
        }
    }
    let expect: BTreeMap<String, Option<String>> =
        send.keys().chain(drop.iter()).map(|n| (n.clone(), there.get(n).cloned())).collect();
    let mut raced: BTreeSet<String> = BTreeSet::new();
    let mut written: BTreeMap<String, String> = BTreeMap::new();
    let mut pending: Vec<(String, Vec<u8>)> = send.into_iter().rev().collect();
    let mut deletes = drop;
    loop {
        let mut batch: BTreeMap<String, String> = BTreeMap::new();
        let mut size = 0;
        while let Some((name, data)) = pending.pop() {
            if !batch.is_empty() && size + data.len() > BATCH {
                pending.push((name, data));
                break;
            }
            size += data.len();
            written.insert(name.clone(), hex(&sha256(&data)));
            if name == INDEX {
                index = Some(String::from_utf8_lossy(&data).into_owned());
            }
            batch.insert(name, B64.encode(&data));
        }
        let gone = if pending.is_empty() { std::mem::take(&mut deletes) } else { Vec::new() };
        if batch.is_empty() && gone.is_empty() {
            break;
        }
        let expected: BTreeMap<&String, &Option<String>> =
            expect.iter().filter(|(n, _)| batch.contains_key(*n) || gone.contains(n)).collect();
        let reply = host.ask(json!({"op": "write", "write": batch, "delete": gone, "expect": expected}))?;
        raced.extend(reply["raced"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)));
    }
    for (name, digest) in written {
        if raced.contains(&name) {
            continue;
        }
        if there.contains_key(&name) || here.contains_key(&name) {
            report.sent += usize::from(matches!(steps.get(&name), Some(Step::Push)));
        }
        agreed.insert(name, digest);
    }
    for name in &raced {
        // Seen as changed there next time.
        match base.files.get(name) {
            Some(old) => agreed.insert(name.clone(), old.clone()),
            None => agreed.remove(name),
        };
    }
    save_base(local, &m.id, &Base { dir: dir.clone(), files: agreed, index })?;
    report.dir = dir;
    Ok(report)
}

/// What a job needs to bring its memory back later: where it is here, and
/// who reads it there.
#[derive(Serialize, Deserialize)]
pub struct Followed {
    pub local: PathBuf,
    pub key: String,
    pub reader: Reader,
}

fn job_file(job: &str, machine: &str) -> PathBuf {
    let state = crate::state::path();
    let name = format!("{}.json", &hex(&sha256(format!("{machine}\n{job}").as_bytes()))[..24]);
    state.parent().unwrap_or(Path::new(".")).join("memory").join("jobs").join(name)
}

/// Remembers that `job`'s memory follows `local`, so that pull and rm bring
/// it back; then syncs it before the agent starts. Never an error: pull and rm
/// try again.
pub fn start(hc: &mut Hc, m: &Machine, env: &Env, job: &str, local: &Path, key: &str, reader: &Reader) -> Option<String> {
    let mut f = Followed { local: local.to_path_buf(), key: key.to_string(), reader: reader.clone() };
    follow(job, &m.id, &f);
    match sync(hc, m, env, reader, local, key) {
        Ok(report) => {
            // Where this agent will write, whichever account AGP gives it.
            f.reader = Reader::At(report.dir.clone());
            follow(job, &m.id, &f);
            report.line()
        }
        Err(e) => Some(e.msg),
    }
}

fn follow(job: &str, machine: &str, f: &Followed) {
    let path = job_file(job, machine);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, serde_json::to_vec(f).unwrap_or_default());
}

pub fn unfollow(job: &str, machine: &str) {
    let _ = std::fs::remove_file(job_file(job, machine));
}

/// Brings back what `job`'s agent learned, if its memory is followed. Never
/// an error: the work matters more, and the next start or pull tries again.
pub fn collect(hc: &mut Hc, m: &Machine, env: &Env, job: &str) -> Option<String> {
    let f: Followed = std::fs::read(job_file(job, &m.id)).ok().and_then(|b| serde_json::from_slice(&b).ok())?;
    match sync(hc, m, env, &f.reader, &f.local, &f.key) {
        Ok(report) => report.line(),
        Err(e) => Some(e.msg),
    }
}

/// FIPS 180-4 SHA-256: the host names files by it, so this side must too.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01,
        0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc,
        0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147,
        0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08,
        0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
        0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (i, x) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests;
