//! hc waits for every connected peer in terminal.list. A sleeping peer can
//! be missing from the result and still be listed as connected. Switch to
//! independent core snapshots before that partial result could arrive.

use super::World;
use crate::error::{Error, Result};
use crate::hc::{terminal_address, Env, Hc};
use serde_json::{json, Value};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

type Stop<'a> = Option<&'a (dyn Fn() -> bool + Sync)>;

pub(super) fn list(all: bool, stop: Stop<'_>) -> Result<Option<Value>> {
    // This is a fast path only. A slower listing gets the same independent
    // checks as a stalled one, with a separate budget for each peer.
    Hc::probe_until(Duration::from_millis(150), stop, |hc| {
        hc.call("terminal.list", json!({"all": all}))
    })
    .transpose()
    .map_err(Error::from)
}

/// The caller's subscription can include cached facts about other cores.
/// Use only each core's OWN records, including finished jobs. No event
/// stream survives this one-shot read. Never reuse that line for writes.
pub(super) fn collect(world: &mut World, stop: Stop<'_>) -> Result<()> {
    // Starting hc can be slow on a busy laptop. Only a verified remote
    // snapshot starts the shorter deadline for still-silent peers.
    let first_worker = &OnceLock::new();
    std::thread::scope(|s| {
        let probes: Vec<_> = world
            .machines
            .iter_mut()
            .filter(|m| m.reachable())
            .map(|m| {
                s.spawn(move || {
                    let found = match m.on.as_deref() {
                        Some(host) => target(host, &m.id, first_worker, stop),
                        None => local(&m.id, stop),
                    };
                    (m, found)
                })
            })
            .collect();
        for probe in probes {
            let (m, result) = probe.join().map_err(|_| Error::new("could not check running work"))?;
            match result {
                Ok(terminals) => world.terminals.extend(terminals),
                Err(e) if m.on.is_none() => return Err(e.context("cannot check local jobs")),
                Err(_) => {
                    m.state = "unresponsive".into();
                    m.why = Some("No confirmed reply. Workload unknown.".into());
                }
            }
        }
        Ok(())
    })
}

fn connected<'a>(list: &'a Value, on: &str, core: &str) -> Result<&'a Value> {
    list["machines"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m["name"] == on && m["id"] == core && m["state"] == "connected")
        .ok_or_else(|| Error::new("machine changed while checking jobs"))
}

pub(super) fn terminals(list: &Value) -> Result<Vec<Value>> {
    let rows = list["terminals"].as_array().ok_or("missing terminal list")?;
    for row in rows {
        terminal_address(row)?;
    }
    Ok(rows.clone())
}

/// Sample the worker clock after the claim read and before the fresh count.
/// A claim expiring during the count can only make us more conservative.
pub(super) fn current(hc: &mut Hc, on: Option<&str>, core: &str, scoped: bool, all: bool) -> Result<(u64, Vec<Value>)> {
    if !scoped {
        let clock = super::reservation::now(hc, on)?;
        if let Some(list) = list(all, None)? {
            if let Some(host) = on {
                connected(&list, host, core)?;
            }
            return Ok((clock, terminals(&list)?));
        }
    }
    if let Some(host) = on {
        // The reservation's bounded line has already read the worker's
        // document. No need to open a second connection or repeat the read.
        let session = session(hc, host, core)?;
        return remote(hc, host, core, session);
    }
    // events.subscribe needs its own disposable line.
    Ok((super::reservation::now(hc, None)?, local(core, None)?))
}

// machine.exec runs as a child of the target core, in its own session.
// Never ask hc to open a different session based on a caller's environment
// or a stale machine profile. Check the serving PID and core ID as well.
const HERE: &str = r#"
[ "${HC_SESSION:-default}" = "$1" ] || exit 1
p=$(command -v herdr-core 2>/dev/null) || p=$HOME/.local/bin/herdr-core
printf '%s %s\n' "$PPID" "$(/bin/date +%s)"
exec "$p" connect
"#;
const REQUESTS: &[u8] = br#"{"jsonrpc":"2.0","id":1,"method":"server.status","params":{}}
{"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{}}
"#;

const SNAPSHOT_LIMIT: Duration = Duration::from_millis(1500);

fn local(core: &str, stop: Stop<'_>) -> Result<Vec<Value>> {
    Hc::probe_until(SNAPSHOT_LIMIT, stop, |hc| {
        let status = hc.call("server.status", json!({}))?;
        own_terminals(None, core, status, hc.call("events.subscribe", json!({}))?)
    })
    .ok_or("job check timed out")?
}

fn target(host: &str, core: &str, first_worker: &OnceLock<Instant>, stop: Stop<'_>) -> Result<Vec<Value>> {
    let waiting_since = Mutex::new(None);
    let cancel = || {
        let late = |t: &Instant| t.elapsed() >= Duration::from_millis(350);
        stop.is_some_and(|f| f())
            || (first_worker.get().is_some_and(late) && waiting_since.lock().unwrap().as_ref().is_some_and(late))
    };
    let (_, rows) = Hc::probe_until(SNAPSHOT_LIMIT, Some(&cancel), |hc| {
        // machine.list is local. Start measuring the link only once this
        // particular hc process is ready, even if a faster one has replied.
        let session = session(hc, host, core)?;
        *waiting_since.lock().unwrap() = Some(Instant::now());
        hc.doc_get(Some(host), super::reservation::DOC)?;
        // Once the worker answers, allow the full budget for its snapshot.
        *waiting_since.lock().unwrap() = None;
        remote(hc, host, core, session)
    })
    .ok_or("job check timed out")??;
    first_worker.get_or_init(Instant::now);
    Ok(rows)
}

fn session(hc: &mut Hc, host: &str, core: &str) -> Result<String> {
    let machines = hc.call("machine.list", json!({}))?;
    let peer = connected(&machines, host, core)?;
    Ok(peer["session"].as_str().unwrap_or("default").into())
}

fn remote(hc: &mut Hc, host: &str, core: &str, session: String) -> Result<(u64, Vec<Value>)> {
    let args = ["sh".into(), "-c".into(), HERE.into(), "herdr-pool".into(), session];
    let out = hc.exec(Some(host), &args, None, &Env::new(), Some(REQUESTS), 1.0)?;
    if !out.ok() || out.truncated {
        fail!("worker did not return a snapshot");
    }
    let (clock, status, snapshot) = replies(&out.stdout)?;
    Ok((clock, own_terminals(Some(host), core, status, snapshot)?))
}

fn replies(output: &[u8]) -> Result<(u64, Value, Value)> {
    let mut parts = output.splitn(2, |b| *b == b'\n');
    let header = std::str::from_utf8(parts.next().unwrap_or_default()).unwrap_or_default();
    let (pid, clock) = header.split_once(' ').ok_or("missing worker clock")?;
    let clock = super::reservation::seconds(clock)?;
    let rest = parts.next().ok_or("missing worker reply")?;
    let pid = pid.parse::<u64>().ok().filter(|p| *p > 1);
    let mut replies = serde_json::Deserializer::from_slice(rest).into_iter::<Value>();
    let mut read = |id: u64| -> Result<Value> {
        let mut reply = replies.next().and_then(|v| v.ok()).ok_or("incomplete worker snapshot")?;
        if reply["id"] != id || !reply["result"].is_object() {
            fail!("missing worker reply");
        }
        Ok(reply["result"].take())
    };
    let status = read(1)?;
    if pid.is_none() || status["pid"].as_u64() != pid {
        fail!("wrong worker process");
    }
    Ok((clock, status, read(2)?))
}

fn own_terminals(on: Option<&str>, core: &str, status: Value, mut snapshot: Value) -> Result<Vec<Value>> {
    if core.is_empty() || status["core"]["id"] != core || !snapshot["seq"].is_u64() {
        fail!("cannot verify worker snapshot");
    }
    let Value::Array(rows) = snapshot["terminals"].take() else {
        fail!("missing terminal list")
    };
    let mut own = Vec::new();
    for mut row in rows {
        let address = terminal_address(&row)?;
        if address.contains('/') {
            continue;
        }
        if let Some(host) = on {
            row["address"] = format!("{host}/{address}").into();
        }
        own.push(row);
    }
    Ok(own)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::reservation::live_kind;
    use crate::pool::Kind;

    #[test]
    fn verify_worker_before_counting_or_releasing() {
        let wire = b"42 9\n{\"id\":1,\"result\":{\"core\":{\"id\":\"a\"},\"pid\":42}}\n{\"id\":2,\"result\":{\"seq\":3,\"terminals\":[]}}\n";
        let (clock, status, snapshot) = replies(wire).unwrap();
        assert_eq!(clock, 9);
        let mut no_time = wire.to_vec();
        no_time[3] = b'0';
        assert!(replies(&no_time).is_err());
        assert!(own_terminals(Some("studio"), "another", status, snapshot).is_err());
        let mut wrong_pid = wire.to_vec();
        wrong_pid[0] = b'5';
        assert!(replies(&wrong_pid).is_err());
        assert!(replies(&wire[..wire.len() - 3]).is_err());
        let listing = json!({"machines":[{"name":"studio","id":"a","state":"connected"}]});
        assert!(connected(&listing, "studio", "b").is_err());
        assert!(connected(&listing, "other", "a").is_err());
    }

    #[test]
    fn use_only_this_cores_own_records_and_keep_finished_names() {
        let status = json!({"core":{"id":"a"}});
        let snapshot = json!({"seq":7,"terminals":[
            {"state":"live","address":"t1","labels":{},"status":{"state":"working"}},
            {"state":"live","address":"mini/t1","labels":{},"status":{"state":"working"}},
            {"state":"finished","address":"t2","labels":{},"name":"done"}
        ]});
        let rows = own_terminals(Some("studio"), "a", status.clone(), snapshot).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["address"], "studio/t1");
        assert_eq!(live_kind(&rows[0]), Some(Kind::Agent));
        assert_eq!(rows[1]["address"], "studio/t2");
        assert_eq!(rows[1]["name"], "done");
        assert_eq!(live_kind(&rows[1]), None);
        for bad in [
            json!({"seq":8}),
            json!({"terminals":[]}),
            json!({"seq":8,"terminals":[{"address":"t1"}]}),
            json!({"seq":8,"terminals":[{"state":"live","address":"t1"}]}),
        ] {
            if bad.get("seq").is_some() {
                assert!(terminals(&bad).is_err());
            }
            assert!(own_terminals(None, "a", status.clone(), bad).is_err());
        }
    }
}
