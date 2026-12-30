//! herdr-pool: your machines as one pool for coding agents and test runs.
//!
//! herdr-core (`hc`) runs the terminals, carries them between machines and
//! routes agents' reports to whoever started them. This adds the decisions hc
//! leaves to you: which machine has room, getting the code there, and
//! bringing the work back.

#[macro_use]
mod error;
pub mod activity;
mod args;
mod capabilities;
pub mod capacity;
mod config;
pub mod context;
mod discover;
#[cfg(unix)]
mod exec;
mod fleet;
mod git;
mod go;
mod hc;
mod jobs;
mod memory;
mod mirror;
mod onboard;
mod out;
mod panel;
#[cfg(unix)]
mod phone;
mod placement;
pub mod policy;
mod pool;
mod prepare;
pub mod readiness;
mod repos;
mod shards;
pub mod sharing;
#[cfg(test)]
mod sharing_tests;
#[cfg_attr(windows, path = "windows/signal.rs")]
mod signal;
#[cfg(windows)]
mod windows;
mod windows_peer;
mod state;
mod sync;
mod transfer;
mod trust;
mod ui;
#[cfg(unix)]
mod wrappers;

/// A command: its name, its arguments, what it does.
type Command = (&'static str, &'static str, &'static str);

/// The commands, grouped the way work goes.
const GROUPS: &[(&str, &[Command])] = &[
    (
        "Start work",
        &[
            ("run", "<prog> [task]", "start an agent or a command where there is room"),
            ("go", "-- <agent> [args...]", "your terminal's claude, agp or codex, there and back"),
            #[cfg(unix)]
            ("exec", "-- <cmd> [args...]", "run a check from a shared agent worktree"),
            ("test", "[-- cmd]", "one test suite split across machines"),
            ("each", "-- <cmd>", "a command on every machine"),
            #[cfg(unix)]
            ("phone", "-- <cmd>", "a command here, on a free Android phone if any"),
        ],
    ),
    (
        "Follow it",
        &[
            ("ls", "[--all]", "job addresses, checks and earlier results"),
            ("wait", "[job...]", "until jobs stop working"),
            ("diff", "<job>", "its changes so far"),
            ("cat", "<job> <path>", "a file from its work tree"),
        ],
    ),
    (
        "Bring it back",
        &[
            ("pull", "<job>", "collect branch pool/<job> and optionally apply it"),
            #[cfg(unix)]
            ("results", "[operation]", "list held check results or save one as a patch"),
            ("rm", "<job...>", "end it and give its tree back"),
            ("gc", "", "clean up finished work"),
        ],
    ),
    (
        "Machines",
        &[
            ("panel", "[--once]", "see work, edit roles, pause starts and set limits"),
            ("init", "[--share]", "connect machines and choose agent hosts and helpers"),
            ("capabilities", "[--tui]", "compare tools, devices and free resources"),
            ("status", "", "work, free slots, CPU and memory on each computer"),
            ("add", "[ssh-target]", "add a machine (no target: pick from those found)"),
            ("doctor", "[--fix]", "check tools, agent logins and helper connections"),
            ("refresh", "", "refresh login PATHs and agent host templates"),
            ("repos", "[rm [repo]]", "list or remove retained copies of repositories"),
            ("skill", "[install]", "print the agent skill or install it for your agents"),
        ],
    ),
];

fn usage() -> String {
    let pretty = ui::pretty();
    let width = GROUPS.iter().flat_map(|(_, cmds)| cmds.iter()).map(|(c, a, _)| c.len() + 1 + a.len()).max().unwrap_or(0);
    let mut out = match pretty {
        true => format!(
            "\n{}  {}\n",
            ui::paint(ui::Tone::Badge, " herdr-pool "),
            ui::dim("one pool for coding agents and test runs on herdr-core")
        ),
        false => "herdr-pool (hp)  one pool for coding agents and test runs on herdr-core\n".into(),
    };
    for (group, cmds) in GROUPS {
        out += &format!("\n{}\n", if pretty { ui::bold(group) } else { group.to_string() });
        for (cmd, args, what) in *cmds {
            let call = format!("{cmd} {args}");
            let shown = match pretty {
                true => format!("{} {}", ui::accent(cmd), ui::dim(args)),
                false => call.clone(),
            };
            out += &format!("  {shown}{}  {what}\n", " ".repeat(width.saturating_sub(call.len())));
        }
    }
    out += "\nRun hp help sharing to use one agent login with compute helpers.\n";
    let foot = "hp <command> --help  ·  help config  ·  --skill  ·  hp is short for herdr-pool";
    out += &format!("{}\n", if pretty { ui::dim(foot) } else { foot.to_string() });
    if !config::path().exists() {
        let new = "New here? hp init sets the pool up.";
        out += &match pretty {
            true => format!("{} {}\n", ui::accent(ui::g().arrow), ui::bold(new)),
            false => format!("{new}\n"),
        };
    }
    out
}

fn main() {
    signal::guard();
    let cli = || {
        let argv: Vec<String> = std::env::args().skip(1).collect();
        dispatch(&argv)
    };
    #[cfg(unix)]
    let result = wrappers::enter().unwrap_or_else(cli);
    #[cfg(windows)]
    let result = cli();
    let code = match result {
        Ok(code) => code,
        Err(e) => {
            ui::restore();
            match (e.msg.is_empty(), ui::live()) {
                (true, _) => ui::abandon(&ui::dim("Stopped here")),
                (false, true) => {
                    ui::abandon(&ui::bad("Stopped"));
                    ui::error(&e.msg);
                }
                (false, false) => eprintln!("herdr-pool: {e}"),
            }
            e.code
        }
    };
    std::process::exit(code);
}

fn dispatch(argv: &[String]) -> error::Result<i32> {
    let (cmd, rest) = match argv.split_first() {
        Some((c, r)) => (c.as_str(), r),
        None => {
            print!("{}", usage());
            return Ok(0);
        }
    };
    match cmd {
        #[cfg(unix)]
        "__wrappers" => wrappers::command(rest),
        #[cfg(windows)]
        "__win-host" => windows::host(),
        #[cfg(windows)]
        "exec" | "results" | "__wrappers" | "__local" => fail!("automatic check forwarding requires a Unix agent host. Use run or test on Windows"),
        "__prepare" => prepare::command(rest),
        #[cfg(unix)]
        "__local" => exec::supervise_local(rest),
        "__activity" => activity::command(rest),
        "__sharing-check" => sharing::check_here(rest),
        "init" => onboard::init(rest),
        "panel" => panel::run(rest),
        "capabilities" => capabilities::command(rest),
        "status" | "st" => fleet::status(rest),
        "run" => jobs::run(rest),
        "go" => go::go(rest),
        #[cfg(unix)]
        "exec" => exec::command(rest),
        #[cfg(unix)]
        "results" => exec::results(rest),
        "ls" | "list" => jobs::ls(rest),
        "wait" => jobs::wait(rest),
        "diff" => jobs::diff(rest),
        "cat" => jobs::cat(rest),
        "pull" => jobs::pull(rest),
        "rm" => jobs::rm(rest),
        "gc" => jobs::gc(rest),
        "test" => shards::test(rest),
        "each" => fleet::each(rest),
        #[cfg(unix)]
        "phone" => phone::command(rest),
        #[cfg(windows)]
        "phone" => fail!("hp phone needs macOS, Linux or WSL. Use hp test --require android on Windows"),
        "add" => onboard::add(rest),
        "refresh" | "setup" => fleet::refresh(rest),
        "doctor" => fleet::doctor(rest),
        "skill" => fleet::skill(rest),
        "repos" => repos::repos(rest),
        "--skill" => {
            println!("{}", fleet::skill_body());
            Ok(0)
        }
        "help" if rest.first().map(String::as_str) == Some("config") => {
            println!("{}", config::HELP);
            Ok(0)
        }
        "help" if rest.first().map(String::as_str) == Some("sharing") => {
            println!("{}", sharing::WALKTHROUGH);
            Ok(0)
        }
        "help" | "--help" | "-h" => {
            print!("{}", usage());
            Ok(0)
        }
        "--version" | "-V" => {
            println!("herdr-pool {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        other => Err(error::Error::usage(format!("unknown command {other:?}; see hp help"))),
    }
}
