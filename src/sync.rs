//! The far side of a job: a bare mirror of the repository per machine, work
//! trees leased from it, dependencies installed once per tree, and the work
//! packed up to come back. Everything runs as small sh scripts through hc, so
//! a machine needs only git and hc.
//!
//! Trees stay after a job ("warm"): the next job there checks out its own
//! snapshot but keeps ignored files (node_modules, target/), and setup only
//! runs again when the lockfile changed.
//!
//! Leases live in an hc document on each machine (`doc.set` is compare and
//! swap), so two runs at once never get the same tree and nothing extra has
//! to run anywhere.

use crate::error::{Error, Result};
use crate::git::Repo;
use crate::hc::{Env, Hc};
use crate::pool::reservation::{self, Slot};
use crate::pool::{self, Machine, BASE, JOB, KIND, RUN};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod cleanup;
mod collector;
use cleanup::{guarded, Target};
pub use collector::Collector;

pub const DOC: &str = "herdr-pool";

/// Raw bytes per call: hc takes up to 8 MB in one exec's input or output.
const CHUNK_MB: usize = 6;

#[derive(Serialize, Deserialize, Default)]
pub struct Doc {
    /// Repo key -> tree slot -> who holds it (None: free, still warm).
    #[serde(default)]
    pub trees: BTreeMap<String, BTreeMap<String, Option<Lease>>>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub job: String,
    /// agent, cmd, exec (foreground cmd), shard or cleanup.
    pub kind: String,
    /// Its terminal on that machine (`t7`), once started.
    pub terminal: Option<String>,
    pub base: String,
    pub since: u64,
    /// The core that started it.
    pub by: String,
    /// Unique per launch, even for identical snapshots on one core.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<String>,
    /// Only foreground commands have a caller collecting a result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collector: Option<Collector>,
    /// The result last brought back, if any.
    #[serde(default)]
    pub pulled: Option<String>,
}

impl Lease {
    /// Keep foreground leases distinct even if an older writer strips
    /// the collector field. The terminal always counts as a normal job.
    pub fn terminal_kind(&self) -> &str {
        if self.kind == "exec" { pool::Kind::Job.label() } else { &self.kind }
    }

    /// Only the originating core can prove a foreground caller has gone.
    pub fn collection_hold(&self, here: &str) -> Option<String> {
        const CALLER: &str = "The caller may still be collecting the result.\nUse Ctrl-C where you started exec, or run cleanup there after it exits.";
        const MISSING: &str = "Cannot verify ownership.\nCheck herdr-pool ls --all on the computer that started exec.\nIf the checkout is intact, use diff and cat to recover files there.";
        if self.kind != "exec" && self.collector.is_none() {
            return None;
        }
        let (Some(lock), Some(id)) = (&self.collector, &self.claim) else { return Some(MISSING.into()) };
        if here.is_empty() || self.by != here {
            return Some(CALLER.into());
        }
        match lock.abandoned(id) {
            Some(true) => None,
            Some(false) => Some(CALLER.into()),
            None => Some(format!(
                "Cannot verify ownership at {:?}.\nRetry here with the original state folder. Check HERDR_POOL_STATE and XDG_STATE_HOME.\nIf the checkout is intact, use diff and cat to recover files.",
                Collector::path()
            )),
        }
    }

    /// Old clients drop fields they don't understand when writing an
    /// unrelated lease. This comparison permits read-only advice only.
    pub fn missing_proof_from(&self, owner: &Self) -> bool {
        if self.kind != "exec" || self.collector.is_some() {
            return false;
        }
        let mut expected = owner.clone();
        expected.collector = None;
        if self.claim.is_none() {
            expected.claim = None;
        }
        *self == expected
    }

    pub fn owned_by(&self, owner: &Self) -> bool {
        owner.claim.is_some() && self.same_owner(owner) && (self.terminal.is_none() || self.terminal == owner.terminal)
    }

    /// A terminal address can be reused and two machines may have the
    /// same job name. New launches carry the lease's unique claim label.
    pub fn matches(&self, t: &serde_json::Value) -> bool {
        let Some(job) = pool::label(t, JOB) else { return false };
        let name_matches = if self.kind == "shard" {
            pool::label(t, RUN) == Some(job) && pool::belongs(t, &self.job)
        } else {
            self.job == job
        };
        name_matches
            && pool::label(t, reservation::LABEL) == self.claim.as_deref()
            && pool::label(t, BASE) == Some(&self.base)
            && pool::label(t, KIND) == Some(self.terminal_kind())
            && (self.kind != "exec" || self.collector.is_some())
    }

    fn same_owner(&self, expected: &Self) -> bool {
        self.job == expected.job && self.kind == expected.kind && self.claim == expected.claim
            && self.by == expected.by && self.base == expected.base && self.collector == expected.collector
            && (self.claim.is_some() || self.since == expected.since)
    }
}

impl Doc {
    pub fn check_name(&self, name: &str, m: &Machine) -> Result<()> {
        if self.trees.values().flat_map(|slots| slots.values()).flatten().any(|l| l.job.trim_start_matches('-') == name) {
            fail!("{name} already holds a tree on {}. Choose a different --name", m.name);
        }
        Ok(())
    }

    /// Who holds `slot` of `key`, if anyone.
    pub fn held(&self, key: &str, slot: u32) -> Option<&Lease> {
        self.trees.get(key)?.get(&slot.to_string())?.as_ref()
    }
}

/// What `rm` and `gc` put on a tree while they clean it up, so nobody else
/// cleans it too or checks out into it meanwhile. Job names start with a
/// letter or digit, so this one is never a job's.
pub fn cleaner(of: &Lease, by: &str) -> Lease {
    Lease {
        job: format!("-{}", of.job),
        kind: "cleanup".into(),
        collector: None,
        terminal: None,
        since: crate::state::now_ms(),
        by: by.into(),
        ..of.clone()
    }
}

pub fn leases(hc: &mut Hc, m: &Machine) -> Result<(Doc, u64)> {
    let (value, version) = hc.doc_get(m.on.as_deref(), DOC)?;
    let doc = match value.is_null() {
        true => Doc::default(),
        false => serde_json::from_value(value).map_err(|e| Error::new(format!("{}: bad lease document: {e}", m.name)))?,
    };
    Ok((doc, version))
}

/// Changes the lease document, retrying when someone else changed it first.
fn edit<T>(hc: &mut Hc, m: &Machine, mut change: impl FnMut(&mut Doc) -> Result<T>) -> Result<T> {
    for _ in 0..30 {
        let (mut doc, version) = leases(hc, m)?;
        let before = serde_json::to_value(&doc).expect("lease document serializes");
        let out = change(&mut doc)?;
        let value = serde_json::to_value(&doc).expect("lease document serializes");
        if value == before {
            return Ok(out);
        }
        match hc.doc_set(m.on.as_deref(), DOC, &value, version) {
            Ok(_) => return Ok(out),
            Err(e) if e.kind == "conflict" => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::new(format!("{}: the lease document keeps changing; try again", m.name)))
}

/// The lease document's mark on a repository whose copy is being deleted
/// there (`repos rm`): `take` hands out none of its trees meanwhile. Not a
/// number, so nothing counts it as a tree.
pub const CLOSED: &str = "closed";
// Not a valid repository key. The final sweep of repositories shares the
// same CAS as checkout so a new job can't appear between survey and sweep.
const ALL_COPIES: &str = ".sweep";

/// The mark of a `repos rm` that died stops counting after this.
const CLOSED_FOR_MS: u64 = 10 * 60 * 1000;

fn closed(slots: &BTreeMap<String, Option<Lease>>) -> Option<&Lease> {
    slots.get(CLOSED)?.as_ref().filter(|l| crate::state::now_ms().saturating_sub(l.since) < CLOSED_FOR_MS)
}

/// A fresh line for small post-launch edits and cleanup. Interrupting a
/// previous request must not break cleanup or leave it waiting forever.
pub fn bounded<T>(edit: impl FnOnce(&mut Hc) -> Result<T>) -> Result<T> {
    Hc::probe(std::time::Duration::from_secs(2), edit).ok_or("tree lease cleanup timed out")?
}

/// Reserve both the name and a warm tree before any mirror work. Remember
/// which version an interrupted write could have changed, even when we
/// never received its acknowledgement.
pub fn take(claim: &Slot, m: &Machine, key: &str, lease: &Lease) -> Result<u32> {
    let mut attempted = None;
    let on = m.on.as_deref();
    let result = claim.metadata(|hc| {
        for _ in 0..30 {
            let (mut doc, version) = leases(hc, m)?;
            doc.check_name(&lease.job, m)?;
            if doc.trees.get(ALL_COPIES).and_then(closed).is_some() {
                fail!("{}: repos rm is clearing temporary files. Try again in a moment", m.name);
            }
            // Supersede expired marks in the same CAS. A late cleanup
            // must not regain authority when this job has finished.
            doc.trees.remove(ALL_COPIES);
            let slots = doc.trees.entry(key.into()).or_default();
            if closed(slots).is_some() {
                fail!("{}: this repository's copy there is being deleted (repos rm); try again in a moment", m.name);
            }
            slots.remove(CLOSED);
            let free = slots.iter().filter(|(_, l)| l.is_none()).filter_map(|(s, _)| s.parse::<u32>().ok()).min();
            let slot = free.unwrap_or_else(|| slots.keys().filter_map(|s| s.parse::<u32>().ok()).max().unwrap_or(0) + 1);
            slots.insert(slot.to_string(), Some(lease.clone()));
            attempted = Some((slot, version));
            match hc.doc_set(on, DOC, &serde_json::json!(doc), version) {
                Ok(next) if next > version => {
                    cleanup::protect(hc, m, key, slot, &lease.job)?;
                    return Ok(slot);
                }
                Ok(_) => fail!("missing tree lease acknowledgement"),
                Err(e) if e.kind == "conflict" => attempted = None,
                Err(e) => return Err(e.into()),
            }
        }
        fail!("{}: the lease document keeps changing; try again in a moment", m.name);
    });
    if let (Err(_), Some((slot, version))) = (&result, attempted) {
        if let Err(e) = bounded(|hc| reconcile(hc, m, key, slot, lease, version)) {
            eprintln!("herdr-pool: could not confirm cleanup of {} on {} ({e}). Check herdr-pool ls --all", lease.job, m.name);
        }
    }
    result
}

/// A cancelled CAS can be in flight, accepted, or superseded. Advance the
/// old version to reject a late write. Once the version changed, only free
/// an exact, unstarted claim. An older client can have stripped its ID.
fn reconcile(hc: &mut Hc, m: &Machine, key: &str, slot: u32, lease: &Lease, attempted: u64) -> Result<()> {
    for _ in 0..30 {
        let (mut doc, version) = leases(hc, m)?;
        if version != attempted {
            let Some(entry) = doc.trees.get_mut(key).and_then(|s| s.get_mut(&slot.to_string())) else { return Ok(()) };
            if lease.claim.is_none() || entry.as_ref() != Some(lease) {
                return Ok(());
            }
            *entry = None;
        }
        match hc.doc_set(m.on.as_deref(), DOC, &serde_json::json!(doc), version) {
            Ok(next) if next > version => return Ok(()),
            Ok(_) => fail!("missing cleanup acknowledgement"),
            Err(e) if e.kind == "conflict" => continue,
            Err(e) => return Err(e.into()),
        }
    }
    fail!("tree lease document kept changing")
}

/// Change only the original lease, even when a name has been reused.
pub fn update(hc: &mut Hc, m: &Machine, key: &str, slot: u32, expected: &Lease, f: impl Fn(&mut Lease)) -> Result<()> {
    edit(hc, m, |doc| {
        if let Some(Some(l)) = doc.trees.get_mut(key).and_then(|s| s.get_mut(&slot.to_string())) {
            if l.same_owner(expected) {
                f(l);
            }
        }
        Ok(())
    })
}

/// What a slot becomes in a `swap`.
pub enum Then<'a> {
    /// Free: the tree stays on disk, warm for the next job.
    Free,
    Held(&'a Lease),
    /// No slot any more (its tree was deleted).
    Gone,
}

/// A foreground command or lane can finish its own claim even if one of
/// its terminal updates wasn't recorded, or the lane changed its timestamp.
pub fn finish_owned(hc: &mut Hc, m: &Machine, key: &str, slot: u32, owner: &Lease, cleaner: &Lease) -> Result<bool> {
    edit(hc, m, |doc| {
        let Some(Some(l)) = doc.trees.get_mut(key).and_then(|s| s.get_mut(&slot.to_string())) else { return Ok(false) };
        if !l.owned_by(owner) {
            return Ok(false);
        }
        *l = cleaner.clone();
        Ok(true)
    })
}

/// A cleaner acts on the exact state it inspected. This must fail if a
/// terminal appeared or a lane advanced while rm or gc made its decision.
pub fn swap(hc: &mut Hc, m: &Machine, key: &str, slot: u32, expected: Option<&Lease>, then: Then<'_>) -> Result<bool> {
    let slot = slot.to_string();
    edit(hc, m, |doc| {
        let Some(slots) = doc.trees.get_mut(key) else { return Ok(false) };
        let holds = slots.get(&slot).is_some_and(|entry| entry.as_ref() == expected);
        if holds {
            match then {
                Then::Free => slots.insert(slot.clone(), None),
                Then::Held(l) => slots.insert(slot.clone(), Some(l.clone())),
                Then::Gone => slots.remove(&slot),
            };
        }
        Ok(holds)
    })
}

/// Marks `key` closed on `m` with `mark`. False when another `repos rm`
/// has it marked.
pub fn close(hc: &mut Hc, m: &Machine, key: &str, mark: &Lease) -> Result<bool> {
    edit(hc, m, |doc| {
        if key == ALL_COPIES && doc.trees.iter().any(|(k, slots)| k != ALL_COPIES && !slots.is_empty()) {
            return Ok(false);
        }
        let slots = doc.trees.entry(key.into()).or_default();
        if closed(slots).is_some_and(|l| l != mark) {
            return Ok(false);
        }
        slots.insert(CLOSED.into(), Some(mark.clone()));
        Ok(true)
    })
}

/// Takes `mark` off `key` again: nothing was deleted.
pub fn reopen(hc: &mut Hc, m: &Machine, key: &str, mark: &Lease) -> Result<()> {
    edit(hc, m, |doc| {
        let empty = match doc.trees.get_mut(key) {
            Some(slots) => {
                if slots.get(CLOSED).and_then(Option::as_ref) == Some(mark) {
                    slots.remove(CLOSED);
                }
                slots.is_empty()
            }
            None => false,
        };
        if empty {
            doc.trees.remove(key);
        }
        Ok(())
    })
}

/// Once `key`'s files are gone from `m`: its free trees and `mark` leave the
/// document (a tree someone holds would stay, though none should).
pub fn forget_copy(hc: &mut Hc, m: &Machine, key: &str, mark: &Lease) -> Result<()> {
    edit(hc, m, |doc| {
        let empty = match doc.trees.get_mut(key) {
            Some(slots) => {
                if slots.get(CLOSED).and_then(Option::as_ref) != Some(mark) {
                    return Ok(());
                }
                slots.retain(|slot, l| match l {
                    None => false,
                    Some(l) => slot != CLOSED || l != mark,
                });
                slots.is_empty()
            }
            None => false,
        };
        if empty {
            doc.trees.remove(key);
        }
        Ok(())
    })
}

/// Gives the tree back if `lease` still holds it (it stays on disk, warm).
pub fn release(hc: &mut Hc, m: &Machine, key: &str, slot: u32, lease: &Lease) -> Result<()> {
    swap(hc, m, key, slot, Some(lease), Then::Free).map(|_| ())
}

/// `~/.herdr-pool`, `/data/pool`: every script starts by resolving it there.
const PRELUDE: &str = r#"set -e
case $1 in "~"|"~/"*) root="$HOME${1#"~"}" ;; *) root=$1 ;; esac
key=$2
mirror="$root/repos/$key.git"
# Avoid duplicate clones on simultaneous first runs. The lock is only an
# optimization: a contender recovering a stale lock must never remove or
# write into another clone, even if the original creator is still running.
new_mirror() {
  [ ! -d "$mirror" ] || return 0
  mkdir -p "$root/repos" "$root/tmp"
  lock="$mirror.lock" n=0
  until mkdir "$lock" 2>/dev/null; do
    owner=$(cat "$lock/pid" 2>/dev/null || :)
    if { [ -n "$owner" ] && ! kill -0 "$owner" 2>/dev/null; } || [ -n "$(find "$lock" -maxdepth 0 -mmin +15 2>/dev/null)" ]; then
      if [ "$(cat "$lock/pid" 2>/dev/null || :)" = "$owner" ]; then rm -rf "$lock"; fi
      continue
    fi
    n=$((n + 1))
    [ "$n" -lt 570 ] || { echo "another run is still making the mirror there ($lock)" >&2; exit 1; }
    sleep 1
  done
  echo $$ > "$lock/pid"
  stage=
  finish_mirror() {
    if [ -n "$stage" ]; then rm -rf "$stage"; fi
    if [ "$(cat "$lock/pid" 2>/dev/null || :)" = "$$" ]; then rm -rf "$lock"; fi
  }
  trap finish_mirror EXIT
  if [ ! -d "$mirror" ]; then
    stage=$(mktemp -d "$root/repos/.$key.new.XXXXXX")
    "$1" "$stage/$key.git"
    printf '.herdr-pool/\n' >> "$stage/$key.git/info/exclude"
    # Rename on the same filesystem. Target the parent, so a concurrent
    # winner's nonempty mirror cannot be replaced or receive a nested one.
    if ! mv "$stage/$key.git" "$root/repos/" 2>/dev/null && [ ! -d "$mirror" ]; then
      echo "could not publish the mirror at $mirror" >&2
      exit 1
    fi
  fi
  finish_mirror
  trap - EXIT
}
"#;

/// Far machines: make the mirror (seeded from origin when that works, so
/// bundles stay small), then say whether it already has the snapshot, else
/// which commits it has.
const PREPARE: &str = r#"origin=$3 snap=$4
from_origin() {
  git init -q --bare "$1"
  [ -n "$origin" ] || return 0
  git -C "$1" remote add origin "$origin"
  GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="ssh -o BatchMode=yes" \
    git -C "$1" fetch -q --no-tags origin '+refs/heads/*:refs/remotes/origin/*' >/dev/null 2>&1 ||
    echo "origin fetch failed there: sending the whole history" >&2
}
new_mirror from_origin
if git -C "$mirror" cat-file -e "$snap^{commit}" 2>/dev/null; then echo have; exit 0; fi
echo need
git -C "$mirror" for-each-ref --format='%(objectname)'
"#;

/// Appends one chunk of a bundle; the last one is fetched into the mirror.
const RECEIVE: &str = r#"job=$3 first=$4 last=$5
mkdir -p "$root/tmp"
f="$root/tmp/$job.bundle"
if [ "$first" = 1 ]; then : > "$f"; fi
cat >> "$f"
if [ "$last" != 1 ]; then exit 0; fi
git -C "$mirror" fetch -q --no-tags "$f" "+refs/herdr-pool/$job:refs/herdr-pool/$job"
# Jobs' refs come and go; this one keeps the newest snapshot known, so the
# next bundle can leave out what it holds. Only a hint: a run shipping at the
# same moment may hold its lock.
git -C "$mirror" update-ref refs/herdr-pool-last "refs/herdr-pool/$job" 2>/dev/null || :
rm -f "$f"
"#;

/// This machine: the mirror is a hardlinked clone of your repository, and
/// fetching from it needs no bundle.
const LOCAL_PREPARE: &str = r#"src=$3 job=$4
from_src() { git clone -q --bare --no-tags "$src" "$1"; }
new_mirror from_src
git -C "$mirror" fetch -q --no-tags "$src" "+refs/herdr-pool/$job:refs/herdr-pool/$job"
"#;

/// The snapshot into the slot's tree: a reused tree is reset to it, untracked
/// files go, ignored ones (dependencies, build caches) stay unless fresh.
const CHECKOUT: &str = r#"slot=$3 snap=$4 branch=$5 fresh=$6 job=$7
tree="$root/trees/$key/$slot"
# The warm marker lives outside the checkout. Invalidate it before
# discarding ignored dependencies, even when setup itself is deferred.
mark="$root/trees/$key/.$slot.setup"
git -C "$mirror" update-ref "refs/herdr-pool/$job" "$snap"
if [ -e "$tree/.git" ] && git -C "$tree" rev-parse --git-dir >/dev/null 2>&1; then
  cd "$tree"
  # Whatever the last job left half done goes too: a commit it was killed
  # in, a merge or a rebase (the next job's commits would land in them).
  g=$(git rev-parse --git-dir)
  rm -rf "$g/index.lock" "$g/rebase-merge" "$g/rebase-apply" "$g/sequencer" \
    "$g/MERGE_HEAD" "$g/MERGE_MSG" "$g/CHERRY_PICK_HEAD" "$g/REVERT_HEAD"
  git checkout -q --detach -f "$snap"
  if [ "$fresh" = 1 ]; then rm -f "$mark"; git clean -q -ffdx; else git clean -q -ffd; fi
else
  rm -f "$mark"
  rm -rf "$tree"
  mkdir -p "$root/trees/$key"
  git -C "$mirror" worktree prune
  git -C "$mirror" worktree add -q --detach "$tree" "$snap"
  cd "$tree"
fi
if [ -n "$branch" ]; then git checkout -q --ignore-other-worktrees -B "$branch"; fi
pwd -P
"#;

/// Installs dependencies unless the files that decide them are unchanged
/// since the last install in this tree.
const SETUP: &str = r#"slot=$3 cmd=$4
shift 4
tree="$root/trees/$key/$slot"
mark="$root/trees/$key/.$slot.setup"
log="$root/trees/$key/.$slot.setup.log"
cd "$tree"
sum=$( { printf '%s\n' "$cmd"; for f in "$@"; do cat "$f" 2>/dev/null || :; done; } | { shasum 2>/dev/null || sha1sum; } | cut -c1-40)
if [ -f "$mark" ] && [ "$(cat "$mark")" = "$sum" ]; then echo warm; exit 0; fi
rm -f "$mark"
if sh -c "$cmd" > "$log" 2>&1; then printf '%s' "$sum" > "$mark"; echo ran; else tail -n 25 "$log" >&2; exit 1; fi
"#;

/// The lease and terminal can outlive a removed checkout. Another linked
/// tree of this mirror can see the same refs, so check Git's backlink too.
/// Use the same checks before staging files and before promising recovery.
const OPEN_RESULT: &str = r#"case "$root" in /*) ;; *) root="$PWD/$root" mirror="$PWD/$mirror" ;; esac
tree="$root/trees/$key/$3" job=$4 base=$5
original_checkout() {
  [ ! -L "$tree" ] && [ -f "$tree/.git" ] && [ ! -L "$tree/.git" ] &&
  cd "$tree" &&
  [ "$(git rev-parse --git-common-dir)" -ef "$mirror" ] &&
  gitdir=$(git rev-parse --git-dir) &&
  (cd "$gitdir" && [ "$(cat gitdir)" -ef "$tree/.git" ]) &&
  [ "$(git rev-parse --verify "refs/herdr-pool/$job^{commit}")" = "$base" ]
}
original_checkout 2>/dev/null || { echo "The original worker checkout is missing or changed." >&2; exit 1; }
"#;

/// The tree's work as one commit on top of what the job committed:
/// `same`, `changed`, or ready to fetch (`path` here, `bundle` from afar).
const RESULT: &str = r#"mode=$6
i=$(mktemp)
cp "$(git rev-parse --git-path index)" "$i" 2>/dev/null || :
GIT_INDEX_FILE="$i" git add -A
t=$(GIT_INDEX_FILE="$i" git write-tree)
rm -f "$i"
head=$(git rev-parse HEAD)
if [ "$t" = "$(git rev-parse "$head^{tree}")" ]; then res=$head
else
  # Dated like its parent, so the same work is always the same commit: a
  # pulled result is recognised as pulled.
  d=$(git log -1 --format=%cI "$head")
  res=$(GIT_AUTHOR_NAME=herdr-pool GIT_AUTHOR_EMAIL=herdr-pool@localhost GIT_COMMITTER_NAME=herdr-pool \
    GIT_COMMITTER_EMAIL=herdr-pool@localhost GIT_AUTHOR_DATE="$d" GIT_COMMITTER_DATE="$d" \
    git commit-tree "$t" -p "$head" -m "herdr-pool: uncommitted work of $job")
fi
if [ "$res" = "$base" ]; then echo "same $res"; exit 0; fi
if [ "$mode" = check ]; then echo "changed $res"; exit 0; fi
git update-ref "refs/herdr-pool/result/$job" "$res"
if [ "$mode" = path ]; then echo "path $res $mirror"; exit 0; fi
mkdir -p "$root/tmp"
b="$root/tmp/$job.result.bundle"
git bundle create -q "$b" "refs/herdr-pool/result/$job" "^$base"
echo "bundle $res $(wc -c < "$b" | tr -d ' ') $b"
"#;

const CHUNK: &str = r#"dd if="$1" bs=1048576 skip="$2" count="$3" 2>/dev/null"#;

const DIFF: &str = r#"slot=$3 base=$4 stat=$5
cd "$root/trees/$key/$slot"
i=$(mktemp)
cp "$(git rev-parse --git-path index)" "$i" 2>/dev/null || :
GIT_INDEX_FILE="$i" git add -A
if [ "$stat" = 1 ]; then GIT_INDEX_FILE="$i" git diff --cached --no-color --stat "$base"
else GIT_INDEX_FILE="$i" git diff --cached --no-color "$base"; fi
rm -f "$i"
"#;

/// After a job: its branch and refs go (no job: a free tree); with purge,
/// the tree too.
const DROP: &str = r#"slot=$3 job=$4 purge=$5
tree="$root/trees/$key/$slot"
if [ -e "$tree/.git" ]; then git -C "$tree" checkout -q --detach 2>/dev/null || :; fi
if [ -n "$job" ]; then
  git -C "$mirror" branch -q -D "pool/$job" 2>/dev/null || :
  git -C "$mirror" update-ref -d "refs/herdr-pool/$job" 2>/dev/null || :
  git -C "$mirror" update-ref -d "refs/herdr-pool/result/$job" 2>/dev/null || :
  case "$job" in
    *[!a-z0-9_.-]*) ;;
    exec-*)
      logs="$root/tmp/$job.exec"
      rm -f "$logs/out" "$logs/err" "$logs/setup" "$root/tmp/$job.bundle" "$root/tmp/$job.result.bundle"
      rmdir "$logs" 2>/dev/null || :
      ;;
  esac
fi
if [ "$purge" = 1 ]; then
  git -C "$mirror" worktree remove --force "$tree" 2>/dev/null || rm -rf "$tree"
  rm -f "$root/trees/$key/.$slot.setup" "$root/trees/$key/.$slot.setup.log"
fi
"#;

/// Claude Code keeps an agent's session log in `<config>/projects/<folder>`,
/// the folder it started in with every character but letters and digits made
/// `-`, in each config folder there may be. These are the logs of folders
/// under `$3` of the pool's root, as given (`$1`) and resolved (`$2`): `$4`
/// exact takes only `<that><slot>`, any takes all. `$5` 1 deletes them, else
/// they are listed.
const CLAUDE_LOGS: &str = r#"claude_logs() {
  for base in "$1" "$2"; do
    [ -n "$base" ] || continue
    p=$(printf '%s' "$base/$3" | sed 's/[^A-Za-z0-9]/-/g')
    for c in ${CLAUDE_CONFIG_DIR:+"$CLAUDE_CONFIG_DIR"} "$HOME"/.claude*; do
      for d in "$c/projects/$p"*; do
        [ -d "$d" ] || continue
        rest=${d##*/}
        rest=${rest#"$p"}
        case $4:$rest in exact:|exact:*[!0-9]*) continue ;; esac
        if [ "$5" = 1 ]; then rm -rf "$d" && echo "deleted-log $d"; else echo "log $d"; fi
      done
    done
  done
}
"#;

/// Every repository's copy here, a line each: its key, the KB its mirror
/// and its trees take, how many trees, when it was last used (epoch s), and
/// where its history came from.
const LIST: &str = r#"for mirror in "$root"/repos/*.git; do
  [ -d "$mirror" ] || continue
  key=${mirror##*/}
  key=${key%.git}
  trees="$root/trees/$key"
  mkb=$(du -sk "$mirror" 2>/dev/null | awk '{print $1 + 0}')
  tkb=0 n=0
  if [ -d "$trees" ]; then
    tkb=$(du -sk "$trees" 2>/dev/null | awk '{print $1 + 0}')
    n=$(find "$trees" -mindepth 1 -maxdepth 1 -type d ! -name '.*' | wc -l | tr -d ' ')
  fi
  used=0
  for f in "$mirror" "$mirror/FETCH_HEAD" "$mirror/packed-refs" "$mirror/refs/herdr-pool" "$trees"; do
    [ -e "$f" ] || continue
    t=$(stat -c %Y "$f" 2>/dev/null || stat -f %m "$f" 2>/dev/null || echo 0)
    [ "$t" -le "$used" ] || used=$t
  done
  origin=$(git -C "$mirror" config --get remote.origin.url 2>/dev/null || :)
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$key" "$mkb" "$tkb" "$n" "$used" "$origin"
done
"#;

/// The repository's copy goes: its trees (dependencies, setup marks and
/// logs with them) and its mirror, a half-made one included.
const DELETE: &str = r#"logs=$3
case $key in ""|.*|*/*) echo "not a repository key: $key" >&2; exit 2 ;; esac
trees="$root/trees/$key"
kb=$(du -sk "$mirror" "$trees" 2>/dev/null | awk '{n += $1} END {print n + 0}')
real=$(cd "$root" 2>/dev/null && pwd -P || :)
rm -rf "$trees" "$mirror" "$mirror.new" "$mirror.lock" "$root/repos/.$key.new."??????
echo "kb $kb"
claude_logs "$root" "$real" "trees/$key/" exact "$logs"
"#;

/// After every copy went: half-sent snapshots and the empty folders too.
const SWEEP: &str = r#"logs=$3
real=$(cd "$root" 2>/dev/null && pwd -P || :)
rm -rf "$root/tmp"
rmdir "$root/trees" "$root/repos" 2>/dev/null || :
claude_logs "$root" "$real" "trees/" any "$logs"
"#;

fn script(body: &str) -> String {
    format!("{PRELUDE}{body}")
}

/// One line per repository copied to `m` (LIST says what is in it).
pub fn copies(hc: &mut Hc, m: &Machine, env: &Env) -> Result<String> {
    run(hc, m, LIST, &[m.root(), ""], env, 300.0)
}

/// What deleting freed, and Claude Code's session logs found there.
#[derive(Default)]
pub struct Deleted {
    pub bytes: u64,
    /// Left there, or deleted with them.
    pub logs: Vec<String>,
    pub logs_deleted: Vec<String>,
}

fn deleted(text: &str) -> Deleted {
    let mut d = Deleted::default();
    for line in text.lines() {
        match line.split_once(' ') {
            Some(("kb", n)) => d.bytes += n.trim().parse::<u64>().unwrap_or(0) * 1024,
            Some(("log", p)) if !d.logs.iter().any(|l| l == p) => d.logs.push(p.into()),
            Some(("deleted-log", p)) => d.logs_deleted.push(p.into()),
            _ => {}
        }
    }
    d
}

/// Deletes `key`'s copy on `m`: mirror and trees. Claude Code's session logs
/// of agents that worked in those trees go too with `logs`, else are listed.
pub fn delete_copy(hc: &mut Hc, m: &Machine, key: &str, logs: bool, env: &Env, mark: &Lease) -> Result<Deleted> {
    let body = format!("{CLAUDE_LOGS}{DELETE}");
    let args = [m.root(), key, if logs { "1" } else { "0" }];
    guarded(hc, m, Target::Copy, mark, &body, &args, env, 600.0).map(|t| deleted(&t))
}

/// After every copy on `m` went: what is left of the pool's folder there.
pub fn sweep(hc: &mut Hc, m: &Machine, logs: bool, env: &Env, mark: &Lease) -> Result<Deleted> {
    if !close(hc, m, ALL_COPIES, mark)? {
        fail!("the pool changed during cleanup. Kept temporary files and logs");
    }
    let body = format!("{CLAUDE_LOGS}{SWEEP}");
    let args = [m.root(), "", if logs { "1" } else { "0" }];
    let result = guarded(hc, m, Target::All, mark, &body, &args, env, 300.0);
    match result {
        Ok(text) => {
            reopen(hc, m, ALL_COPIES, mark)?;
            Ok(deleted(&text))
        }
        Err(e) => {
            let _ = bounded(|line| reopen(line, m, ALL_COPIES, mark));
            Err(e)
        }
    }
}

fn run(hc: &mut Hc, m: &Machine, body: &str, args: &[&str], env: &Env, timeout: f64) -> Result<String> {
    let out = hc.sh(m.on.as_deref(), &script(body), args, env, timeout)?;
    match out.ok() {
        true => Ok(out.text()),
        false => Err(Error::new(out.why())),
    }
}

/// A remote mirror can seed itself from a public address. Never copy
/// embedded HTTP userinfo, passwords or URL options into hc or Git config.
/// The normal bundle already handles an absent origin.
fn mirror_origin(url: &str) -> bool {
    if url.contains(['?', '#']) || url.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else { return true };
    let authority = rest.split('/').next().unwrap_or_default();
    let Some((user, _)) = authority.rsplit_once('@') else { return true };
    scheme.eq_ignore_ascii_case("ssh") && !user.contains([':', '@'])
}

/// Gets the job's snapshot (already pinned in `repo`) into `m`'s mirror.
/// Returns how many bytes travelled (none: it was there already, or here).
pub fn ship(hc: &mut Hc, m: &Machine, repo: &Repo, job: &str, snap: &str, env: &Env) -> Result<u64> {
    let (root, key) = (m.root(), repo.key.as_str());
    if m.on.is_none() {
        let src = repo.root.to_string_lossy();
        return run(hc, m, LOCAL_PREPARE, &[root, key, &src, job], env, 600.0).map(|_| 0);
    }
    let origin = repo.origin.as_deref().filter(|url| mirror_origin(url)).unwrap_or("");
    let said = run(hc, m, PREPARE, &[root, key, origin, snap], env, 600.0)?;
    let mut lines = said.lines();
    if lines.next() == Some("have") {
        return Ok(0);
    }
    let known: Vec<String> = lines.map(String::from).filter(|l| l.len() >= 40).collect();
    let bundle = repo.bundle(job, &known)?;
    let chunks: Vec<&[u8]> = bundle.chunks(CHUNK_MB << 20).collect();
    for (i, chunk) in chunks.iter().enumerate() {
        let first = if i == 0 { "1" } else { "0" };
        let last = if i + 1 == chunks.len() { "1" } else { "0" };
        let mut argv = vec!["sh".to_string(), "-c".into(), script(RECEIVE), "herdr-pool".into()];
        argv.extend([root, key, job, first, last].map(String::from));
        let out = hc.exec(m.on.as_deref(), &argv, None, env, Some(chunk), 600.0)?;
        if !out.ok() {
            fail!("sending the snapshot to {}: {}", m.name, out.why());
        }
    }
    Ok(bundle.len() as u64)
}

/// Puts the snapshot in the tree; returns the tree's absolute path there.
#[allow(clippy::too_many_arguments)]
pub fn checkout(
    hc: &mut Hc,
    m: &Machine,
    key: &str,
    slot: u32,
    snap: &str,
    branch: Option<&str>,
    fresh: bool,
    job: &str,
    env: &Env,
) -> Result<String> {
    let slot = slot.to_string();
    let args = [m.root(), key, &slot, snap, branch.unwrap_or(""), if fresh { "1" } else { "0" }, job];
    let out = run(hc, m, CHECKOUT, &args, env, 300.0)?;
    out.lines().last().map(|l| l.trim().to_string()).filter(|p| p.starts_with('/')).ok_or_else(|| {
        Error::new(format!("{}: preparing the tree said no path", m.name))
    })
}

pub enum Setup {
    Warm,
    Ran,
}

pub fn setup(hc: &mut Hc, m: &Machine, key: &str, slot: u32, cmd: &str, files: &[String], env: &Env) -> Result<Setup> {
    let slot = slot.to_string();
    let mut args = vec![m.root(), key, &slot, cmd];
    args.extend(files.iter().map(String::as_str));
    let out = run(hc, m, SETUP, &args, env, 600.0).map_err(|e| e.context(&format!("setup ({cmd}) on {}", m.name)))?;
    Ok(if out.trim() == "warm" { Setup::Warm } else { Setup::Ran })
}

/// Keep raw command output out of the checkout and its Git result. A job
/// that lost its connection can still be cleaned up with ordinary rm/gc.
pub fn exec_logs(hc: &mut Hc, m: &Machine, job: &str, env: &Env) -> Result<String> {
    let make = r#"umask 077
mkdir -p "$root/tmp"
mkdir "$root/tmp/$2.exec"
cd "$root/tmp/$2.exec"
: > out
: > err
pwd -P
"#;
    Ok(run(hc, m, make, &[m.root(), job], env, 15.0)?.trim_end().to_string())
}

/// Only suggest commands that can reach the original checkout and logs.
pub fn recovery_files(hc: &mut Hc, m: &Machine, key: &str, slot: u32, owner: &Lease, env: &Env) -> Result<String> {
    let check = r#"echo checkout
for f in out err; do if [ -f "$root/tmp/$4.exec/$f" ]; then echo "$f"; fi; done
"#;
    let args = [m.root(), key, &slot.to_string(), &owner.job, &owner.base];
    let result = run(hc, m, &format!("{OPEN_RESULT}{check}"), &args, env, 1.5)?;
    result.strip_prefix("checkout\n").map(String::from).ok_or_else(|| Error::new("could not check worker files"))
}

/// Run the same setup *inside* the supervised terminal. An interrupted or
/// long dependency install then has the same lifetime as the command.
pub fn exec_setup(root: &str, repo: &Repo, slot: u32, sha: &str, cfg: &crate::config::Config) -> Option<String> {
    let conf = cfg.repo(&repo.names, &repo.root);
    let files = crate::git::git(&repo.root, &["ls-tree", "--name-only", sha]).unwrap_or_default();
    let default = default_setup(&files.lines().map(String::from).collect::<Vec<_>>());
    let (cmd, when) = match conf.setup {
        Some(cmd) if cmd.trim().is_empty() => return None,
        Some(cmd) => (cmd, conf.setup_when.unwrap_or_else(|| default.map(|d| d.1).unwrap_or_default())),
        None => default?,
    };
    let mut args = vec![root.to_string(), repo.key.clone(), slot.to_string(), cmd];
    args.extend(when);
    Some(format!("set -- {}\n{}", crate::out::shell_join(&args), script(SETUP)))
}

/// The dependency install a tree needs, from the lockfile at its root.
pub fn default_setup(files: &[String]) -> Option<(String, Vec<String>)> {
    let has = |f: &str| files.iter().any(|x| x == f);
    let pick = |cmd: &str, lock: &str| Some((cmd.to_string(), vec![lock.to_string(), "package.json".into()]));
    match () {
        _ if has("bun.lock") => pick("bun install --frozen-lockfile", "bun.lock"),
        _ if has("bun.lockb") => pick("bun install --frozen-lockfile", "bun.lockb"),
        _ if has("pnpm-lock.yaml") => pick("pnpm install --frozen-lockfile", "pnpm-lock.yaml"),
        _ if has("yarn.lock") => pick("yarn install", "yarn.lock"),
        _ if has("package-lock.json") => pick("npm ci --no-audit --no-fund --prefer-offline", "package-lock.json"),
        _ => None,
    }
}

pub enum Outcome {
    /// Nothing new since the base.
    Same,
    /// There is work (only asked whether).
    Changed(String),
    /// Work, fetched into `repo` as `dst`.
    Fetched(String),
}

/// Brings the tree's work back into `repo` as `dst` (a branch). `check`
/// only says whether there is any.
#[allow(clippy::too_many_arguments)]
pub fn bring_back(
    hc: &mut Hc,
    m: &Machine,
    repo: Option<&Repo>,
    key: &str,
    slot: u32,
    job: &str,
    base: &str,
    dst: &str,
    force: bool,
    env: &Env,
) -> Result<Outcome> {
    let mode = match (repo, m.on.is_none()) {
        (None, _) => "check",
        (Some(_), true) => "path",
        (Some(_), false) => "bundle",
    };
    let slot_s = slot.to_string();
    let said = run(hc, m, &format!("{OPEN_RESULT}{RESULT}"), &[m.root(), key, &slot_s, job, base, mode], env, 300.0)?;
    let line = said.lines().last().unwrap_or_default().to_string();
    // A path comes last and whole: it may hold spaces.
    let words: Vec<&str> = match line.split(' ').next() {
        Some("path") => line.splitn(3, ' ').collect(),
        _ => line.splitn(4, ' ').collect(),
    };
    let src = format!("refs/herdr-pool/result/{job}");
    match (words.as_slice(), repo) {
        (["same", _], _) => Ok(Outcome::Same),
        (["changed", res], _) => Ok(Outcome::Changed(res.to_string())),
        (["path", res, mirror], Some(repo)) => {
            repo.fetch(mirror, &src, dst, force)?;
            Ok(Outcome::Fetched(res.to_string()))
        }
        (["bundle", res, size, path], Some(repo)) => {
            let size: usize = size.parse().unwrap_or(0);
            let mut bytes = Vec::with_capacity(size);
            let mut skip = 0;
            while bytes.len() < size {
                let (s, c) = (skip.to_string(), CHUNK_MB.to_string());
                let out = hc.sh(m.on.as_deref(), CHUNK, &[path, &s, &c], env, 300.0)?;
                if !out.ok() || out.stdout.is_empty() {
                    fail!("reading the work from {}: {}", m.name, out.why());
                }
                bytes.extend_from_slice(&out.stdout);
                skip += CHUNK_MB;
            }
            let _ = hc.exec(m.on.as_deref(), &["rm".into(), "-f".into(), path.to_string()], None, env, None, 30.0);
            repo.fetch_bundle(&bytes, &src, dst, force)?;
            Ok(Outcome::Fetched(res.to_string()))
        }
        _ => Err(Error::new(format!("{}: unexpected answer: {line}", m.name))),
    }
}

/// The tree's changes since `base`, and whether there was more than hc
/// passes back in one go (8 MB).
pub fn diff(hc: &mut Hc, m: &Machine, key: &str, slot: u32, base: &str, stat: bool, env: &Env) -> Result<(String, bool)> {
    let slot = slot.to_string();
    let args = [m.root(), key, &slot, base, if stat { "1" } else { "0" }];
    let out = hc.sh(m.on.as_deref(), &script(DIFF), &args, env, 120.0)?;
    match out.ok() {
        true => Ok((out.text(), out.truncated)),
        false => Err(Error::new(out.why())),
    }
}

const CAT: &str = r#"slot=$3 file=$4 skip=$5 count=$6
cd "$root/trees/$key/$slot"
if [ ! -f "$file" ]; then echo "no file $file in the job's tree" >&2; exit 1; fi
dd if="$file" bs=1048576 skip="$skip" count="$count" 2>/dev/null
"#;

/// A file from the job's tree, as bytes: a few MB per call, so a build
/// output of any size comes whole.
pub fn cat(hc: &mut Hc, m: &Machine, key: &str, slot: u32, file: &str, env: &Env) -> Result<Vec<u8>> {
    let (slot, count) = (slot.to_string(), CHUNK_MB.to_string());
    let mut bytes = Vec::new();
    loop {
        let skip = (bytes.len() >> 20).to_string();
        let out = hc.sh(m.on.as_deref(), &script(CAT), &[m.root(), key, &slot, file, &skip, &count], env, 120.0)?;
        if !out.ok() {
            return Err(Error::new(out.why()));
        }
        let full = out.stdout.len() == CHUNK_MB << 20;
        bytes.extend_from_slice(&out.stdout);
        if !full {
            return Ok(bytes);
        }
    }
}

/// Release only this cleaner. A lost reply can close its line, so make
/// the exact release on a fresh line in that case. Never repeat the drop.
/// The worker guard still protects an operation that is running or late.
pub fn drop_tree(hc: &mut Hc, m: &Machine, key: &str, slot: u32, cleaner: &Lease, purge: bool, env: &Env) -> Result<()> {
    let job = cleaner.job.trim_start_matches('-');
    let args = [m.root(), key, &slot.to_string(), job, if purge { "1" } else { "0" }];
    let result = guarded(hc, m, Target::Tree(slot), cleaner, DROP, &args, env, 120.0);
    if let Err(e) = result {
        let _ = bounded(|line| release(line, m, key, slot, cleaner));
        return Err(e);
    }
    let then = if purge { Then::Gone } else { Then::Free };
    if !swap(hc, m, key, slot, Some(cleaner), then)? {
        fail!("The checkout changed hands during cleanup. Check herdr-pool ls --all");
    }
    Ok(())
}

/// A shard run shares a snapshot ref, never a checkout at slot zero.
pub fn drop_run(hc: &mut Hc, m: &Machine, key: &str, job: &str, base: &str, env: &Env) -> Result<()> {
    let remove = r#"git -C "$mirror" update-ref -d "refs/herdr-pool/$3" "$4""#;
    run(hc, m, remove, &[m.root(), key, job, base], env, 5.0).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    #[test]
    fn remote_mirrors_do_not_receive_access_details() {
        for origin in [
            "https://token@host/org/repo",
            "ssh://git:secret@host/repo",
            "https://host/repo?a=b",
            "file:///repo#secret",
        ] {
            assert!(!mirror_origin(origin));
        }
        for origin in ["git@host:org/repo", "ssh://git@host/org/repo", "https://host/org/repo"] {
            assert!(mirror_origin(origin));
        }
    }

    #[test]
    fn lease_ownership_survives_terminal_changes_but_never_a_new_claim() {
        let legacy: Lease = serde_json::from_value(serde_json::json!({
            "job": "check", "kind": "cmd", "base": "abc", "by": "studio", "since": 10
        })).unwrap();
        assert!(serde_json::to_value(&legacy).unwrap().get("claim").is_none());
        assert!(legacy.same_owner(&legacy));
        assert!(!legacy.same_owner(&Lease { since: 20, ..legacy.clone() }));
        let held = Lease { claim: Some("one".into()), ..legacy.clone() };
        let mut t = serde_json::json!({"labels": {JOB: "check", KIND: "cmd", BASE: "abc"}});
        assert!(legacy.matches(&t));
        assert!(!held.matches(&t));
        t["labels"][reservation::LABEL] = "one".into();
        assert!(held.matches(&t));
        assert!(!legacy.matches(&t));
        t["labels"][reservation::LABEL] = "two".into();
        assert!(!held.matches(&t));
        assert!(!held.same_owner(&legacy));
        assert!(!legacy.same_owner(&held));
        assert!(!held.same_owner(&Lease { claim: Some("two".into()), ..held.clone() }));
        assert!(held.same_owner(&Lease { terminal: Some("t8".into()), ..held.clone() }));
        assert!(!held.same_owner(&cleaner(&held, "studio")));
    }

    #[test]
    fn a_foreground_lease_without_its_proof_stays_protected() {
        let mut record = serde_json::json!({
            "job": "check", "kind": "exec", "base": "abc", "by": "studio", "since": 10,
            "claim": "one", "collector": {"device": 4, "inode": 7, "byte": 8}
        });
        let owner: Lease = serde_json::from_value(record.clone()).unwrap();
        let t = serde_json::json!({"labels": {JOB: "check", KIND: "cmd", BASE: "abc", reservation::LABEL: "one"}});
        assert!(owner.matches(&t));
        assert!(owner.collection_hold("laptop").is_some());
        assert!(owner.owned_by(&owner));
        record.as_object_mut().unwrap().remove("collector");
        let stripped: Lease = serde_json::from_value(record).unwrap();
        assert!(stripped.collection_hold("studio").unwrap().contains("ownership"));
        assert!(stripped.missing_proof_from(&owner));
        assert!(Lease { claim: None, ..stripped.clone() }.missing_proof_from(&owner));
        assert!(!Lease { claim: Some("two".into()), ..stripped.clone() }.missing_proof_from(&owner));
        assert!(!Lease { job: "other".into(), ..stripped.clone() }.missing_proof_from(&owner));
        assert!(!stripped.matches(&t));
        assert!(!stripped.owned_by(&owner));
        let normal = Lease { kind: "cmd".into(), ..stripped };
        assert!(normal.collection_hold("studio").is_none());
        assert!(normal.matches(&t));
    }

    #[test]
    fn lockfiles_pick_their_installer() {
        let files = |f: &[&str]| f.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(default_setup(&files(&["package-lock.json", "src"])).unwrap().0.split(' ').next(), Some("npm"));
        assert_eq!(default_setup(&files(&["pnpm-lock.yaml", "package-lock.json"])).unwrap().0.split(' ').next(), Some("pnpm"));
        assert!(default_setup(&files(&["Cargo.lock"])).is_none());
    }

    /// The scripts themselves, run with plain sh against real repositories:
    /// mirror, two trees, setup that runs once, work packed and dropped.
    #[test]
    fn the_far_side_scripts_work_in_plain_sh() {
        let dir = std::env::temp_dir().join(format!("herdr-pool-sync-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sh = |body: &str, args: &[&str]| -> Command {
            let mut c = Command::new("sh");
            c.arg("-c")
                .arg(script(body))
                .arg("herdr-pool")
                .args(args)
                .env("HOME", &dir)
                .env("CLAUDE_CONFIG_DIR", dir.join("claude"))
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t");
            c
        };
        let run = |body: &str, args: &[&str]| -> String {
            let out = sh(body, args).output().unwrap();
            assert!(out.status.success(), "{body}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let src = dir.join("src");
        let ok = Command::new("sh")
            .arg("-c")
            .arg("git init -q -b main src && cd src && printf 'deps\\n' > .gitignore && echo 1 > lock && git add -A && git -c user.name=t -c user.email=t@t commit -qm one && git update-ref refs/herdr-pool/j1 HEAD")
            .current_dir(&dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let snap = crate::git::git(&src, &["rev-parse", "HEAD"]).unwrap();
        let src_s = src.to_string_lossy().into_owned();

        // First runs at once: one makes the mirror, the others wait for it.
        let piped = || std::process::Stdio::piped();
        let first: Vec<_> = (0..3)
            .map(|_| sh(LOCAL_PREPARE, &["~/.herdr-pool", "k", &src_s, "j1"]).stdout(piped()).stderr(piped()).spawn().unwrap())
            .collect();
        let repos = dir.join(".herdr-pool/repos");
        for child in first {
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        }
        let made: Vec<_> = std::fs::read_dir(&repos).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(made, vec![std::ffi::OsString::from("k.git")], "one mirror, no lock or half-made one left");
        // A lock whose maker died doesn't hold anyone up.
        let dead = Command::new("true").spawn().unwrap();
        let pid = dead.id();
        dead.wait_with_output().unwrap();
        std::fs::create_dir_all(repos.join("k2.git.lock")).unwrap();
        std::fs::write(repos.join("k2.git.lock/pid"), pid.to_string()).unwrap();
        // Force a lock takeover while the first creator is still inside
        // its clone. The late finisher must not write into the winner's
        // staging directory, replace its mirror or nest another one in it.
        let overlap = format!(r#"src=$3 dead=$4
slow_clone() {{
  git clone -q --bare --no-tags "$src" "$1"
  echo first > "$1/first"
  echo "$dead" > "$lock/pid"
  (set -- "$root" "$key" "$src" j1
{LOCAL_PREPARE}
  )
  test -f "$1/first"
}}
new_mirror slow_clone
"#);
        run(&overlap, &["~/.herdr-pool", "k2", &src_s, &pid.to_string()]);
        assert!(repos.join("k2.git/HEAD").exists() && !repos.join("k2.git.lock").exists());
        assert!(!repos.join("k2.git/first").exists() && !repos.join("k2.git/k2.git").exists());
        assert_eq!(std::fs::read_dir(&repos).unwrap().count(), 2);

        let tree = run(CHECKOUT, &["~/.herdr-pool", "k", "1", &snap, "pool/j1", "0", "j1"]);
        let tree = tree.trim();
        assert!(Path::new(tree).join("lock").exists(), "{tree}");
        let cat = |file: &str| sh(CAT, &["~/.herdr-pool", "k", "1", file, "0", "6"]).output().unwrap();
        assert_eq!(cat("lock").stdout, b"1\n");
        let missing = cat("nope");
        assert!(!missing.status.success() && String::from_utf8_lossy(&missing.stderr).contains("no file nope"));
        // A second job may hold another tree of the same mirror at once.
        run(CHECKOUT, &["~/.herdr-pool", "k", "2", &snap, "pool/j2", "0", "j2"]);

        assert_eq!(run(SETUP, &["~/.herdr-pool", "k", "1", "mkdir -p deps && echo x > deps/x", "lock"]).trim(), "ran");
        assert_eq!(run(SETUP, &["~/.herdr-pool", "k", "1", "mkdir -p deps && echo x > deps/x", "lock"]).trim(), "warm");

        std::fs::write(Path::new(tree).join("new"), "work").unwrap();
        let result = format!("{OPEN_RESULT}{RESULT}");
        assert!(run(&result, &["~/.herdr-pool", "k", "1", "j1", &snap, "check"]).starts_with("changed "));
        let said = run(&result, &["~/.herdr-pool", "k", "1", "j1", &snap, "bundle"]);
        let words: Vec<&str> = said.trim().split(' ').collect();
        assert_eq!(words[0], "bundle");
        assert!(Path::new(words[3]).exists());
        let stat = run(DIFF, &["~/.herdr-pool", "k", "1", &snap, "1"]);
        assert!(stat.contains("new"), "{stat}");

        // Reuse: a reset to the snapshot drops the work but keeps ignored deps,
        // and what the last job left half done (a killed commit, a merge).
        run(DROP, &["~/.herdr-pool", "k", "1", "j1", "0"]);
        let gitdir = crate::git::git(Path::new(tree), &["rev-parse", "--absolute-git-dir"]).unwrap();
        std::fs::write(Path::new(&gitdir).join("index.lock"), "").unwrap();
        std::fs::write(Path::new(&gitdir).join("MERGE_HEAD"), format!("{snap}\n")).unwrap();
        run(CHECKOUT, &["~/.herdr-pool", "k", "1", &snap, "", "0", "j3"]);
        assert!(!Path::new(&gitdir).join("MERGE_HEAD").exists() && !Path::new(&gitdir).join("index.lock").exists());
        assert!(!Path::new(tree).join("new").exists());
        assert!(Path::new(tree).join("deps/x").exists(), "warm: ignored files stay");
        assert_eq!(run(SETUP, &["~/.herdr-pool", "k", "1", "mkdir -p deps && echo x > deps/x", "lock"]).trim(), "warm");
        run(DROP, &["~/.herdr-pool", "k", "1", "j3", "0"]);
        run(DROP, &["~/.herdr-pool", "k", "1", "", "1"]); // a free tree: no job's refs to drop
        assert!(!Path::new(tree).exists(), "purged");

        // What repos lists and repos rm deletes. Tree 2 is still there, with
        // a Claude Code session log named after it; one only looks alike,
        // another is k2's.
        let listed = run(LIST, &["~/.herdr-pool", ""]);
        let rows: Vec<Vec<&str>> = listed.lines().map(|l| l.split('\t').collect()).collect();
        assert_eq!(rows.iter().map(|r| r[0]).collect::<Vec<_>>(), ["k", "k2"], "{listed}");
        let k = &rows[0];
        assert!(k[1].parse::<u64>().unwrap() > 0 && k[2].parse::<u64>().unwrap() > 0, "{listed}");
        assert_eq!(k[3], "1", "one tree left: {listed}");
        assert!(k[4].parse::<u64>().unwrap() > 1_600_000_000, "{listed}");
        assert_eq!(k[5], src_s, "a local mirror's origin is your repository");
        let real = std::fs::canonicalize(dir.join(".herdr-pool")).unwrap().to_string_lossy().into_owned();
        let named = |p: String| p.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>();
        let projects = dir.join("claude/projects");
        let log = projects.join(named(format!("{real}/trees/k/2")));
        let alike = projects.join(named(format!("{real}/trees/k/2x")));
        let other = projects.join(named(format!("{real}/trees/k2/1")));
        for d in [&log, &alike, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        let delete = format!("{CLAUDE_LOGS}{DELETE}");
        let d = deleted(&run(&delete, &["~/.herdr-pool", "k", "0"]));
        assert!(d.bytes > 0 && d.logs == [log.to_string_lossy()] && d.logs_deleted.is_empty(), "{:?}", d.logs);
        assert!(!repos.join("k.git").exists() && !dir.join(".herdr-pool/trees/k").exists(), "mirror and trees gone");
        assert!(repos.join("k2.git").exists(), "another repository's copy stays");
        assert!(log.exists(), "session logs stay unless asked");
        let d = deleted(&run(&delete, &["~/.herdr-pool", "k", "1"]));
        assert_eq!(d.logs_deleted, [log.to_string_lossy()]);
        assert!(!log.exists() && alike.exists() && other.exists(), "only that tree's logs");
        let climb = sh(&delete, &["~/.herdr-pool", "..", "1"]).output().unwrap();
        assert_eq!(climb.status.code(), Some(2), "a key can't reach outside its folder");
        assert!(dir.join(".herdr-pool/repos").exists());
        run(&delete, &["~/.herdr-pool", "k2", "0"]);
        let d = deleted(&run(&format!("{CLAUDE_LOGS}{SWEEP}"), &["~/.herdr-pool", "", "1"]));
        assert_eq!(d.logs_deleted.len(), 2, "after --all, every pool tree's logs: {:?}", d.logs_deleted);
        for gone in ["repos", "trees", "tmp"] {
            assert!(!dir.join(".herdr-pool").join(gone).exists(), "{gone}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
