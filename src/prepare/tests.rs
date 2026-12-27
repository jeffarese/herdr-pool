use super::route::Plan;
use crate::activity::Reason;
use crate::context::{new_id, RepoRules, Repository};
use crate::git::{git, Repo};
use crate::readiness::{Arch, Connection, Os, Report};
use std::collections::BTreeMap;
use std::fs;
use std::time::Instant;

fn source() -> (Repo, String, Repository) {
    let root = std::env::temp_dir().join(format!("pool-prerequisites-{}", new_id().unwrap()));
    fs::create_dir_all(root.join("inputs")).unwrap();
    git(&root, &["init", "-q"]).unwrap();
    for file in ["inputs/[value]", "inputs/other", "package-lock.json"] {
        fs::write(root.join(file), "data").unwrap();
    }
    std::os::unix::fs::symlink("other", root.join("inputs/link")).unwrap();
    git(&root, &["add", "-f", "."]).unwrap();
    let sha = git(&root, &["write-tree"]).unwrap();
    let repo = Repo { root, key: "orchard".into(), origin: None, names: vec![] };
    let settings =
        Repository { key: repo.key.clone(), fresh: false, setup: None, setup_when: None, rules: RepoRules::default() };
    (repo, sha, settings)
}

#[test]
fn command_and_setup_tools_are_checked_for_each_snapshot() {
    let (repo, sha, mut settings) = source();
    settings.rules.local_commands.insert("make".into());
    assert!(matches!(Plan::new(&repo, &sha, &settings, Some("./bin/make")), Err(Reason::LocalOnly)));
    let plan = Plan::new(&repo, &sha, &settings, Some("cargo")).unwrap();
    let host = Report {
        core_id: "host".into(),
        connection: Connection::Connected,
        failure: None,
        observed_at: Instant::now(),
        os: Os::Linux,
        arch: Arch::X86_64,
        load: None,
        tools: BTreeMap::new(),
        agents: BTreeMap::new(),
    };
    let mut helper = Report { core_id: "helper".into(), ..host.clone() };
    assert_eq!(plan.compatible(&host, &helper), Err(Reason::MissingPython));
    helper.tools.insert("python3".into(), true);
    for tool in ["git", "sh", "npm", "cargo"] {
        assert_eq!(plan.compatible(&host, &helper), Err(Reason::MissingTool));
        helper.tools.insert(tool.into(), true);
    }
    assert!(plan.compatible(&host, &helper).is_ok());
    helper.tools.remove("npm");
    settings.setup = Some(String::new());
    let skip = Plan::new(&repo, &sha, &settings, Some("cargo")).unwrap();
    assert!(skip.setup.is_none() && skip.compatible(&host, &helper).is_ok());
    helper.arch = Arch::Unknown;
    assert_eq!(skip.compatible(&host, &helper), Err(Reason::Incompatible));
    fs::remove_dir_all(&repo.root).unwrap();
}

#[test]
fn prerequisites_match_literal_regular_files_in_the_pinned_tree() {
    let (repo, sha, mut settings) = source();
    settings.rules.requires = ["inputs/[value]".into(), "inputs/other".into()].into();
    fs::remove_file(repo.root.join("inputs/other")).unwrap();
    assert!(Plan::new(&repo, &sha, &settings, None).is_ok());
    for name in ["inputs", "inputs/*", "inputs/link", "missing"] {
        settings.rules.requires = [name.into()].into();
        assert!(matches!(Plan::new(&repo, &sha, &settings, None), Err(Reason::MissingInput)));
    }
    fs::remove_dir_all(&repo.root).unwrap();
}
