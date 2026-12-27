//! This is an allowlist, not a command-line parser. In particular a repo
//! setting, an executable bit or a successful tool probe cannot add verbs.
use std::ffi::OsStr;

pub(super) const NAMES: &[&str] = &["cargo", "go", "pytest", "make", "npm", "pnpm", "yarn", "bun", "tsc", "ruff"];

pub(super) fn approved(argv: &[String]) -> bool {
    let Some((name, args)) = argv.split_first() else { return false };
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match (name.as_str(), args.as_slice()) {
        ("cargo", ["test" | "check" | "clippy" | "build", flags @ ..]) => flags.iter().all(|flag| {
            matches!(
                *flag,
                "--quiet"
                    | "-q"
                    | "--locked"
                    | "--offline"
                    | "--frozen"
                    | "--workspace"
                    | "--all-features"
                    | "--no-default-features"
                    | "--all-targets"
                    | "--lib"
                    | "--tests"
                    | "--release"
            )
        }),
        ("go", ["test" | "vet" | "build"] | ["test" | "vet" | "build", "." | "./..."]) => true,
        ("pytest", flags) => flags.iter().all(|flag| matches!(*flag, "-q" | "-v" | "-x" | "--quiet" | "--verbose")),
        ("make", ["test" | "check" | "lint" | "typecheck" | "build"]) => true,
        (
            "npm" | "pnpm" | "yarn" | "bun",
            ["test"] | ["run", "test" | "lint" | "typecheck" | "type-check" | "build"],
        ) => true,
        ("pnpm" | "yarn" | "bun", ["lint" | "typecheck" | "type-check"]) => true,
        ("tsc", ["--noEmit"]) | ("ruff", ["check"] | ["check", "."]) => true,
        _ => false,
    }
}

/// The helper gets only its HOME and PATH. Don't silently discard common
/// execution overrides. Inspect names only, never log or copy their values.
pub(super) fn override_present(program: &str, key: &OsStr) -> bool {
    let Some(name) = key.to_str() else { return true };
    if matches!(
        name,
        "NODE_DISABLE_COMPILE_CACHE" | "NODE_COMPILE_CACHE" | "YARN_CACHE_FOLDER" | "BUN_INSTALL_CACHE_DIR"
            | "RUFF_CACHE_DIR" | "PYTHONPYCACHEPREFIX" | "PYTHONDONTWRITEBYTECODE"
    ) || name.eq_ignore_ascii_case("npm_config_cache") {
        return false;
    }
    let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| name.starts_with(prefix));
    if matches!(
        name,
        "CI" | "ENV" | "BASH_ENV" | "GIT_DIR" | "GIT_WORK_TREE" | "GIT_INDEX_FILE" | "GIT_OBJECT_DIRECTORY"
            | "GIT_ALTERNATE_OBJECT_DIRECTORIES"
    ) || starts(&["LD_", "DYLD_"]) {
        return true;
    }
    let compiler = matches!(name, "CC" | "CXX" | "CFLAGS" | "CXXFLAGS" | "LDFLAGS");
    match program {
        "cargo" => compiler || starts(&["CARGO_", "RUST"]),
        "go" => compiler || starts(&["GOFLAGS", "GOENV", "GOOS", "GOARCH", "GOWORK", "GOPATH", "GOROOT", "CGO_"]),
        "make" => compiler || matches!(name, "MAKEFLAGS" | "MAKEFILES" | "MFLAGS"),
        "pytest" | "ruff" => {
            matches!(name, "VIRTUAL_ENV" | "CONDA_PREFIX")
                || name.starts_with("PYTHON")
                || name.starts_with(if program == "pytest" { "PYTEST_" } else { "RUFF_" })
        }
        "npm" | "pnpm" | "yarn" | "bun" | "tsc" => {
            name.starts_with("NODE_")
                || (program != "tsc" && starts(&["NPM_", "npm_"]))
                || (program == "yarn" && name.starts_with("YARN_"))
                || (program == "pnpm" && name.starts_with("PNPM_"))
                || (program == "bun" && name.starts_with("BUN_"))
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepts(words: &str) -> bool {
        approved(&words.split(' ').map(str::to_string).collect::<Vec<_>>())
    }

    #[test]
    fn exact_program_verb_and_flags_only() {
        for command in [
            "cargo test --locked -q",
            "cargo check --workspace",
            "cargo clippy --all-targets",
            "cargo build",
            "go test ./...",
            "go vet .",
            "pytest",
            "pytest -q",
            "make test",
            "npm run lint",
            "npm test",
            "pnpm typecheck",
            "yarn run type-check",
            "bun test",
            "tsc --noEmit",
            "ruff check .",
        ] {
            assert!(accepts(command), "{command}");
            assert!(NAMES.contains(&command.split(' ').next().unwrap()));
        }
        for command in [
            "npm install",
            "npm run deploy",
            "pnpm exec lint",
            "npm test --watch",
            "npm test -- --token=private",
            "cargo test --config",
            "cargo test -p package",
            "cargo check --manifest-path ../Cargo.toml",
            "cargo run",
            "cargo test -- --nocapture",
            "go test -exec=anything",
            "go test ../pkg",
            "make -f other",
            "make install",
            "./pytest",
            "pytest --pdb",
            "pytest /tmp/test.py",
            "ruff check --fix",
            "tsc --watch",
            "python -m pytest",
            "sh -c test",
            "custom test",
            "npm run test:login",
            "pytest ",
            "cargo test\n",
        ] {
            assert!(!accepts(command), "{command}");
        }
    }

    #[test]
    fn overrides_are_local() {
        for key in [
            "RUSTFLAGS",
            "CARGO_TARGET_DIR",
            "NODE_OPTIONS",
            "npm_config_prefix",
            "PYTHONPATH",
            "DYLD_INSERT_LIBRARIES",
            "GOFLAGS",
            "BASH_ENV",
            "VIRTUAL_ENV",
            "GIT_DIR",
            "LD_PRELOAD",
            "PYTEST_ADDOPTS",
        ] {
            assert!(NAMES.iter().any(|name| override_present(name, key.as_ref())), "{key}");
        }
        for program in NAMES {
            for key in ["NODE_DISABLE_COMPILE_CACHE", "npm_config_cache", "NPM_CONFIG_CACHE", "YARN_CACHE_FOLDER"] {
                assert!(!override_present(program, key.as_ref()), "{key} for {program}");
            }
        }
        assert!(override_present("cargo", "RUSTFLAGS".as_ref()));
        assert!(!override_present("cargo", "NODE_OPTIONS".as_ref()));
        assert!(override_present("npm", "NODE_OPTIONS".as_ref()));
        assert!(!override_present("npm", "RUSTFLAGS".as_ref()));
        assert!(!override_present("pytest", "CARGO_TARGET_DIR".as_ref()));
    }
}
