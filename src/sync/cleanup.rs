//! A lease can expire while a destructive machine.exec is still in flight.
//! Register a one-use directory on the worker *before* checking the lease.
//! Every new lease, after its CAS, cancels pending cleanups for its paths.
//! On the worker rename and rmdir race on the same empty directory. If
//! rename wins, the new lease must see the active cleanup or its completion.
//! Keep the directories outside everything DELETE, SWEEP and DROP remove.

use super::{leases, run, Doc, Lease, ALL_COPIES, CLOSED};
use crate::error::{Error, Result};
use crate::hc::{Env, Hc};
use crate::pool::Machine;

pub(super) enum Target {
    Tree(u32),
    Copy,
    All,
}

impl Target {
    fn current(&self, doc: &Doc, key: &str, owner: &Lease) -> bool {
        let closed = |key| doc.trees.get(key).and_then(|s| s.get(CLOSED)).and_then(Option::as_ref) == Some(owner);
        match self {
            Self::Tree(slot) => doc.held(key, *slot) == Some(owner),
            Self::Copy => closed(key) && doc.trees[key].iter().all(|(s, l)| s == CLOSED || l.is_none()),
            Self::All => closed(ALL_COPIES) && doc.trees.iter().all(|(k, s)| k == ALL_COPIES || s.is_empty()),
        }
    }
}

const ARM: &str = r#"umask 077
mkdir -p "$root"
guard=$(mktemp -d "$root/.herdr-pool.pending:$3:XXXXXXXXXXXX")
printf '%s' "${guard##*:}"
"#;

const ENTER: &str = r#"pending="$root/.herdr-pool.pending:$3:$4"
running="$root/.herdr-pool.running:$3:$4"
if ! mv "$pending" "$running" 2>/dev/null; then
  echo "The checkout changed during cleanup. Kept the newer work." >&2
  exit 1
fi
trap 'rmdir "$running"' EXIT
shift 4
set -- "$root" "$key" "$@"
"#;

// Expand the second set of globs only after the pending ones have been
// revoked. Match both slot and job name: a job's refs can outlive its slot.
const PROTECT: &str = r#"if [ -d "$root" ]; then
  [ -r "$root" ] && [ -x "$root" ] || exit 1
  for phase in pending running; do
    prefix="$root/.herdr-pool.$phase"
    for guard in "$prefix:all:"???????????? "$prefix:copy:$key:"???????????? \
      "$prefix:tree:$key:$3:"*":"???????????? "$prefix:tree:$key:"*":$4:"????????????; do
      [ -d "$guard" ] || continue
      if [ "$phase" = running ]; then
        echo "Cleanup may still be running on this worker. Try again after it finishes." >&2
        echo "If cleanup was interrupted, confirm it has stopped before removing this empty directory on the worker:" >&2
        printf '%s\n' "$guard" >&2
        exit 1
      fi
      rmdir "$guard" 2>/dev/null || [ ! -d "$guard" ] || exit 1
    done
  done
fi
printf ready
"#;

pub(super) fn protect(hc: &mut Hc, m: &Machine, key: &str, slot: u32, job: &str) -> Result<()> {
    let args = [m.root(), key, &slot.to_string(), job];
    if run(hc, m, PROTECT, &args, &Env::new(), 2.0)? != "ready" {
        fail!("could not confirm the checkout is safe to reuse");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn guarded(
    hc: &mut Hc,
    m: &Machine,
    target: Target,
    owner: &Lease,
    body: &str,
    args: &[&str],
    env: &Env,
    timeout: f64,
) -> Result<String> {
    let key = args[1];
    let scope = match target {
        Target::Tree(slot) => format!("tree:{key}:{slot}:{}", owner.job.trim_start_matches('-')),
        Target::Copy => format!("copy:{key}"),
        Target::All => "all".to_owned(),
    };
    if scope.contains('/') {
        fail!("invalid cleanup target");
    }
    let token = run(hc, m, ARM, &[m.root(), key, &scope], env, 2.0)?;
    if token.len() != 12 || !token.bytes().all(|b| b.is_ascii_alphanumeric()) {
        fail!("could not register cleanup on the worker");
    }
    let mut params = vec![m.root(), key, &scope, &token];
    let current = leases(hc, m).map(|(doc, _)| target.current(&doc, key, owner));
    if !matches!(current, Ok(true)) {
        let _ = run(hc, m, r#"rmdir "$root/.herdr-pool.pending:$3:$4""#, &params, env, 2.0);
        current?;
        return Err(Error::new("The checkout changed during cleanup. Kept the newer work."));
    }
    params.extend_from_slice(&args[2..]);
    run(hc, m, &format!("{ENTER}{body}"), &params, env, timeout).map_err(|e| {
        e.context("Could not confirm cleanup. Check herdr-pool repos and herdr-pool ls --all before trying again")
    })
}
