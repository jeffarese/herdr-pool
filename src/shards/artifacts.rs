//! Explicit files from a new directory in each shard. The process must
//! have exited and the lane must still own its tree while we collect them.
use crate::args::Args;
use crate::context;
use crate::error::{Error, Result};
use crate::git::git_env;
use crate::hc::{Env, Hc};
use crate::pool::Machine;
use std::collections::BTreeSet;
use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_FILE: usize = 4 << 20;
const MAX_RUN: usize = 128 << 20;
const SHELL: &str = concat!(
    include_str!("../readiness/python.sh"),
    r#"
exec 2>/dev/null
hp_find_python || exit 1
exec "$hp_python" -I -S -c "$@" </dev/null
"#
);
const SCRIPT: &str = include_str!("artifact.py");

pub(super) struct Artifacts {
    files: BTreeSet<String>,
    pub directory: PathBuf,
    bytes: Mutex<usize>,
}

impl Artifacts {
    pub fn parse(args: &Args, run: &str) -> Result<Option<Self>> {
        let mut files = BTreeSet::new();
        let mut seen = BTreeSet::new();
        for name in args.values("artifact") {
            if !context::output_file(name)
                || name.len() > 120
                || !name.as_bytes()[0].is_ascii_alphanumeric()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                || !seen.insert(name.to_ascii_lowercase())
                || files.len() >= 8
            {
                return Err(Error::usage("use up to eight distinct --artifact filenames without paths or private settings"));
            }
            files.insert(name.to_owned());
        }
        let dest = args.value("artifacts-dir");
        if files.is_empty() {
            if dest.is_some() {
                return Err(Error::usage(
                    "--artifacts-dir needs at least one --artifact",
                ));
            }
            return Ok(None);
        }
        let directory = match dest {
            Some(path) => std::env::current_dir()?.join(path),
            None => std::env::temp_dir().join(format!("herdr-pool-{run}")),
        };
        Ok(Some(Self {
            files,
            directory,
            bytes: Mutex::new(0),
        }))
    }

    pub fn create(&self) -> Result<()> {
        create_dir(&self.directory)
            .map_err(|e| {
                Error::new(format!(
                    "choose a new, writable directory for --artifacts-dir ({e})"
                ))
            })
    }

    pub fn collect(
        &self,
        hc: &mut Hc,
        m: &Machine,
        env: &Env,
        repo: &Path,
        shard: usize,
        remote: &Folder,
    ) -> Result<()> {
        let local = self.directory.join(shard.to_string());
        create_dir(&local)?;
        let mut missing = Vec::new();
        for name in &self.files {
            // Validate and digest the entire file before creating any result.
            let reply = hc.sh(
                m.on.as_deref(),
                SHELL,
                &[
                    SCRIPT,
                    &remote.path,
                    &remote.identity,
                    name,
                    &MAX_FILE.to_string(),
                ],
                env,
                15.0,
            )?;
            let Some((digest, data)) = reply.stdout.split_at_checked(41).filter(|(d, data)| {
                reply.ok() && !reply.truncated && d[40] == b'\n' && data.len() <= MAX_FILE
            }) else {
                missing.push(name.as_str());
                continue;
            };
            let hash = git_env(repo, &["hash-object", "--stdin"], &[], Some(data))?;
            if hash.as_bytes() != &digest[..40] {
                fail!("artifact verification failed")
            }
            {
                let mut bytes = self.bytes.lock().unwrap();
                if *bytes + data.len() > MAX_RUN {
                    fail!("artifacts exceed 128 MiB for this test run");
                }
                *bytes += data.len();
            }
            let mut options = OpenOptions::new();
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options.write(true).create_new(true).open(local.join(name))?;
            file.write_all(data)?;
            file.sync_all()?;
        }
        if !missing.is_empty() {
            fail!(
                "missing, unsafe or oversized artifact(s) {}",
                missing.join(", ")
            );
        }
        Ok(())
    }
}

pub(super) struct Folder {
    pub path: String,
    identity: String,
}

impl Folder {
    pub fn prepare(hc: &mut Hc, m: &Machine, env: &Env, tree: &str) -> Result<Self> {
        let path = format!("{tree}/.hp-artifacts-{}", context::new_id()?);
        let reply = hc.sh(m.on.as_deref(), SHELL, &[SCRIPT, &path], env, 10.0)?;
        if !reply.ok()
            || reply.truncated
            || reply.stdout.is_empty()
            || reply.stdout.len() > 80
            || !reply
                .stdout
                .iter()
                .all(|b| b.is_ascii_digit() || *b == b':')
        {
            fail!("could not prepare an isolated artifact directory (requires Python 3)");
        }
        let identity = String::from_utf8(reply.stdout).expect("ASCII directory stamp");
        Ok(Self { path, identity })
    }
}

fn create_dir(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    return DirBuilder::new().mode(0o700).create(path);
    #[cfg(windows)]
    DirBuilder::new().create(path)
}
