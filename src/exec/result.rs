//! Return a check exactly once. The helper owns an immutable Git result
//! until installation succeeds or a person saves it separately by ID.
mod install;
mod recovery;
#[cfg(test)]
mod tests;

use super::admit::Snapshot;
use super::tree::Tree;
use super::{reconnect, Call, Project};
use crate::error::Result;
use crate::git::git;
use crate::hc::Hc;
use crate::{context, signal, sync};
pub(super) use install::baseline;
pub(crate) use recovery::command;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Empty string for absence, otherwise executable mode and Git blob ID.
/// Helper stamps also record ctime to distinguish identical rebuilds.
pub(super) type Files = BTreeMap<String, String>;

const TRANSFER: &str = "the result transfer was interrupted";
const UNSAFE: &str = "the result contains an unsafe path or link";
const CHANGED: &str = "the agent tree changed during the check";
const OUTPUT: &str = "a build output changed during the check";
const INSTALL: &str = "the changes could not be installed safely";
const OWNER: &str = "the original tree lease could not be verified";
type Return<T> = std::result::Result<T, &'static str>;

/// Explicit exec can also receive arbitrary project commands. Keep common
/// producers here on the host unless the repository declares the outputs.
/// A wrapper must still approve the program and arguments independently.
pub(crate) fn build(args: &[String]) -> bool {
    let Some((exe, args)) = args.split_first() else { return false };
    let program = crate::readiness::basename(exe);
    let words = || args.iter().take_while(|a| *a != "--").map(String::as_str);
    let verb = words().find(|w| !w.starts_with(['-', '+'])).unwrap_or_default();
    match program {
        "make" | "gmake" | "ninja" => !matches!(verb, "test" | "check" | "lint" | "typecheck"),
        "gcc" | "g++" | "cc" | "c++" | "clang" | "clang++" | "rustc" | "javac" | "esbuild" | "rollup" | "webpack" => {
            true
        }
        "tsc" => !args
            .iter()
            .enumerate()
            .any(|(i, a)| a == "--noEmit" && args.get(i + 1).is_none_or(|value| value != "false")),
        "go" if verb == "test" => words().any(|a| a == "-c" || a == "-o" || a.starts_with("-o=")),
        // Xcode defaults to building even without an explicit action.
        "xcodebuild" => true,
        "xcrun" => words().any(|w| w == "xcodebuild"),
        "gradle" | "gradlew" if words().any(|a| {
            let task = a.rsplit(':').next().unwrap_or_default();
            ["assemble", "bundle", "package", "publish", "install", "compile", "build"]
                .iter()
                .any(|verb| task.strip_prefix(verb).is_some_and(|s| s.is_empty() || s.starts_with(char::is_uppercase)))
        }) => true,
        "cmake" => words().any(|a| a == "--build" || a == "--install"),
        "python" | "python3" => args.starts_with(&["-m".into(), "build".into()]),
        "cargo" | "go" | "swift" | "dotnet" | "npm" | "pnpm" | "bun" | "yarn" | "npx" | "vite" | "next" | "gradle"
        | "gradlew" | "mvn" | "mvnw" | "turbo" | "nx" | "bazel" | "deno" => words().any(|a| {
            matches!(a, "b" | "build" | "compile" | "assemble" | "package" | "publish" | "pack" | "install")
                || a.starts_with("build:")
                || a.ends_with(":build")
        }),
        _ => false,
    }
}

fn oid(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|c| c.is_ascii_hexdigit())
}

/// A declaration for one build is not permission to send another
/// build's requested destination. Command paths are relative to cwd,
/// declarations to the repository root.
pub(super) fn covers(args: &[String], cwd: &str, declared: &std::collections::BTreeSet<String>) -> bool {
    if declared.is_empty() {
        return false;
    }
    let mut args = args.iter().skip(1).map(String::as_str);
    while let Some(word) = args.next() {
        let (flag, inline) = match word.split_once('=') {
            Some((key, value)) => (key, Some(value)),
            None if word.starts_with("-o") && word.len() > 2 => ("-o", Some(&word[2..])),
            None => (word, None),
        };
        let directory = match flag {
            "-o" | "--output" | "--out" | "--out-file" | "--outFile" | "--outfile" | "--output-file" => false,
            "--out-dir" | "--outDir" | "--outdir" | "--target-dir" | "--output-path" => true,
            _ => continue,
        };
        let Some(value) = inline.or_else(|| args.next()) else { return false };
        let name = value.strip_prefix("./").unwrap_or(value).trim_end_matches('/');
        if !context::relative_file(name) {
            return false;
        }
        let path = Path::new(cwd).join(name);
        if !declared.iter().any(|output| {
            let file = Path::new(output);
            if directory {
                file != path && file.starts_with(&path)
            } else {
                file == path
            }
        }) {
            return false;
        }
    }
    true
}

fn valid(files: &Files) -> bool {
    files.iter().all(|(name, stamp)| {
        context::output_file(name)
            && (stamp.is_empty()
                || stamp.rsplit_once(':').is_some_and(|(blob, time)| {
                    time.parse::<i64>().is_ok()
                        && matches!(blob.split_once(':'), Some(("100644" | "100755", id)) if oid(id))
                }))
    })
}

struct Scratch {
    path: PathBuf,
    retain: bool,
}

impl Scratch {
    fn new(parent: &Path) -> Result<Self> {
        let path = parent.join(format!(".result-{}", context::new_id()?));
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self { path, retain: false })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.retain {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    tree: String,
    size: u64,
    digest: String,
}

/// Each range is read from the same private file. Never follow a link
/// substituted for a transfer, even on a later chunk.
const RANGE: &str = concat!(
    include_str!("../readiness/python.sh"),
    r#"
set -e
hp_find_python || exit 1
exec /usr/bin/env -i HOME="$HOME" PATH="$PATH" "$hp_python" -I -S -c '
import os, stat, sys
root, job, offset, count = sys.argv[1:]
if root == "~" or root.startswith("~/"):
    root = os.environ["HOME"] + root[1:]
parent = os.open(os.path.join(root, "tmp"), os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
name = "result-" + job + ".patch"
if offset == "clean":
    try:
        os.unlink(name, dir_fd=parent)
    except FileNotFoundError:
        pass
else:
    fd = os.open(name, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW, dir_fd=parent)
    with os.fdopen(fd, "rb") as f:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_nlink != 1:
            sys.exit(1)
        f.seek(int(offset))
        sys.stdout.buffer.write(f.read(int(count)))
' "$@"
"#
);

impl Tree<'_> {
    fn request(&self, hc: &mut Hc, mode: &str, files: &Files) -> Result<String> {
        if !valid(files)
            || !oid(self.sha)
            || !context::is_id(self.op)
            || self.name != format!("check-{}", self.op)
            || !crate::repos::is_key(self.key)
            || self.slot == 0
        {
            fail!("invalid check record");
        }
        let declarations = serde_json::to_string(files).map_err(|_| crate::error::Error::new(UNSAFE))?;
        let args = [
            self.m.root(),
            self.key,
            &self.slot.to_string(),
            &self.name,
            self.sha,
            mode,
            include_str!("result.py"),
            &declarations,
        ];
        sync::check_result(hc, self.m, &args, &self.env)
    }

    pub(super) fn before(&self, hc: &mut Hc, host: &Files) -> Result<Files> {
        // Only the names travel. A private host artifact is never an input.
        let names = host.keys().map(|name| (name.clone(), String::new())).collect();
        let reply = self.request(hc, "before", &names)?;
        let before: Files = serde_json::from_str(&reply).map_err(|_| crate::error::Error::new(UNSAFE))?;
        if !valid(&before) || !before.keys().eq(host.keys()) {
            fail!("{UNSAFE}");
        }
        Ok(before)
    }

    fn download(&self, hc: &mut Hc, patch: &Path, manifest: &Manifest) -> Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(patch)?;
        let mut offset = 0;
        while offset < manifest.size {
            let count = (manifest.size - offset).min((sync::CHUNK_MB as u64) << 20);
            let args = [self.m.root(), &self.name, &offset.to_string(), &count.to_string()];
            let out = hc.sh(self.m.on.as_deref(), RANGE, &args, &self.env, 30.0)?;
            if signal::stopped() || !out.ok() || out.truncated || out.stdout.len() as u64 != count {
                fail!("{TRANSFER}");
            }
            file.write_all(&out.stdout)?;
            offset += count;
        }
        file.sync_all()?;
        let file = patch.to_str().ok_or(TRANSFER)?;
        if git(patch.parent().ok_or(TRANSFER)?, &["hash-object", "--no-filters", "--", file])? != manifest.digest {
            fail!("{TRANSFER}");
        }
        Ok(())
    }

    fn receive(&self, hc: &mut Hc, patch: &Path) -> Return<Option<String>> {
        let result = (|| {
            let reply = self.request(hc, "patch", &self.outputs).map_err(|_| TRANSFER)?;
            match reply.trim() {
                "{}" => return Ok(None),
                r#"{"unsafe":true}"# => return Err(UNSAFE),
                _ => {}
            }
            let manifest: Manifest = serde_json::from_str(&reply).map_err(|_| TRANSFER)?;
            if !oid(&manifest.tree) || !oid(&manifest.digest) || manifest.size == 0 {
                return Err(TRANSFER);
            }
            self.download(hc, patch, &manifest).map_err(|_| TRANSFER)?;
            Ok(Some(manifest.tree))
        })();
        if result != Ok(None) {
            let clean = |hc: &mut Hc| -> Result<()> {
                let args = [self.m.root(), &self.name, "clean", "0"];
                if !hc.sh(self.m.on.as_deref(), RANGE, &args, &self.env, 3.0)?.ok() {
                    fail!("{TRANSFER}");
                }
                Ok(())
            };
            let _ = clean(hc).or_else(|_| reconnect().and_then(|mut link| clean(&mut link)));
        }
        result
    }

    /// True only when the agent tree received a nonempty result.
    pub(super) fn collect(&self, call: &Call, project: &Project, snap: &Snapshot) -> Return<bool> {
        let attempt = || -> Return<bool> {
            let mut hc = Hc::with_timeout(Duration::from_secs(30)).map_err(|_| TRANSFER)?;
            self.verify(&mut hc, call).map_err(|_| OWNER)?;
            let mut scratch = Scratch::new(&project.mirror).map_err(|_| INSTALL)?;
            let patch = scratch.path.join("changes.patch");
            let Some(tree) = self.receive(&mut hc, &patch)? else { return Ok(false) };
            let check = || {
                call.revalidate(project).map_err(|_| OWNER)?;
                self.verify(&mut hc, call).map_err(|_| OWNER)
            };
            install::apply(project, snap, &mut scratch, &tree, check)?;
            Ok(true)
        };
        let result = attempt();
        if result.is_err() {
            let mark = || {
                reconnect().and_then(|mut hc| {
                    sync::update(&mut hc, self.m, self.key, self.slot, &self.name, |l| {
                        if let Some(check) = &mut l.check {
                            check.pending = true;
                        }
                    })
                })
            };
            let _ = mark().or_else(|_| mark());
        }
        self.cleanup(result.is_err());
        result
    }
}
