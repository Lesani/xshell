use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct GitFile {
    /// The path now (a rename's or copy's destination), as it is: never `old -> new`.
    pub path: String,
    /// A rename's or copy's source (Lesani/xshell#158): a field of its own, so no file name
    /// is ever read as rename syntax.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orig_path: Option<String>,
    pub staged: String,   // single char: "M", "A", "D", "R", "C", " ", "?"
    pub unstaged: String, // single char: "M", "D", " ", "?"
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct GitStatus {
    pub is_repo: bool,
    pub branch: String,
    pub ahead: u32,
    pub behind: u32,
    pub has_upstream: bool,
    pub files: Vec<GitFile>,
}

/// Reads `git status --porcelain=v1 -b -z`. Each entry ends with a NUL and its path stands
/// as it is: no quotes, no escapes (without `-z` git quotes a path with a space, a quote, a
/// backslash or a control character even with `core.quotePath=false`, and the quoted name
/// then found no diff: Lesani/xshell#158). A rename or copy entry is followed by one more
/// field, the original path, kept in [`GitFile::orig_path`].
pub fn parse_porcelain(output: &str) -> GitStatus {
    let mut status = GitStatus {
        is_repo: true,
        branch: String::new(),
        ahead: 0,
        behind: 0,
        has_upstream: false,
        files: vec![],
    };
    let mut entries = output.split('\0');
    while let Some(line) = entries.next() {
        if let Some(rest) = line.strip_prefix("## ") {
            // e.g. "main...origin/main [ahead 1, behind 2]", "main", "HEAD (no branch)"
            let (branch_part, tracking_part) = match rest.find(" [") {
                Some(idx) => (&rest[..idx], &rest[idx + 2..rest.len().saturating_sub(1)]),
                None => (rest, ""),
            };
            let branch_name = branch_part
                .split("...")
                .next()
                .unwrap_or(branch_part)
                .to_string();
            status.branch = branch_name;
            status.has_upstream = branch_part.contains("...");
            for token in tracking_part.split(", ") {
                if let Some(n) = token.strip_prefix("ahead ") {
                    status.ahead = n.parse().unwrap_or(0);
                }
                if let Some(n) = token.strip_prefix("behind ") {
                    status.behind = n.parse().unwrap_or(0);
                }
            }
            continue;
        }
        let bytes = line.as_bytes();
        if bytes.len() < 4 || !bytes[0].is_ascii() || !bytes[1].is_ascii() || bytes[2] != b' ' {
            continue;
        }
        let staged = (bytes[0] as char).to_string();
        let unstaged = (bytes[1] as char).to_string();
        let path = line[3..].to_string();
        let orig_path = if matches!(bytes[0], b'R' | b'C') || matches!(bytes[1], b'R' | b'C') {
            entries.next().filter(|o| !o.is_empty()).map(str::to_string)
        } else {
            None
        };
        status.files.push(GitFile {
            path,
            orig_path,
            staged,
            unstaged,
        });
    }
    status
}

pub fn get_git_status(cwd: String) -> GitStatus {
    use std::process::Command;
    let mut cmd = Command::new("git");
    // core.quotePath=false: emit non-ASCII paths verbatim (UTF-8) instead of octal-escaped and
    // wrapped in quotes. Without it, a file like `Prüflast.cs` comes back as `"Pr\303\274..."`,
    // and that quoted string is then passed to `git diff -- <path>`, which finds nothing — so
    // the diff (and the displayed name) breaks for any path with special characters.
    // --untracked-files=all: list each untracked file individually instead of collapsing a
    // wholly-untracked directory into one `dir/` entry (which rendered as an empty-named row
    // in the changes tree). Matches what VS Code's source-control view shows.
    cmd.arg("-c")
        .arg("core.quotePath=false")
        .arg("status")
        .arg("--porcelain=v1")
        .arg("-z")
        .arg("-b")
        .arg("--untracked-files=all")
        .current_dir(&cwd);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    } // CREATE_NO_WINDOW
    match cmd.output() {
        Ok(o) if o.status.success() => parse_porcelain(&String::from_utf8_lossy(&o.stdout)),
        _ => GitStatus {
            is_repo: false,
            branch: String::new(),
            ahead: 0,
            behind: 0,
            has_upstream: false,
            files: vec![],
        },
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct GitCommit {
    pub hash: String,
    pub short_hash: String,
    pub subject: String,
    pub author: String,
    pub relative_time: String,
}

pub fn git_cmd(cwd: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(cwd);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd
}

// Repository top-level for `cwd`, or `cwd` itself if it isn't inside a repo. Path-taking git
// commands (diff/add/reset) must run from here because `git status --porcelain` reports paths
// relative to the repo root, while those commands resolve paths relative to the process cwd —
// so a subdirectory cwd would otherwise never match the root-relative paths the UI passes back.
pub fn git_root(cwd: &str) -> String {
    let mut cmd = git_cmd(cwd);
    cmd.arg("rev-parse").arg("--show-toplevel");
    match cmd.output() {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                cwd.to_string()
            } else {
                s
            }
        }
        _ => cwd.to_string(),
    }
}

pub fn get_git_log(cwd: String, limit: Option<u32>) -> Vec<GitCommit> {
    let n = limit.unwrap_or(20).clamp(1, 200);
    // Use a rare-in-normal-text separator between fields so we don't collide with subjects.
    let mut cmd = git_cmd(&cwd);
    cmd.arg("log")
        .arg(format!("-{}", n))
        .arg("--pretty=format:%H\x1f%h\x1f%s\x1f%an\x1f%cr");
    let out = match cmd.output() {
        Ok(o) if o.status.success() => o,
        _ => return vec![],
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut commits = Vec::new();
    for line in text.lines() {
        let mut parts = line.splitn(5, '\x1f');
        let hash = parts.next().unwrap_or("").to_string();
        let short_hash = parts.next().unwrap_or("").to_string();
        let subject = parts.next().unwrap_or("").to_string();
        let author = parts.next().unwrap_or("").to_string();
        let relative_time = parts.next().unwrap_or("").to_string();
        if !hash.is_empty() {
            commits.push(GitCommit {
                hash,
                short_hash,
                subject,
                author,
                relative_time,
            });
        }
    }
    commits
}

/// A git command for the panel's file actions, run from the repository's top level (the
/// status lists root-relative paths): paths are literal (`--literal-pathspecs`, so `*`, `?`,
/// `[` and `:` in a name match only that name) and names stay verbatim in its output.
fn git_path_cmd(root: &str) -> std::process::Command {
    let mut cmd = git_cmd(root);
    cmd.arg("--literal-pathspecs")
        .arg("-c")
        .arg("core.quotePath=false");
    cmd
}

/// The status entries of `paths` now, by path. A rename's source is taken from here, never
/// from the name the panel passes (Lesani/xshell#158).
fn entries_of(root: &str, paths: &[String]) -> std::collections::HashMap<String, GitFile> {
    let wanted: std::collections::HashSet<&str> = paths.iter().map(String::as_str).collect();
    get_git_status(root.to_string())
        .files
        .into_iter()
        .filter(|f| wanted.contains(f.path.as_str()))
        .map(|f| (f.path.clone(), f))
        .collect()
}

/// `paths` and, for each that is a rename in `column` (`R` there), its source: a rename's
/// change is the destination's addition and the source's deletion. A copy's source is left
/// alone.
fn with_rename_sources(root: &str, paths: &[String], column: fn(&GitFile) -> &str) -> Vec<String> {
    let entries = entries_of(root, paths);
    let mut out: Vec<String> = Vec::new();
    for p in paths {
        out.push(p.clone());
        if let Some(orig) = entries
            .get(p)
            .filter(|f| column(f) == "R")
            .and_then(|f| f.orig_path.clone())
        {
            out.push(orig);
        }
    }
    out.dedup();
    out
}

fn run(mut cmd: std::process::Command, what: &str) -> Result<std::process::Output, String> {
    cmd.output().map_err(|e| format!("{what} failed: {e}"))
}

fn checked(out: std::process::Output) -> Result<(), String> {
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

// Unified diff for a single changed file, for the git panel's Diff tab. Mode-specific so a file
// that is both staged and further modified shows two distinct diffs depending on the row clicked:
//   staged    → `git diff --cached` (index vs HEAD)
//   unstaged  → `git diff`          (working tree vs index)
//   untracked → `git diff --no-index /dev/null <file>` (whole file as additions)
// `path` is the file's path now; a rename's diff takes in its source too. Runs from the repo
// top-level so the root-relative paths from `git status` resolve even when the terminal cwd is
// a subdirectory. --no-ext-diff ignores external diff drivers (diff.external /
// `.gitattributes` diff=<driver>) that would otherwise print nothing; --no-color keeps ANSI out.
pub fn git_diff(cwd: String, path: String, mode: String) -> Result<String, String> {
    let root = git_root(&cwd);
    let mut cmd = git_path_cmd(&root);
    cmd.arg("diff").arg("--no-ext-diff").arg("--no-color");
    if mode == "untracked" {
        cmd.arg("--no-index").arg("--").arg("/dev/null").arg(&path);
        let out = run(cmd, "git diff")?;
        // --no-index exits 1 when the two inputs differ — the normal "found a diff" signal.
        return match out.status.code() {
            Some(0) | Some(1) => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
            _ => Err(String::from_utf8_lossy(&out.stderr).into_owned()),
        };
    }
    let paths = if mode == "staged" {
        cmd.arg("--cached");
        with_rename_sources(&root, &[path], |f| &f.staged)
    } else {
        with_rename_sources(&root, &[path], |f| &f.unstaged)
    };
    cmd.arg("-M").arg("--").args(&paths);
    let out = run(cmd, "git diff")?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

/// Stage `paths` (paths now; a rename in the working tree takes its source's deletion too).
pub fn git_stage(cwd: String, paths: Vec<String>) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    let root = git_root(&cwd);
    let all = with_rename_sources(&root, &paths, |f| &f.unstaged);
    let mut cmd = git_path_cmd(&root);
    cmd.arg("add").arg("--").args(&all);
    checked(run(cmd, "git add")?)
}

/// Unstage `paths` (paths now; a staged rename takes its source too, so the source's
/// deletion is unstaged with it). Without a first commit the paths leave the index.
pub fn git_unstage(cwd: String, paths: Vec<String>) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    let root = git_root(&cwd);
    let all = with_rename_sources(&root, &paths, |f| &f.staged);
    let mut cmd = git_path_cmd(&root);
    // No commit named: on a branch without commits git resets to the empty tree.
    cmd.arg("reset").arg("-q").arg("--").args(&all);
    checked(run(cmd, "git reset")?)
}

/// Of `paths`, those in `HEAD` (none on a branch without commits).
fn in_head(root: &str, paths: &[String]) -> std::collections::HashSet<String> {
    let mut cmd = git_path_cmd(root);
    cmd.arg("ls-tree")
        .arg("-z")
        .arg("--name-only")
        .arg("HEAD")
        .arg("--")
        .args(paths);
    match cmd.output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Default::default(),
    }
}

// Discard a file's changes, scoped to the section it was invoked from so it never clobbers more
// than intended (`path` is the file's path now, taken literally):
//   unstaged  → `git checkout -- <path>`      (restore working tree from the INDEX — drops only
//               the unstaged edits, keeps anything already staged)
//   staged    → back to HEAD, index and working tree: a path in HEAD is checked out from it,
//               one that is not (added, a copy's or rename's destination) is removed; a
//               rename's source is restored with it
//   untracked → delete the file
// Destructive and irreversible, so the UI confirms first. Runs from the repo root.
pub fn git_discard(cwd: String, path: String, mode: String) -> Result<(), String> {
    let root = git_root(&cwd);
    if mode == "untracked" {
        let full = std::path::Path::new(&root).join(&path);
        return fs::remove_file(&full).map_err(|e| format!("Failed to delete {}: {}", path, e));
    }
    if mode != "staged" {
        let all = with_rename_sources(&root, &[path], |f| &f.unstaged);
        let mut cmd = git_path_cmd(&root);
        cmd.arg("checkout").arg("--").args(&all);
        return checked(run(cmd, "git checkout")?);
    }
    let all = with_rename_sources(&root, &[path], |f| &f.staged);
    let head = in_head(&root, &all);
    let (restore, remove): (Vec<String>, Vec<String>) =
        all.into_iter().partition(|p| head.contains(p));
    if !restore.is_empty() {
        let mut cmd = git_path_cmd(&root);
        cmd.arg("checkout").arg("HEAD").arg("--").args(&restore);
        checked(run(cmd, "git checkout")?)?;
    }
    if !remove.is_empty() {
        let mut cmd = git_path_cmd(&root);
        cmd.arg("rm")
            .arg("-f")
            .arg("-q")
            .arg("--ignore-unmatch")
            .arg("--")
            .args(&remove);
        checked(run(cmd, "git rm")?)?;
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct GitBranch {
    pub name: String,     // short name: "main", "feature/foo"
    pub full_ref: String, // "refs/heads/main" or "refs/remotes/origin/foo"
    pub is_current: bool,
    pub is_remote: bool,
    pub upstream: String, // empty when none
    pub last_commit_subject: String,
    pub last_commit_relative: String,
}

pub fn list_git_branches(cwd: String) -> Vec<GitBranch> {
    // ASCII unit-separator (\x1f) between fields keeps subjects with spaces / tabs intact.
    // Sorted by committer date desc so the dropdown opens with the most-relevant branches up
    // top — current branch + recent feature branches before stale ones.
    let format = "%(refname)\x1f%(refname:short)\x1f%(HEAD)\x1f%(upstream:short)\x1f%(committerdate:relative)\x1f%(subject)";
    let mut cmd = git_cmd(&cwd);
    cmd.arg("for-each-ref")
        .arg("--sort=-committerdate")
        .arg(format!("--format={}", format))
        .arg("refs/heads/")
        .arg("refs/remotes/");
    let out = match cmd.output() {
        Ok(o) if o.status.success() => o,
        _ => return vec![],
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut branches = Vec::new();
    for line in text.lines() {
        let mut parts = line.splitn(6, '\x1f');
        let full_ref = parts.next().unwrap_or("").to_string();
        let name = parts.next().unwrap_or("").to_string();
        let head_marker = parts.next().unwrap_or("");
        let upstream = parts.next().unwrap_or("").to_string();
        let last_commit_relative = parts.next().unwrap_or("").to_string();
        let last_commit_subject = parts.next().unwrap_or("").to_string();
        if name.is_empty() {
            continue;
        }
        // Skip `origin/HEAD` symbolic ref — it's a pointer, not a real branch the user can switch to.
        if full_ref.ends_with("/HEAD") {
            continue;
        }
        let is_remote = full_ref.starts_with("refs/remotes/");
        let is_current = head_marker == "*";
        branches.push(GitBranch {
            name,
            full_ref,
            is_current,
            is_remote,
            upstream,
            last_commit_subject,
            last_commit_relative,
        });
    }
    branches
}

pub fn git_checkout(cwd: String, branch: String) -> Result<(), String> {
    // For remote refs we hand `git switch` the bare branch name (e.g. "feature/foo" not
    // "origin/feature/foo"). Since git 2.23, `switch <name>` does DWIM: if no local branch
    // exists but exactly one remote tracks it, git creates the local branch + sets upstream.
    let target = branch
        .strip_prefix("origin/")
        .unwrap_or(&branch)
        .to_string();
    let mut cmd = git_cmd(&cwd);
    cmd.arg("switch").arg(&target);
    let out = cmd
        .output()
        .map_err(|e| format!("git switch failed: {}", e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        // Empty stderr can happen on truly-fatal git errors; give the user *something* useful.
        return Err(if stderr.is_empty() {
            format!("git switch exited with status {}", out.status)
        } else {
            stderr
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_porcelain_reads_branch_tracking_and_files() {
        // `-z`: NUL-terminated entries, paths verbatim, a rename's original path after it.
        let out = "## main...origin/main [ahead 2, behind 1]\0 M src/a.rs\0A  b.rs\0?? new file.txt\0R  new.rs\0old.rs\0?? \"q\" \\ü.txt\0RM n e w.rs\0o l d.rs\0";
        let s = parse_porcelain(out);
        assert!(s.is_repo);
        assert_eq!(s.branch, "main");
        assert!(s.has_upstream);
        assert_eq!(s.ahead, 2);
        assert_eq!(s.behind, 1);
        let files: Vec<(&str, Option<&str>, &str, &str)> = s
            .files
            .iter()
            .map(|f| {
                (
                    f.path.as_str(),
                    f.orig_path.as_deref(),
                    f.staged.as_str(),
                    f.unstaged.as_str(),
                )
            })
            .collect();
        assert_eq!(
            files,
            vec![
                ("src/a.rs", None, " ", "M"),
                ("b.rs", None, "A", " "),
                ("new file.txt", None, "?", "?"),
                ("new.rs", Some("old.rs"), "R", " "),
                ("\"q\" \\ü.txt", None, "?", "?"),
                ("n e w.rs", Some("o l d.rs"), "R", "M"),
            ]
        );
    }

    /// Lesani/xshell#158: names git would quote are listed as they are and have a diff;
    /// a rename names both paths in the right order.
    #[test]
    fn special_names_are_listed_verbatim_and_have_a_diff() {
        let fx = crate::testutil::Fixture::new();
        let Some(repo) = crate::testutil::git_repo(&fx.dir.path().join("repo")) else {
            eprintln!("git not available; skipping");
            return;
        };
        let cwd = repo.to_string_lossy().to_string();
        let git = |args: &[&str]| {
            let out = git_cmd(&cwd)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        std::fs::write(repo.join("old name.txt"), "same\n").unwrap();
        git(&["add", "--", "old name.txt"]);
        git(&["commit", "-q", "-m", "two"]);
        git(&["mv", "--", "old name.txt", "new näme.txt"]);
        let mut names = vec!["big file.bin", "Prüf ü.txt", "a&b, c (1).txt"];
        // Not valid in a Windows file name.
        if cfg!(unix) {
            names.extend(["q\"uote.txt", "back\\slash.txt", "tab\there.txt"]);
        }
        for n in &names {
            std::fs::write(repo.join(n), format!("content of {n}\n")).unwrap();
        }
        let s = get_git_status(cwd.clone());
        let mut got: Vec<(String, String, String)> = s
            .files
            .iter()
            .map(|f| (f.path.clone(), f.staged.clone(), f.unstaged.clone()))
            .collect();
        got.sort();
        let mut want: Vec<(String, String, String)> = names
            .iter()
            .map(|n| (n.to_string(), "?".into(), "?".into()))
            .chain([("new näme.txt".to_string(), "R".into(), " ".into())])
            .collect();
        want.sort();
        assert_eq!(got, want);
        let rename = s.files.iter().find(|f| f.staged == "R").unwrap();
        assert_eq!(rename.orig_path.as_deref(), Some("old name.txt"));
        for n in &names {
            let d = git_diff(cwd.clone(), n.to_string(), "untracked".into()).unwrap();
            assert!(d.contains(&format!("+content of {n}")), "{n}: {d}");
        }
        let d = git_diff(cwd.clone(), "new näme.txt".into(), "staged".into()).unwrap();
        // The rename, both paths.
        assert!(
            d.contains("rename from old name.txt") && d.contains("rename to new näme.txt"),
            "{d}"
        );
        git_stage(cwd.clone(), vec!["big file.bin".into()]).unwrap();
        let d = git_diff(cwd.clone(), "big file.bin".into(), "staged".into()).unwrap();
        assert!(d.contains("+content of big file.bin"), "{d}");
    }

    #[test]
    fn parse_porcelain_without_upstream() {
        let s = parse_porcelain("## HEAD (no branch)");
        assert_eq!(s.branch, "HEAD (no branch)");
        assert!(!s.has_upstream);
        assert_eq!((s.ahead, s.behind), (0, 0));
        assert!(s.files.is_empty());
    }

    #[test]
    fn git_status_stage_unstage_round_trip() {
        let fx = crate::testutil::Fixture::new();
        let Some(repo) = crate::testutil::git_repo(&fx.dir.path().join("repo")) else {
            eprintln!("git not available; skipping");
            return;
        };
        let cwd = repo.to_string_lossy().to_string();
        let sub = repo.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("new.txt"), "new\n").unwrap();
        std::fs::write(repo.join("README.md"), "changed\n").unwrap();
        let files = |s: &GitStatus| -> Vec<(String, String, String)> {
            let mut v: Vec<_> = s
                .files
                .iter()
                .map(|f| (f.path.clone(), f.staged.clone(), f.unstaged.clone()))
                .collect();
            v.sort();
            v
        };
        let row = |p: &str, a: &str, b: &str| (p.to_string(), a.to_string(), b.to_string());

        let s = get_git_status(cwd.clone());
        assert!(s.is_repo);
        assert_eq!(s.branch, "main");
        assert!(!s.has_upstream);
        assert_eq!(
            files(&s),
            [row("README.md", " ", "M"), row("sub/new.txt", "?", "?")]
        );

        // Stage from a subdirectory cwd: paths are repo-root-relative, as status reports them.
        let sub_cwd = sub.to_string_lossy().to_string();
        git_stage(
            sub_cwd.clone(),
            vec!["sub/new.txt".into(), "README.md".into()],
        )
        .unwrap();
        assert_eq!(
            files(&get_git_status(cwd.clone())),
            [row("README.md", "M", " "), row("sub/new.txt", "A", " ")]
        );
        let staged = git_diff(cwd.clone(), "README.md".into(), "staged".into()).unwrap();
        assert!(staged.contains("+changed"), "{staged}");

        git_unstage(sub_cwd, vec!["sub/new.txt".into(), "README.md".into()]).unwrap();
        assert_eq!(
            files(&get_git_status(cwd.clone())),
            [row("README.md", " ", "M"), row("sub/new.txt", "?", "?")]
        );

        let log = get_git_log(cwd.clone(), None);
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].subject, "init");

        // Not a repo.
        let plain = fx.dir.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        // The fixture lives in the system temp dir, which is not inside a repository.
        let s = get_git_status(plain.to_string_lossy().to_string());
        assert!(!s.is_repo);
        assert!(s.files.is_empty());
    }

    /// A test repository with one commit and a `git` that must succeed.
    fn repo_with(fx: &crate::testutil::Fixture) -> Option<(std::path::PathBuf, String)> {
        let repo = crate::testutil::git_repo(&fx.dir.path().join("repo"))?;
        let cwd = repo.to_string_lossy().to_string();
        Some((repo, cwd))
    }

    fn git_ok(cwd: &str, args: &[&str]) -> String {
        let out = git_cmd(cwd)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn rows(cwd: &str) -> Vec<(String, Option<String>, String, String)> {
        let mut v: Vec<_> = get_git_status(cwd.to_string())
            .files
            .into_iter()
            .map(|f| (f.path, f.orig_path, f.staged, f.unstaged))
            .collect();
        v.sort();
        v
    }

    fn row(p: &str, o: Option<&str>, a: &str, b: &str) -> (String, Option<String>, String, String) {
        (p.into(), o.map(Into::into), a.into(), b.into())
    }

    /// Lesani/xshell#158: a file literally named `draft -> notes.txt` next to `notes.txt` is
    /// one file, not a rename: staging, its diff and discarding it touch exactly that file.
    #[test]
    fn a_name_with_an_arrow_is_only_that_file() {
        if cfg!(windows) {
            return; // `>` is not valid in a Windows file name
        }
        let fx = crate::testutil::Fixture::new();
        let Some((repo, cwd)) = repo_with(&fx) else {
            return;
        };
        std::fs::write(repo.join("notes.txt"), "notes\n").unwrap();
        git_ok(&cwd, &["add", "--", "notes.txt"]);
        git_ok(&cwd, &["commit", "-q", "-m", "notes"]);
        std::fs::write(repo.join("notes.txt"), "notes, edited\n").unwrap();
        let arrow = "draft -> notes.txt";
        std::fs::write(repo.join(arrow), "draft\n").unwrap();
        assert_eq!(
            rows(&cwd),
            [row(arrow, None, "?", "?"), row("notes.txt", None, " ", "M")]
        );
        let d = git_diff(cwd.clone(), arrow.into(), "untracked".into()).unwrap();
        assert!(d.contains("+draft") && !d.contains("notes, edited"), "{d}");
        git_stage(cwd.clone(), vec![arrow.into()]).unwrap();
        assert_eq!(
            rows(&cwd),
            [row(arrow, None, "A", " "), row("notes.txt", None, " ", "M")]
        );
        let d = git_diff(cwd.clone(), arrow.into(), "staged".into()).unwrap();
        assert!(
            d.contains("+draft")
                && !d.contains("notes, edited")
                && d.matches("diff --git").count() == 1,
            "{d}"
        );
        git_unstage(cwd.clone(), vec![arrow.into()]).unwrap();
        git_discard(cwd.clone(), arrow.into(), "untracked".into()).unwrap();
        assert!(!repo.join(arrow).exists());
        assert_eq!(
            std::fs::read_to_string(repo.join("notes.txt")).unwrap(),
            "notes, edited\n"
        );
        // Staged, then discarded from the Staged section: only it goes.
        std::fs::write(repo.join(arrow), "draft\n").unwrap();
        git_stage(cwd.clone(), vec![arrow.into()]).unwrap();
        git_discard(cwd.clone(), arrow.into(), "staged".into()).unwrap();
        assert!(!repo.join(arrow).exists());
        assert_eq!(rows(&cwd), [row("notes.txt", None, " ", "M")]);
        assert_eq!(
            std::fs::read_to_string(repo.join("notes.txt")).unwrap(),
            "notes, edited\n"
        );
    }

    /// Lesani/xshell#158: `*`, `?` and `[` in a name match only that name (literal
    /// pathspecs), in every action of the panel.
    #[test]
    fn glob_characters_in_names_are_literal() {
        let fx = crate::testutil::Fixture::new();
        let Some((repo, cwd)) = repo_with(&fx) else {
            return;
        };
        // `*` and `?` are not valid in a Windows file name; `[` is.
        let (glob, others): (&str, Vec<&str>) = if cfg!(windows) {
            ("[ab].txt", vec!["a.txt", "b.txt"])
        } else {
            ("*.txt", vec!["a.txt", "b?.txt", "[ab].txt", "bx.txt"])
        };
        let all: Vec<&str> = std::iter::once(glob)
            .chain(others.iter().copied())
            .collect();
        for n in &all {
            std::fs::write(repo.join(n), format!("{n}\n")).unwrap();
        }
        git_ok(&cwd, &["add", "--", "."]);
        git_ok(&cwd, &["commit", "-q", "-m", "names"]);
        for n in &all {
            std::fs::write(repo.join(n), format!("{n} edited\n")).unwrap();
        }
        let unstaged = |cwd: &str| -> Vec<String> {
            rows(cwd)
                .into_iter()
                .filter(|r| r.3 == "M")
                .map(|r| r.0)
                .collect()
        };
        let d = git_diff(cwd.clone(), glob.into(), "unstaged".into()).unwrap();
        assert_eq!(d.matches("diff --git").count(), 1, "{d}");
        git_stage(cwd.clone(), vec![glob.into()]).unwrap();
        let staged: Vec<String> = rows(&cwd)
            .into_iter()
            .filter(|r| r.2 == "M")
            .map(|r| r.0)
            .collect();
        assert_eq!(staged, [glob]);
        let d = git_diff(cwd.clone(), glob.into(), "staged".into()).unwrap();
        assert_eq!(d.matches("diff --git").count(), 1, "{d}");
        git_unstage(cwd.clone(), vec![glob.into()]).unwrap();
        assert_eq!(unstaged(&cwd).len(), all.len());
        git_discard(cwd.clone(), glob.into(), "unstaged".into()).unwrap();
        let mut left = unstaged(&cwd);
        left.sort();
        let mut want: Vec<String> = others.iter().map(|s| s.to_string()).collect();
        want.sort();
        assert_eq!(left, want);
        assert_eq!(
            std::fs::read_to_string(repo.join(glob)).unwrap(),
            format!("{glob}\n")
        );
        // Staged, then discarded from the Staged section.
        std::fs::write(repo.join(glob), "again\n").unwrap();
        git_stage(cwd.clone(), vec![glob.into()]).unwrap();
        git_discard(cwd.clone(), glob.into(), "staged".into()).unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.join(glob)).unwrap(),
            format!("{glob}\n")
        );
        let mut left = unstaged(&cwd);
        left.sort();
        assert_eq!(left, want);
    }

    /// Lesani/xshell#158: a staged rename is unstaged and discarded as a whole: the
    /// destination's addition and the source's deletion together.
    #[test]
    fn a_rename_is_unstaged_and_discarded_with_its_source() {
        let fx = crate::testutil::Fixture::new();
        let Some((repo, cwd)) = repo_with(&fx) else {
            return;
        };
        std::fs::write(repo.join("old.txt"), "same\n").unwrap();
        git_ok(&cwd, &["add", "--", "old.txt"]);
        git_ok(&cwd, &["commit", "-q", "-m", "old"]);
        git_ok(&cwd, &["mv", "--", "old.txt", "new.txt"]);
        assert_eq!(rows(&cwd), [row("new.txt", Some("old.txt"), "R", " ")]);
        git_unstage(cwd.clone(), vec!["new.txt".into()]).unwrap();
        assert_eq!(
            rows(&cwd),
            [
                row("new.txt", None, "?", "?"),
                row("old.txt", None, " ", "D")
            ]
        );
        // The same files staged again: a rename again.
        git_stage(cwd.clone(), vec!["new.txt".into(), "old.txt".into()]).unwrap();
        assert_eq!(rows(&cwd), [row("new.txt", Some("old.txt"), "R", " ")]);
        git_discard(cwd.clone(), "new.txt".into(), "staged".into()).unwrap();
        assert!(rows(&cwd).is_empty(), "{:?}", rows(&cwd));
        assert!(!repo.join("new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(repo.join("old.txt")).unwrap(),
            "same\n"
        );
    }

    /// Lesani/xshell#158: a copy (when git reports copies) leaves its source alone.
    #[test]
    fn a_copy_leaves_its_source_alone() {
        let fx = crate::testutil::Fixture::new();
        let Some((repo, cwd)) = repo_with(&fx) else {
            return;
        };
        git_ok(&cwd, &["config", "status.renames", "copies"]);
        let body = "one\ntwo\nthree\nfour\nfive\n";
        std::fs::write(repo.join("orig.txt"), body).unwrap();
        git_ok(&cwd, &["add", "--", "orig.txt"]);
        git_ok(&cwd, &["commit", "-q", "-m", "orig"]);
        std::fs::write(repo.join("orig.txt"), format!("{body}six\n")).unwrap();
        std::fs::write(repo.join("copy.txt"), body).unwrap();
        git_ok(&cwd, &["add", "--", "orig.txt", "copy.txt"]);
        let r = rows(&cwd);
        let Some(copy) = r.iter().find(|r| r.0 == "copy.txt") else {
            panic!("{r:?}");
        };
        if copy.2 != "C" {
            eprintln!("this git reports no copy in status; skipping: {r:?}");
            return;
        }
        assert_eq!(copy.1.as_deref(), Some("orig.txt"));
        git_unstage(cwd.clone(), vec!["copy.txt".into()]).unwrap();
        assert_eq!(
            rows(&cwd),
            [
                row("copy.txt", None, "?", "?"),
                row("orig.txt", None, "M", " ")
            ]
        );
        git_stage(cwd.clone(), vec!["copy.txt".into()]).unwrap();
        git_discard(cwd.clone(), "copy.txt".into(), "staged".into()).unwrap();
        assert!(!repo.join("copy.txt").exists());
        assert_eq!(rows(&cwd), [row("orig.txt", None, "M", " ")]);
        assert_eq!(
            std::fs::read_to_string(repo.join("orig.txt")).unwrap(),
            format!("{body}six\n")
        );
    }

    /// Lesani/xshell#158: a conflicted (unmerged) file is listed with its diff, staging
    /// marks it resolved, and discarding from the Staged section takes HEAD's version.
    #[test]
    fn a_conflict_entry_is_listed_and_acted_on() {
        let fx = crate::testutil::Fixture::new();
        let Some((repo, cwd)) = repo_with(&fx) else {
            return;
        };
        std::fs::write(repo.join("c.txt"), "base\n").unwrap();
        git_ok(&cwd, &["add", "--", "c.txt"]);
        git_ok(&cwd, &["commit", "-q", "-m", "base"]);
        git_ok(&cwd, &["checkout", "-q", "-b", "other"]);
        std::fs::write(repo.join("c.txt"), "theirs\n").unwrap();
        git_ok(&cwd, &["commit", "-q", "-am", "theirs"]);
        git_ok(&cwd, &["checkout", "-q", "main"]);
        std::fs::write(repo.join("c.txt"), "ours\n").unwrap();
        git_ok(&cwd, &["commit", "-q", "-am", "ours"]);
        let out = git_cmd(&cwd)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "merge",
                "other",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert_eq!(rows(&cwd), [row("c.txt", None, "U", "U")]);
        let d = git_diff(cwd.clone(), "c.txt".into(), "unstaged".into()).unwrap();
        assert!(d.contains("theirs"), "{d}");
        git_discard(cwd.clone(), "c.txt".into(), "staged".into()).unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.join("c.txt")).unwrap(),
            "ours\n"
        );
        assert!(rows(&cwd).is_empty(), "{:?}", rows(&cwd));
    }

    /// Lesani/xshell#158: a name with a newline is one entry, and acts as one.
    #[test]
    fn a_name_with_a_newline_is_one_file() {
        if cfg!(windows) {
            return;
        }
        let fx = crate::testutil::Fixture::new();
        let Some((repo, cwd)) = repo_with(&fx) else {
            return;
        };
        let n = "two\nlines.txt";
        std::fs::write(repo.join("two"), "x\n").unwrap();
        std::fs::write(repo.join(n), "nl\n").unwrap();
        assert_eq!(
            rows(&cwd),
            [row("two", None, "?", "?"), row(n, None, "?", "?")]
        );
        git_stage(cwd.clone(), vec![n.into()]).unwrap();
        let d = git_diff(cwd.clone(), n.into(), "staged".into()).unwrap();
        assert!(d.contains("+nl"), "{d}");
        git_unstage(cwd.clone(), vec![n.into()]).unwrap();
        git_discard(cwd.clone(), n.into(), "untracked".into()).unwrap();
        assert_eq!(rows(&cwd), [row("two", None, "?", "?")]);
    }

    /// Lesani/xshell#158: on a branch without commits files are staged, unstaged and
    /// discarded too.
    #[test]
    fn an_unborn_branch_stages_unstages_and_discards() {
        let fx = crate::testutil::Fixture::new();
        let repo = fx.dir.path().join("unborn");
        std::fs::create_dir_all(&repo).unwrap();
        let cwd = repo.to_string_lossy().to_string();
        if git_cmd(&cwd)
            .args(["init", "-q"])
            .status()
            .map(|s| !s.success())
            .unwrap_or(true)
        {
            return;
        }
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        std::fs::write(repo.join("b.txt"), "b\n").unwrap();
        git_stage(cwd.clone(), vec!["a.txt".into(), "b.txt".into()]).unwrap();
        assert_eq!(
            rows(&cwd),
            [row("a.txt", None, "A", " "), row("b.txt", None, "A", " ")]
        );
        let d = git_diff(cwd.clone(), "a.txt".into(), "staged".into()).unwrap();
        assert!(d.contains("+a"), "{d}");
        git_unstage(cwd.clone(), vec!["a.txt".into()]).unwrap();
        assert_eq!(
            rows(&cwd),
            [row("a.txt", None, "?", "?"), row("b.txt", None, "A", " ")]
        );
        git_discard(cwd.clone(), "b.txt".into(), "staged".into()).unwrap();
        assert!(!repo.join("b.txt").exists());
        assert_eq!(rows(&cwd), [row("a.txt", None, "?", "?")]);
    }

    /// Lesani/xshell#158: a changed submodule does not break the list.
    #[test]
    fn a_submodule_entry_is_listed() {
        let fx = crate::testutil::Fixture::new();
        let Some((repo, cwd)) = repo_with(&fx) else {
            return;
        };
        let Some(inner) = crate::testutil::git_repo(&fx.dir.path().join("inner")) else {
            return;
        };
        let added = git_cmd(&cwd)
            .args(["-c", "protocol.file.allow=always", "submodule", "add", "-q"])
            .arg(&inner)
            .arg("mod")
            .output()
            .unwrap();
        if !added.status.success() {
            eprintln!("no submodule: {added:?}");
            return;
        }
        git_ok(&cwd, &["commit", "-q", "-m", "mod"]);
        std::fs::write(repo.join("mod").join("README.md"), "edited\n").unwrap();
        std::fs::write(repo.join("top.txt"), "top\n").unwrap();
        assert_eq!(
            rows(&cwd),
            [row("mod", None, " ", "M"), row("top.txt", None, "?", "?")]
        );
    }
}
