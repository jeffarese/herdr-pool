use super::*;

#[test]
fn producers_need_declared_outputs() {
    for argv in [
        "cargo build --release",
        "/usr/bin/make",
        "go build ./...",
        "go test -c",
        "go test -o test-bin ./...",
        "npm run build:bundle",
        "yarn build",
        "./gradlew assemble",
        "./gradlew :app:assembleDebug",
        "gradle bundleRelease",
        "xcodebuild -scheme Sample",
        "xcrun --sdk iphoneos xcodebuild archive",
        "tsc",
        "tsc --noEmit false",
        "pnpm -r build",
        "python3 -m build",
    ] {
        assert!(build(&argv.split(' ').map(String::from).collect::<Vec<_>>()), "{argv}");
    }
    for argv in ["npm test", "cargo test -- build", "go test ./...", "make check", "pnpm lint", "tsc --noEmit", "./gradlew :app:testDebugUnitTest"] {
        assert!(!build(&argv.split(' ').map(String::from).collect::<Vec<_>>()), "{argv}");
    }
}

#[test]
fn unsafe_and_private_artifacts_are_rejected() {
    for name in [
        "/tmp/out",
        "a/../out",
        "./out",
        "a//b",
        "foo/.GIT/config",
        "a\\b",
        ".env",
        ".aws/config",
        ".codex/auth.json",
        ".herdr-pool/report",
    ] {
        let rules = format!("outputs = ['{name}']");
        let parsed: context::RepoRules = toml::from_str(&rules).unwrap();
        assert!(!valid(&parsed.outputs.into_iter().map(|n| (n, String::new())).collect()), "{name}");
    }
    assert!(valid(&Files::from([("dist/a b[1].js".into(), String::new())])));
}

#[test]
fn match_explicit_output_arguments_to_the_repo_root() {
    let outputs = ["packages/web/dist/index.js".to_string()].into();
    let covered = |args: &str| covers(&args.split(' ').map(String::from).collect::<Vec<_>>(), "packages/web", &outputs);
    assert!(covered("tsc --outDir dist"));
    assert!(covered("esbuild --outfile=./dist/index.js"));
    assert!(covered("cc -odist/index.js"));
    for args in [
        "go build -o other",
        "cc -oother",
        "tsc --outDir dis",
        "tsc --outDir /dist",
        "go build -o ../dist/index.js",
        "tsc --outFile",
    ] {
        assert!(!covered(args), "{args}");
    }
}
