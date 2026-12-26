//! `skip-repository-lookup-under`: listed prefixes are never entered, directly
//! or through anything that leads there, and placement survives a skip.
//! Commands run as child processes so a recording `git` can be put on `PATH`.
use crate::common;

use agent_sessions::{
    archive::Archive,
    fleet::{
        DEFAULT_REMOTE_BIN, FleetConfig, FleetPull, FleetStats, HostConfig, pull_hosts,
        summary_lines,
    },
    render::resolved_projects,
    repository_resolution::{Fact, Lookup},
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

const BIN: &str = env!("CARGO_BIN_EXE_agent-sessions");
const ORIGIN: &str = "https://github.com/example-org/infrastructure.git";

fn git(path: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn repository(path: &Path) {
    fs::create_dir_all(path).unwrap();
    git(path, &["init"]);
    git(path, &["commit", "--allow-empty", "-m", "initial"]);
    git(path, &["remote", "add", "origin", ORIGIN]);
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    /// `external/` stands in for the removable volume. A `git` that records
    /// every invocation before running the real one is first on `PATH`.
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let fixture = Self { _tmp: tmp, root };
        repository(&fixture.path("external/repo"));
        repository(&fixture.path("local/repo"));
        let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("git"))
            .find(|path| path.is_file())
            .unwrap();
        fs::create_dir(fixture.path("bin")).unwrap();
        fs::write(
            fixture.path("bin/git"),
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
                fixture.path("git.log").display(),
                real.display()
            ),
        )
        .unwrap();
        fs::set_permissions(fixture.path("bin/git"), fs::Permissions::from_mode(0o755)).unwrap();
        fixture
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn run(&self, args: &[&str]) -> Output {
        let home = self.path("home");
        fs::create_dir_all(&home).unwrap();
        let path = std::env::var("PATH").unwrap();
        let output = Command::new(BIN)
            .args(args)
            .env("HOME", home)
            .env("PATH", format!("{}:{path}", self.path("bin").display()))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    /// Every Git invocation since the last call.
    fn git_log(&self) -> String {
        let log = fs::read_to_string(self.path("git.log")).unwrap_or_default();
        let _ = fs::remove_file(self.path("git.log"));
        log
    }

    fn lookup(&self, paths: &[&Path], extra: &[&str]) -> BTreeMap<String, Result<Lookup, String>> {
        let paths = serde_json::to_string(paths).unwrap();
        let mut args = vec!["resolve-repository", "--paths-json", &paths];
        args.extend(extra);
        serde_json::from_slice(&self.run(&args).stdout).unwrap()
    }

    fn external(&self) -> String {
        self.path("external").to_str().unwrap().into()
    }

    /// A Claude Session recorded in `cwd`; repeated calls grow it.
    fn session(&self, number: u8, cwd: &Path) {
        let folder = self.path("store/project");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join(format!("{}.jsonl", id(number)));
        let mut body = fs::read_to_string(&file).unwrap_or_default();
        body.push_str(&format!(
            "{}\n",
            json!({"type":"user","sessionId":id(number),"cwd":cwd,"gitBranch":"main","timestamp":"2026-03-05T09:12:00Z","message":{"role":"user","content":"Fix the bug"}})
        ));
        fs::write(file, body).unwrap();
    }

    fn configure(&self, skip: &[String]) {
        let mut config = String::from("[[host]]\nname = \"studio\"\n");
        config += &format!("claude-root = {:?}\n", self.path("store"));
        // An explicit `t3-root` without a Store fails, so `pull` moves HOME instead.
        for source in ["codex", "pi", "cursor", "agy", "chatgpt"] {
            config += &format!("{source}-root = {:?}\n", self.path("no-store"));
        }
        if !skip.is_empty() {
            config += &format!("skip-repository-lookup-under = {skip:?}\n");
        }
        fs::create_dir_all(self.path("archive")).unwrap();
        fs::write(self.path("archive/config.toml"), config).unwrap();
    }

    fn pull(&self) -> Output {
        self.run(&["pull", "--archive", self.path("archive").to_str().unwrap()])
    }

    fn archive(&self) -> Archive {
        Archive::open(&self.path("archive")).unwrap()
    }

    fn fact(&self, number: u8) -> Option<Fact> {
        let rows = self.archive().db().unwrap().sessions_with_dialog().unwrap();
        rows.into_iter()
            .find(|row| row.native_id == id(number))
            .expect("Session is captured")
            .repository_resolution
    }
}

fn id(number: u8) -> String {
    format!(
        "{number}{number}{number}{number}{number}{number}{number}{number}-1111-4111-8111-111111111111"
    )
}

#[test]
fn pull_never_enters_a_listed_prefix_and_reports_one_count() {
    let f = Fixture::new();
    symlink(f.path("external/repo"), f.path("link")).unwrap();
    git(
        &f.path("external/repo"),
        &[
            "worktree",
            "add",
            "-b",
            "w",
            f.path("tree").to_str().unwrap(),
        ],
    );
    let external = f.path("external/repo");
    f.session(1, &external);
    f.session(2, &external);
    f.session(3, &f.path("link"));
    f.session(4, &f.path("tree"));
    f.session(5, &f.path("local/repo"));
    f.configure(&[f.external()]);
    // Entering the prefix would now fail visibly instead of answering.
    fs::set_permissions(f.path("external"), fs::Permissions::from_mode(0o000)).unwrap();

    for _ in 0..2 {
        let output = f.pull();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout.contains("failed 0 · retry-later 0 · skipped 3 (skip-repository-lookup-under)"),
            "{stdout}"
        );
        assert!(!stdout.contains("repository units failed"), "{stdout}");
        assert!(!stderr.contains("retry later"), "{stderr}");
        assert!(!stderr.contains(&f.external()), "{stderr}");
        let log = f.git_log();
        for untouched in [external.as_path(), &f.path("link"), &f.path("tree")] {
            assert!(!log.contains(untouched.to_str().unwrap()), "{log}");
        }
    }
    let projects = resolved_projects(&f.archive()).unwrap();
    let mut names: Vec<_> = projects.values().map(|p| p.as_deref().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(names, ["infrastructure", "link", "repo", "repo", "tree"]);
    for number in 1..=4 {
        assert_eq!(f.fact(number), None, "a skip observes nothing");
    }

    // Without the setting the same Sessions resolve, with no native change.
    fs::set_permissions(f.path("external"), fs::Permissions::from_mode(0o755)).unwrap();
    f.configure(&[]);
    let stdout = f.pull().stdout;
    assert!(!String::from_utf8_lossy(&stdout).contains("skipped"));
    assert!(f.git_log().contains(external.to_str().unwrap()));
    assert!(
        resolved_projects(&f.archive())
            .unwrap()
            .values()
            .all(|p| p.as_deref() == Some("infrastructure"))
    );
}

#[test]
fn a_skip_keeps_every_earlier_placement() {
    let f = Fixture::new();
    let plain = f.path("external/plain");
    fs::create_dir(&plain).unwrap();
    f.session(1, &f.path("external/repo"));
    f.session(2, &plain);
    f.session(3, &f.path("external/gone"));
    f.configure(&[]);
    f.pull();
    let facts = [1, 2, 3].map(|n| f.fact(n).unwrap());
    assert_eq!(facts[0].lookup, Lookup::Resolved(ORIGIN.into()));
    assert_eq!(facts[1].lookup, Lookup::Path);
    assert!(facts[2].unresolved);
    let placements = resolved_projects(&f.archive()).unwrap();

    // Later revisions, a new Session at the resolved path, and an unmounted volume.
    f.configure(&[f.external()]);
    for (number, path) in [(1, "repo"), (2, "plain"), (3, "gone"), (4, "repo")] {
        f.session(number, &f.path("external").join(path));
    }
    fs::rename(f.path("external"), f.path("unmounted")).unwrap();
    f.git_log();
    let stdout = f.pull().stdout;
    let stdout = String::from_utf8_lossy(&stdout);
    assert!(
        stdout.contains("skipped 2 (skip-repository-lookup-under)"),
        "{stdout}"
    );
    assert_eq!(f.git_log(), "");
    assert_eq!(f.fact(2).unwrap(), facts[1]);
    assert_eq!(f.fact(3).unwrap(), facts[2]);
    for number in [1, 4] {
        assert_eq!(f.fact(number).unwrap().lookup, facts[0].lookup);
    }
    let after = resolved_projects(&f.archive()).unwrap();
    for (session, project) in placements {
        assert_eq!(after[&session], project);
    }
}

#[test]
fn anything_leading_into_a_prefix_is_skipped() {
    let f = Fixture::new();
    let external = f.path("external/repo");
    let local = |name: &str| {
        let path = f.path(name);
        repository(&path);
        path
    };
    let mut paths = vec![external.clone(), f.path("local/../external/repo")];

    symlink("external", f.path("volume")).unwrap();
    symlink("volume/repo", f.path("chain")).unwrap();
    paths.extend([f.path("chain"), f.path("volume/../local/repo")]);

    let below = f.path("linked-git/below");
    fs::create_dir_all(&below).unwrap();
    symlink(external.join(".git"), f.path("linked-git/.git")).unwrap();
    paths.push(below);

    fs::create_dir(f.path("pointer")).unwrap();
    fs::write(f.path("pointer/.git"), "gitdir: ../external/repo/.git\n").unwrap();
    paths.push(f.path("pointer"));

    let common = local("common");
    fs::write(
        common.join(".git/commondir"),
        external.join(".git").to_str().unwrap(),
    )
    .unwrap();
    paths.push(common);

    let objects = local("objects");
    fs::remove_dir_all(objects.join(".git/objects")).unwrap();
    symlink(external.join(".git/objects"), objects.join(".git/objects")).unwrap();
    paths.push(objects);

    let worktree = local("worktree");
    git(
        &worktree,
        &["config", "core.worktree", external.to_str().unwrap()],
    );
    paths.push(worktree);

    let include = local("include");
    fs::write(
        f.path("nested.config"),
        format!(
            "[includeIf \"gitdir:/never\"]\n\tpath = {:?}\n",
            external.join("config")
        ),
    )
    .unwrap();
    git(&include, &["config", "include.path", "../../nested.config"]);
    paths.push(include);

    let paths: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    for (path, answer) in f.lookup(&paths, &["--skip-under", &f.external()]) {
        assert_eq!(answer, Ok(Lookup::Skipped), "{path}");
    }
    let log = f.git_log();
    assert!(!log.contains("rev-parse"), "{log}");
    assert!(!log.contains(&f.external()), "{log}");
}

#[test]
fn unlisted_paths_answer_the_same_with_and_without_the_setting() {
    let f = Fixture::new();
    let repo = f.path("local/repo");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "w",
            f.path("tree").to_str().unwrap(),
        ],
    );
    fs::create_dir_all(repo.join("sub/dir")).unwrap();
    symlink(&repo, f.path("link")).unwrap();
    fs::create_dir(f.path("plain")).unwrap();
    git(&f.root, &["clone", "--bare", "local/repo", "bare.git"]);
    // An invalid `.git` directory does not end Git's discovery.
    fs::create_dir_all(repo.join("sub/.git")).unwrap();
    fs::create_dir_all(f.path("external-2")).unwrap();
    let paths = [
        "local/repo",
        "tree",
        "local/repo/sub/dir",
        "link",
        "plain",
        "bare.git",
        "gone",
        "external-2",
    ]
    .map(|path| f.path(path));
    let paths = paths.each_ref().map(PathBuf::as_path);
    let before = f.lookup(&paths, &[]);
    assert_eq!(f.lookup(&paths, &["--skip-under", &f.external()]), before);
    let answer = |path: &str| before[f.path(path).to_str().unwrap()].clone();
    for path in ["local/repo", "tree", "local/repo/sub/dir", "link"] {
        assert_eq!(answer(path), Ok(Lookup::Resolved(ORIGIN.into())), "{path}");
    }
    assert_eq!(answer("plain"), Ok(Lookup::Path));
    assert_eq!(answer("gone"), Ok(Lookup::Missing));

    // A listed path costs no budget, so exhaustion cannot make it retry-later.
    let external = f.path("external/repo");
    let answers = f.lookup(
        &[&repo, &external],
        &["--budget-ms", "0", "--skip-under", &f.external()],
    );
    assert!(answers[repo.to_str().unwrap()].is_err());
    assert_eq!(answers[external.to_str().unwrap()], Ok(Lookup::Skipped));
}

fn pull_remote(f: &Fixture, remote: &common::fake_remote::FakeRemote) -> FleetStats {
    let missing = Some(f.path("no-store"));
    let host = HostConfig {
        ssh: Some("fake".into()),
        claude_root: Some(f.path("store")),
        codex_root: missing.clone(),
        pi_root: missing.clone(),
        cursor_root: missing.clone(),
        agy_root: missing.clone(),
        chatgpt_root: missing,
        skip_repository_lookup_under: vec![f.external()],
        ..HostConfig::localhost("remote".into())
    };
    pull_hosts(
        &f.archive(),
        std::slice::from_ref(&host),
        &FleetPull {
            transport: remote,
            local_binary: Path::new(BIN),
            full_source: None,
        },
    )
    .unwrap()
}

#[test]
fn an_ssh_host_applies_its_prefixes_after_an_older_binary_is_replaced() {
    let f = Fixture::new();
    f.session(1, &f.path("external/repo"));
    f.session(2, &f.path("local/repo"));
    let remote = common::fake_remote::FakeRemote::reachable();
    remote.install(
        DEFAULT_REMOTE_BIN,
        "#!/bin/sh\necho 'agent-sessions 0.4.8 (0123456789ab)'\n",
    );
    let fleet = pull_remote(&f, &remote);
    assert!(!fleet.failed());
    let summary = summary_lines(&fleet, 1).join("\n");
    assert!(
        summary.contains("skipped 1 (skip-repository-lookup-under)"),
        "{summary}"
    );
    let calls = remote.calls();
    let copied = calls.iter().position(|c| c.starts_with("copy")).unwrap();
    let lookup = calls
        .iter()
        .position(|c| c.contains(" resolve-repository "))
        .unwrap();
    assert!(copied < lookup, "{calls:?}");
    assert_eq!(f.fact(1), None);
    assert_eq!(f.fact(2).unwrap().lookup, Lookup::Resolved(ORIGIN.into()));
}

#[test]
fn an_older_remote_that_cannot_be_replaced_says_so_and_looks_nothing_up() {
    let f = Fixture::new();
    f.session(1, &f.path("external/repo"));
    let (platform, _) = common::fake_remote::foreign_platform();
    let remote = common::fake_remote::FakeRemote::reachable().with_uname(platform);
    remote.install(
        DEFAULT_REMOTE_BIN,
        "#!/bin/sh\necho 'agent-sessions 0.4.8 (0123456789ab)'\n",
    );
    let fleet = pull_remote(&f, &remote);
    assert_eq!(remote.calls().len(), 1, "only the version probe");
    let error = fleet.totals.sources[0].error.as_deref().unwrap();
    assert!(
        error.contains("cannot be trusted to honour skip-repository-lookup-under"),
        "{error}"
    );
}

#[test]
fn prefixes_must_be_absolute() {
    let config = |prefix: &str| {
        FleetConfig::parse(&format!(
            "[[host]]\nname = \"studio\"\nskip-repository-lookup-under = [{prefix:?}]\n"
        ))
    };
    assert_eq!(
        config("/mnt/external").unwrap().hosts[0].skip_repository_lookup_under,
        ["/mnt/external"]
    );
    let error = format!("{:#}", config("~/external").unwrap_err());
    assert!(
        error.contains("studio") && error.contains("absolute"),
        "{error}"
    );
}
