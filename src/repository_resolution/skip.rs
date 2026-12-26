//! Keeps repository lookups away from the path prefixes a Host's
//! `skip-repository-lookup-under` lists, without touching anything below them.
//!
//! A path that is lexically under a prefix is skipped with no IO at all. Any
//! other path is walked first, because a symlink, a worktree's `.git` file or a
//! repository's configuration can lead Git into a prefix. Each step reads only
//! locations already known to be outside every prefix. That IO runs in bounded
//! children, never in this process (see the module's lookup contract).
use super::bounded_command_output;
use crate::path_key::filesystem_key;
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf},
    process::{Command, Output},
    time::Instant,
};

/// Absolute path prefixes, matched by whole components.
#[derive(Debug, Clone, Default)]
pub struct SkipPrefixes(Vec<Vec<OsString>>);

impl SkipPrefixes {
    pub fn new(prefixes: &[String]) -> Result<Self> {
        prefixes
            .iter()
            .map(|prefix| {
                let path = Path::new(prefix);
                ensure!(
                    path.is_absolute() && !path.components().any(|c| c == Component::ParentDir),
                    "{prefix:?} must be an absolute path without `..`"
                );
                Ok(key(path))
            })
            .collect::<Result<_>>()
            .map(Self)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn covers(&self, path: &Path) -> bool {
        let path = key(path);
        self.0.iter().any(|prefix| path.starts_with(prefix))
    }

    /// Whether `path` as written passes through a prefix. No IO.
    pub(super) fn covers_as_written(&self, path: &Path) -> bool {
        !self.is_empty()
            && std::path::absolute(path)
                .is_ok_and(|path| steps(&path).iter().any(|(step, _)| self.covers(step)))
    }
}

/// Comparison key. macOS volumes ignore case and normalization by default, and
/// expose the root's directories a second time under `/System/Volumes/Data`.
fn key(path: &Path) -> Vec<OsString> {
    let mut parts: Vec<OsString> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) if cfg!(target_os = "macos") => {
                Some(filesystem_key(&part.to_string_lossy()).into())
            }
            Component::Normal(part) => Some(part.to_owned()),
            _ => None,
        })
        .collect();
    if cfg!(target_os = "macos")
        && parts.starts_with(&["system", "volumes", "data"].map(Into::into))
    {
        parts.drain(..3);
    }
    parts
}

/// Every location resolving absolute `path` visits when none is a symlink, with
/// the part of `path` still to resolve after it.
fn steps(path: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut current = PathBuf::from("/");
    let mut components = path.components();
    let mut steps = Vec::new();
    while let Some(component) = components.next() {
        match component {
            Component::Normal(part) => {
                current.push(part);
                steps.push((current.clone(), components.as_path().to_owned()));
            }
            Component::ParentDir => {
                current.pop();
            }
            _ => {}
        }
    }
    steps
}

// Prints the index and target of the first symlink among its arguments.
const FIRST_LINK: &str = r#"
i=0
for p in "$@"; do
    if [ -L "$p" ]; then
        echo "$i"
        exec readlink "$p"
    fi
    i=$((i + 1))
done
"#;

// The arguments are a physical workspace and its ancestors, nearest first.
// Prints the index of the first one Git would accept as a repository, and
// whether it is bare. `-L` is tested first: `-e` alone follows a symlink.
const DISCOVER: &str = r#"
present() { [ -L "$1" ] || [ -e "$1" ]; }
repository() {
    present "$1/HEAD" || return 1
    present "$1/commondir" && return 0
    present "$1/objects" && present "$1/refs"
}
[ -d "$1" ] || exit 0
i=0
for d in "$@"; do
    d=${d%/}
    if [ -L "$d/.git" ] || [ -f "$d/.git" ] || repository "$d/.git"; then
        echo "$i git"
        exit 0
    fi
    if repository "$d"; then
        echo "$i bare"
        exit 0
    fi
    i=$((i + 1))
done
"#;

const READ_FILE: &str = r#"if [ -f "$1" ]; then exec head -c 65536 "$1"; fi"#;

pub(super) struct Guard<'a> {
    pub skip: &'a SkipPrefixes,
    pub deadline: Instant,
}

impl Guard<'_> {
    /// Whether looking up `workspace` with Git would enter a prefix. An error
    /// means that could not be established, so Git must not run.
    pub fn leads_into_prefix(&self, workspace: &str) -> Result<bool> {
        if self.skip.is_empty() {
            return Ok(false);
        }
        Ok(self
            .outside(&std::path::absolute(workspace)?)
            .context("checking where a workspace leads")?
            .is_none())
    }

    /// `Some` when every location Git reads is outside the prefixes.
    fn outside(&self, workspace: &Path) -> Result<Option<()>> {
        let Some(workspace) = self.resolve(workspace)? else {
            return Ok(None);
        };
        let levels: Vec<&Path> = workspace.ancestors().collect();
        let found = self.sh(DISCOVER, &levels)?;
        let found = String::from_utf8_lossy(&found);
        let Some((index, kind)) = found.trim_end().split_once(' ') else {
            return Ok(Some(()));
        };
        let level = levels[index.parse::<usize>()?];
        let entry = if kind == "bare" {
            level.to_owned()
        } else {
            level.join(".git")
        };
        let Some(entry) = self.resolve(&entry)? else {
            return Ok(None);
        };
        // A linked worktree or submodule points elsewhere with a `.git` file.
        let git_dir = match self.pointer(&entry, "gitdir:")? {
            Some(target) => match self.resolve(&level.join(target))? {
                Some(git_dir) => git_dir,
                None => return Ok(None),
            },
            None => entry,
        };
        let Some(common_file) = self.resolve(&git_dir.join("commondir"))? else {
            return Ok(None);
        };
        let common_dir = match self.pointer(&common_file, "")? {
            Some(target) => match self.resolve(&git_dir.join(target))? {
                Some(common_dir) => common_dir,
                None => return Ok(None),
            },
            None => git_dir.clone(),
        };
        let mut configs = Vec::new();
        for (path, is_config) in [
            (git_dir.join("HEAD"), false),
            (common_dir.join("objects"), false),
            (common_dir.join("refs"), false),
            (common_dir.join("config"), true),
            (git_dir.join("config.worktree"), true),
        ] {
            match self.resolve(&path)? {
                Some(path) if is_config => configs.push(path),
                Some(_) => {}
                None => return Ok(None),
            }
        }
        self.configs_stay_outside(configs, &git_dir)
    }

    /// Follow `core.worktree` and every include, whatever its condition.
    fn configs_stay_outside(
        &self,
        mut pending: Vec<PathBuf>,
        git_dir: &Path,
    ) -> Result<Option<()>> {
        let mut seen = BTreeSet::new();
        while let Some(config) = pending.pop() {
            if !seen.insert(config.clone()) {
                continue;
            }
            let mut command = Command::new("git");
            // `-C /`: Git discovers a repository even to read a named file.
            command
                .args(["-C", "/", "config", "--file"])
                .arg(&config)
                .args(["--no-includes", "--type=path", "-z", "--get-regexp"])
                .arg(r"^(core\.worktree|include\.path|includeif\..*\.path)$")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("LC_ALL", "C");
            let output = self.run(command)?;
            // Exit 1: no such key, or no such file.
            if output.status.code() == Some(1) {
                continue;
            }
            ensure!(
                output.status.success(),
                "reading repository configuration failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            for entry in output.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
                let split = entry.iter().position(|b| *b == b'\n');
                let (name, value) = entry.split_at(split.unwrap_or(entry.len()));
                let value = Path::new(OsStr::from_bytes(value.get(1..).unwrap_or_default()));
                let is_worktree = name == b"core.worktree";
                let base = if is_worktree {
                    git_dir
                } else {
                    config.parent().unwrap_or(Path::new("/"))
                };
                match self.resolve(&base.join(value))? {
                    Some(_) if is_worktree => {}
                    Some(path) => pending.push(path),
                    None => return Ok(None),
                }
            }
        }
        Ok(Some(()))
    }

    /// The physical location of an absolute path, or `None` as soon as it would
    /// enter a prefix. Missing components resolve to themselves.
    fn resolve(&self, path: &Path) -> Result<Option<PathBuf>> {
        let mut path = path.to_owned();
        for _ in 0..40 {
            let steps = steps(&path);
            if steps.iter().any(|(step, _)| self.skip.covers(step)) {
                return Ok(None);
            }
            let locations: Vec<&Path> = steps.iter().map(|(step, _)| step.as_path()).collect();
            let output = self.sh(FIRST_LINK, &locations)?;
            let Some(split) = output.iter().position(|b| *b == b'\n') else {
                // `steps` applied each `..` to a location with no symlink in it.
                let mut physical = PathBuf::from("/");
                for component in path.components() {
                    match component {
                        Component::Normal(part) => physical.push(part),
                        Component::ParentDir => {
                            physical.pop();
                        }
                        _ => {}
                    }
                }
                return Ok(Some(physical));
            };
            let index: usize = std::str::from_utf8(&output[..split])?.parse()?;
            let (link, rest) = &steps[index];
            let target = OsString::from_vec(trim_newline(&output[split + 1..]).to_vec());
            ensure!(!target.is_empty(), "unreadable symlink");
            path = link
                .parent()
                .expect("a step is below the root")
                .join(target)
                .join(rest);
        }
        bail!("too many levels of symbolic links")
    }

    /// The path a small Git pointer file holds, or `None` if it is not a file.
    fn pointer(&self, file: &Path, label: &str) -> Result<Option<PathBuf>> {
        let content = self.sh(READ_FILE, &[file])?;
        let Some(value) = trim_newline(&content).strip_prefix(label.as_bytes()) else {
            return Ok(None);
        };
        let value = value.trim_ascii_start();
        Ok((!value.is_empty()).then(|| OsStr::from_bytes(value).into()))
    }

    fn sh(&self, script: &str, args: &[&Path]) -> Result<Vec<u8>> {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script, "repository-skip-guard"])
            .args(args)
            .env("LC_ALL", "C");
        let output = self.run(command)?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output.stdout)
    }

    fn run(&self, command: Command) -> Result<Output> {
        bounded_command_output(
            command,
            self.deadline.saturating_duration_since(Instant::now()),
        )
    }
}

fn trim_newline(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_match_whole_components_as_written() {
        let skip = SkipPrefixes::new(&["/mnt/external/".into()]).unwrap();
        for path in [
            "/mnt/external",
            "/mnt/external/repo",
            "/mnt/./external//repo",
            "/mnt/other/../external/repo",
            "/mnt/external/../other",
        ] {
            assert!(skip.covers_as_written(Path::new(path)), "{path}");
        }
        for path in ["/mnt", "/mnt/external-2/repo", "/home/mnt/external"] {
            assert!(!skip.covers_as_written(Path::new(path)), "{path}");
        }
        assert_eq!(
            skip.covers_as_written(Path::new("/MNT/External/repo")),
            cfg!(target_os = "macos")
        );
        assert_eq!(
            skip.covers_as_written(Path::new("/System/Volumes/Data/mnt/external/repo")),
            cfg!(target_os = "macos")
        );
        assert!(!SkipPrefixes::default().covers_as_written(Path::new("/mnt")));
        for invalid in ["", "relative", "~/external", "/mnt/../external"] {
            assert!(SkipPrefixes::new(&[invalid.into()]).is_err(), "{invalid}");
        }
    }
}
