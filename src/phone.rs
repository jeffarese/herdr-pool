//! A free phone for a command that already has its place: this computer, this
//! folder, this terminal. `run` and `test` choose where work goes, and a full
//! computer takes none. A script that is running anyway would then boot an
//! emulator next to an idle phone, which costs that computer more.
use crate::capabilities::{self, Inventory, Requirements};
use crate::capacity::{self, Permit};
use crate::context::JobContext;
use crate::error::{Error, Result};
use crate::hc::{Env, Hc};
use crate::pool::{Machine, World};
use crate::readiness::{self, Cache};
use crate::{args, config, signal};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

const HELP: &str = "hp phone [--api N] [--only] -- <command> [args...]

Runs a command here, on a free Android phone if this computer has one.
The phone is reserved on every computer until the command ends. For scripts
that boot their own emulator: this works on a busy computer too, copies
nothing and keeps stdin, stdout and the folder.

The command reads HERDR_POOL_ANDROID_TARGET:
  android-device     ANDROID_SERIAL is the phone, on the usual adb server
  android-emulator   no phone was free: boot an emulator and use that

  --api N   only a phone with this API level
  --only    exit 75 instead of running the command without a phone

The exit code is that of the command. See docs/capabilities.md.";

const TARGET: &str = "HERDR_POOL_ANDROID_TARGET";
const SERIAL: &str = "HERDR_POOL_ANDROID_SERIAL";
/// sysexits' "try again later", which agp uses for this too.
const NONE_FREE: i32 = 75;

struct Hold {
    host: Machine,
    permit: Permit,
    env: Env,
}

impl Hold {
    /// The first free phone connected here. The error says why there is none.
    fn take(req: &Requirements) -> Result<Hold> {
        let cfg = config::load()?;
        let limit = capabilities::deadline(None);
        let mut hc = Hc::connect_until(&limit)?;
        let world = World::discover(&mut hc, &cfg)?;
        let host = &world.machines[0];
        let mut report = None;
        Cache::default().probe(&[host], &Default::default(), &limit, |_, r| report = Some(r));
        let report = report.ok_or("no readiness report")?;
        let inventory: Inventory = capabilities::inspect(host, req, &report, &limit)?;
        inventory.check(req)?;
        // The scan may have used up most of its time on a busy computer.
        let mut hc = Hc::connect_until(&readiness::deadline())?;
        for key in inventory.androids(req).0 {
            let job = JobContext::new(&world.me.id, host, &cfg.defaults, None)?;
            let Some(mut permit) = capacity::hold_phone(&mut hc, host, &job, &key)? else { continue };
            let sole = permit.claim_everywhere(&mut hc, &world, &key);
            if matches!(sole, Ok(true)) {
                let env = inventory.phone_env(&key).ok_or("reserved phone no longer available")?;
                return Ok(Hold { host: host.clone(), permit, env });
            }
            permit.cancel(&mut hc, host)?;
            sole.map_err(|e| e.context("couldn't check whether another computer uses the phone"))?;
        }
        fail!("every matching phone is in use")
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        // If this fails, whoever looks next sees that our process is gone.
        let _ = Hc::connect_until(&readiness::deadline()).and_then(|mut hc| self.permit.cancel(&mut hc, &self.host));
    }
}

/// Our signals are the command's too. The terminal sends its Ctrl-C to both,
/// so give the command a moment to leave by itself first.
fn wait(child: &mut Child) -> std::io::Result<ExitStatus> {
    let mut passed = 0;
    let mut since: Option<Instant> = None;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if signal::times() > passed {
            let asked = *since.get_or_insert_with(Instant::now);
            if asked.elapsed() > Duration::from_millis(300) {
                passed = signal::times();
                since = None;
                // SAFETY: the child is ours and not yet reaped, so its PID is its own.
                unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn command(argv: &[String]) -> Result<i32> {
    let args = args::parse(argv, &["only"], &["api"], true)?;
    if args.flag("help") {
        println!("{HELP}");
        return Ok(0);
    }
    let Some((program, rest)) = args.rest.split_first() else {
        return Err(Error::usage(HELP));
    };
    let mut cmd = Command::new(program);
    cmd.args(rest);
    // Inside run or test --require android the device is already chosen.
    let given = std::env::var_os(TARGET).is_some_and(|t| t == "android-device") && std::env::var_os(SERIAL).is_some();
    let mut hold = None;
    if !given {
        let req = Requirements::phone(args.value("api"))?;
        // From here a signal must not leave the phone reserved.
        signal::install();
        match Hold::take(&req) {
            Ok(held) => {
                eprintln!("herdr-pool: using a phone (API {})", held.env["HERDR_POOL_ANDROID_API"]);
                // The phone is on the usual server, whatever the script set up for its emulators.
                cmd.env_remove("ANDROID_ADB_SERVER_PORT").env_remove("ADB_SERVER_SOCKET").envs(&held.env);
                hold = Some(held);
            }
            Err(e) if args.flag("only") => return Err(Error { code: NONE_FREE, ..e.context("no free phone") }),
            Err(e) => {
                eprintln!("herdr-pool: no free phone, so an emulator: {e}");
                // Not somebody else's phone by accident.
                cmd.env(TARGET, "android-emulator").env_remove("ANDROID_SERIAL").env_remove(SERIAL);
            }
        }
        if signal::stopped() {
            drop(hold);
            return Err(Error::cancelled());
        }
    }
    let missing = |e: std::io::Error| Error {
        code: if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 },
        msg: format!("{program}: {e}"),
    };
    signal::install();
    let status = cmd.spawn().map_err(missing).and_then(|mut child| Ok(wait(&mut child)?));
    drop(hold);
    use std::os::unix::process::ExitStatusExt;
    let status = status?;
    Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
}
