//! Only the supervisor is a terminal. The PTY never handles command
//! bytes. Idempotent range reads fit in a single bounded machine.exec.
use super::tree::Tree;
use crate::activity::{Outcome, Reason};
use crate::error::Result;
use crate::hc::{Env, Hc};
use crate::pool::Machine;
use serde::Deserialize;
use std::io::{self, Write};

const SUPERVISOR: &str = include_str!("supervise.py");
const START: &str = concat!(include_str!("../readiness/python.sh"), r#"
hp_find_python || exit 127
exec /usr/bin/env -i HOME="$HOME" PATH="$PATH" "$hp_python" -I -S -c "$@""#);
const BLOCK: usize = 512 * 1024;

fn argv(m: &Machine, op: &str, action: &str) -> Vec<String> {
    ["/bin/sh", "-c", START, "herdr-pool", SUPERVISOR, action, m.root(), op].into_iter().map(str::to_string).collect()
}

fn request(hc: &mut Hc, m: &Machine, args: &[String], env: &Env) -> Result<Vec<u8>> {
    let reply = hc.exec(m.on.as_deref(), args, None, env, None, 3.0)?;
    if !reply.ok() || reply.truncated || !reply.stderr.is_empty() {
        fail!("check transfer failed");
    }
    Ok(reply.stdout)
}

pub(crate) fn clean(hc: &mut Hc, m: &Machine, op: &str, env: &Env) -> Result<()> {
    if !crate::context::is_id(op) {
        fail!("invalid check id");
    }
    request(hc, m, &argv(m, op, "clean"), env).map(|_| ())
}

impl Tree<'_> {
    pub(super) fn program(&self, action: &str, relative: &str, command: &[String]) -> Vec<String> {
        let mut args = argv(self.m, self.op, action);
        args.extend([self.key.into(), self.slot.to_string(), relative.into()]);
        args.extend_from_slice(command);
        args
    }

    pub(super) fn stage(&self, hc: &mut Hc, relative: &str, program: &str) -> std::result::Result<(), Reason> {
        let args = self.program("stage", relative, &[program.into()]);
        let reply = hc.exec(self.m.on.as_deref(), &args, None, &self.env, None, 3.0).map_err(|_| {
            if hc.disconnected() { Reason::LostReply } else { Reason::MissingTool }
        })?;
        // The helper's PATH may have changed since the readiness probe.
        // The guarded launcher exits 127 before Python receives any code.
        if reply.code == Some(127) {
            return Err(Reason::MissingPython);
        }
        if !reply.ok() || reply.truncated || !reply.stderr.is_empty() || reply.stdout != b"ready\n" {
            return Err(Reason::MissingTool);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Exit(i32),
    Signal(i32),
    Cancelled(i32),
    Denied(i32),
    Missing(i32),
}

impl Status {
    fn outcome(self) -> Result<Outcome> {
        match self {
            Self::Exit(n @ 0..=255) | Self::Denied(n @ 126) | Self::Missing(n @ 127) => Ok(Outcome::Exit(n)),
            Self::Signal(n @ 1..=64) => Ok(Outcome::Signal(n)),
            Self::Cancelled(125) => Ok(Outcome::Cancelled),
            _ => Err("invalid check result".into()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    sizes: [u64; 2],
    count: [usize; 2],
    status: Option<Status>,
}

#[derive(Default)]
pub(super) struct Cursor {
    offsets: [u64; 2],
    sizes: [u64; 2],
}

pub(super) struct Frame {
    data: Vec<u8>,
    start: usize,
    header: Header,
}

impl Cursor {
    pub fn read(&self, hc: &mut Hc, tree: &Tree, stop: bool) -> Result<Frame> {
        let mut args = argv(tree.m, tree.op, "read");
        args.extend(self.offsets.map(|n| n.to_string()));
        args.push(if stop { "cancel" } else { "renew" }.into());
        self.decode(request(hc, tree.m, &args, &tree.env)?)
    }

    fn decode(&self, data: Vec<u8>) -> Result<Frame> {
        let end = data.iter().take(512).position(|b| *b == b'\n').ok_or("missing stream header")?;
        let header: Header = serde_json::from_slice(&data[..end]).map_err(|_| "invalid stream header")?;
        let start = end + 1;
        for i in 0..2 {
            let size = header.sizes[i];
            if size < self.sizes[i]
                || size < self.offsets[i]
                || header.count[i] as u64 != (size - self.offsets[i]).min(BLOCK as u64)
            {
                fail!("invalid check stream range");
            }
        }
        if data.len() != start + header.count.iter().sum::<usize>() {
            fail!("incomplete check streams");
        }
        Ok(Frame { data, start, header })
    }

    pub fn more(&self) -> bool {
        self.offsets != self.sizes
    }

    /// Never retry a write to the user's streams, even on a broken pipe.
    pub fn forward(&mut self, frame: Frame) -> Result<Option<Outcome>> {
        let Frame { data, start, header } = frame;
        let (out, err) = data[start..].split_at(header.count[0]);
        let mut stdout = io::stdout().lock();
        let mut stderr = io::stderr().lock();
        stdout.write_all(out)?;
        stdout.flush()?;
        stderr.write_all(err)?;
        stderr.flush()?;
        self.sizes = header.sizes;
        self.offsets[0] += out.len() as u64;
        self.offsets[1] += err.len() as u64;
        if self.more() {
            return Ok(None);
        }
        header.status.map(Status::outcome).transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_bad_frames_before_emitting_any_bytes() {
        let c = Cursor::default();
        for bytes in [
            b"{\"sizes\":[3,1],\"count\":[3,1]}\nab".as_slice(),
            b"{\"sizes\":[3,1],\"count\":[3,1]}\n12345",
            b"{\"sizes\":[3,1],\"count\":[4,0]}\n1234",
            b"{\"sizes\":[3,1],\"count\":[18446744073709551615,1]}\n1234",
        ] {
            assert!(c.decode(bytes.to_vec()).is_err());
        }
        assert!(c.decode(b"{\"sizes\":[3,1],\"count\":[3,1]}\n\0\xff\n\xfe".to_vec()).is_ok());
    }
}
