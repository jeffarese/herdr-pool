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
pub(super) fn override_present(key: &OsStr) -> bool {
    let Some(name) = key.to_str() else { return true };
    matches!(
        name,
        "CI" | "ENV"
            | "BASH_ENV"
            | "VIRTUAL_ENV"
            | "CONDA_PREFIX"
            | "CC"
            | "CXX"
            | "CFLAGS"
            | "CXXFLAGS"
            | "LDFLAGS"
            | "MAKEFLAGS"
            | "MAKEFILES"
            | "MFLAGS"
            | "GIT_DIR"
            | "GIT_WORK_TREE"
            | "GIT_INDEX_FILE"
            | "GIT_OBJECT_DIRECTORY"
            | "GIT_ALTERNATE_OBJECT_DIRECTORIES"
    ) || [
        "CARGO_", "RUST", "NODE_", "NPM_", "npm_", "YARN_", "PNPM_", "BUN_", "PYTHON", "PYTEST_", "RUFF_", "GOFLAGS",
        "GOENV", "GOOS", "GOARCH", "GOWORK", "GOPATH", "GOROOT", "CGO_", "LD_", "DYLD_",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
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
            assert!(override_present(key.as_ref()), "{key}");
        }
    }
}
