//! What to call a project, in the owner's terms: the repository, then the branch or worktree when
//! it is not the main one, then the subfolder when nodewise's root is not the repository's root
//! ("nodewise · feature-x · crates"). A `name` under `[project]` in its nodewise.toml wins.
//! With no git repository: the folder and its parent. Git is read from its files, never run.
//!
//! Also: the space (a workspace label the owner knows, such as a terminal or editor workspace) whose folder holds
//! the project, from an optional command that prints `folder<TAB>label` lines; and whether the
//! project is temporary (under the system's temporary folders).

use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Name {
    /// What the page shows.
    pub name: String,
    pub repo: Option<String>,
    /// The branch, or the worktree's folder when it is on no branch; only when not the main one.
    pub branch: Option<String>,
    /// The nodewise root inside the repository, when not its root.
    pub sub: Option<String>,
    /// Given by hand in nodewise.toml.
    pub given: bool,
    /// Under the system's temporary folders.
    pub temporary: bool,
}

pub fn name_of(root: &Path) -> Name {
    let real = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let temporary = is_temporary(&real);
    if let Some(given) = std::fs::read_to_string(root.join("nodewise.toml")).ok().and_then(|t| given_name(&t))
    {
        return Name { name: given, given: true, temporary, ..Default::default() };
    }
    let Some(g) = git_of(&real) else {
        let last = real.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let parent = real.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string());
        let name = parent.map_or(last.clone(), |p| format!("{p}/{last}"));
        return Name { name, temporary, ..Default::default() };
    };
    let sub =
        real.strip_prefix(&g.top).ok().map(|p| p.to_string_lossy().to_string()).filter(|s| !s.is_empty());
    let branch = match (&g.branch, g.linked) {
        (Some(b), _) if Some(b) != g.default.as_ref() => Some(b.clone()),
        (Some(_), true) | (None, true) => g.worktree.clone(),
        (None, false) => Some("detached".into()),
        _ => None,
    };
    let name = [Some(g.repo.clone()), branch.clone(), sub.clone()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    Name { name, repo: Some(g.repo), branch, sub, given: false, temporary }
}

/// `name = "..."` under `[project]`: a small reading of TOML, enough for that one key.
pub fn given_name(toml: &str) -> Option<String> {
    let mut in_project = false;
    for line in toml.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_project =
                l.trim_start_matches('[').trim_end_matches(']').trim() == "project" && !l.starts_with("[[");
            continue;
        }
        if !in_project {
            continue;
        }
        let Some((k, v)) = l.split_once('=') else { continue };
        if k.trim() != "name" {
            continue;
        }
        let v = v.trim();
        let q = v.chars().next()?;
        if q != '"' && q != '\'' {
            return None;
        }
        let rest = &v[1..];
        let end = rest.find(q)?;
        let s = rest[..end].replace("\\\"", "\"").trim().to_string();
        return (!s.is_empty()).then_some(s);
    }
    None
}

#[derive(Debug, Default)]
struct Git {
    /// The worktree's top folder.
    top: PathBuf,
    repo: String,
    branch: Option<String>,
    default: Option<String>,
    linked: bool,
    worktree: Option<String>,
}

fn read(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

fn git_of(start: &Path) -> Option<Git> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        let dot = d.join(".git");
        if dot.is_dir() {
            return Some(git_from(d, &dot, &dot, false));
        }
        if dot.is_file() {
            let text = read(&dot)?;
            let gd = text.strip_prefix("gitdir:")?.trim();
            let gitdir = if Path::new(gd).is_absolute() { PathBuf::from(gd) } else { d.join(gd) };
            let common = read(&gitdir.join("commondir"))
                .map(|c| if Path::new(&c).is_absolute() { PathBuf::from(c) } else { gitdir.join(c) })
                .unwrap_or_else(|| gitdir.clone());
            let common = common.canonicalize().unwrap_or(common);
            return Some(git_from(d, &gitdir, &common, true));
        }
        dir = d.parent();
    }
    None
}

fn git_from(top: &Path, gitdir: &Path, common: &Path, linked: bool) -> Git {
    let head = |dir: &Path| {
        read(&dir.join("HEAD")).and_then(|h| h.strip_prefix("ref: refs/heads/").map(str::to_string))
    };
    let branch = head(gitdir);
    let main_checkout = if common.file_name().is_some_and(|n| n == ".git") {
        common.parent().map(Path::to_path_buf)
    } else {
        None
    };
    let folder = main_checkout
        .as_deref()
        .or(Some(common))
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().trim_end_matches(".git").to_string())
        .unwrap_or_default();
    let repo = read(&common.join("config")).and_then(|c| remote_name(&c)).unwrap_or(folder);
    let default = read(&common.join("refs/remotes/origin/HEAD"))
        .and_then(|h| h.strip_prefix("ref: refs/remotes/origin/").map(str::to_string))
        .or_else(|| if linked { head(common) } else { None })
        .or_else(|| {
            let packed = read(&common.join("packed-refs")).unwrap_or_default();
            ["main", "master"]
                .into_iter()
                .find(|b| {
                    common.join("refs/heads").join(b).is_file() || packed.contains(&format!("refs/heads/{b}"))
                })
                .map(str::to_string)
        });
    let worktree = linked.then(|| top.file_name().map(|n| n.to_string_lossy().to_string())).flatten();
    Git { top: top.to_path_buf(), repo, branch, default, linked, worktree }
}

/// The repository's name from its remote: `origin`'s url, else the first remote's.
pub fn remote_name(config: &str) -> Option<String> {
    let mut remote: Option<String> = None;
    let mut urls: Vec<(String, String)> = vec![];
    for line in config.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            remote = l.strip_prefix("[remote \"").and_then(|r| r.strip_suffix("\"]")).map(str::to_string);
            continue;
        }
        if let (Some(r), Some((k, v))) = (&remote, l.split_once('='))
            && k.trim() == "url"
        {
            urls.push((r.clone(), v.trim().to_string()));
        }
    }
    let url = urls.iter().find(|(r, _)| r == "origin").or(urls.first())?.1.clone();
    let last = url.trim_end_matches('/').rsplit(['/', ':']).next()?.trim_end_matches(".git").to_string();
    (!last.is_empty()).then_some(last)
}

/// Under the system's temporary folders (`/tmp`, `/var/tmp`, `$TMPDIR`).
pub fn is_temporary(real: &Path) -> bool {
    let mut tmps = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp"), std::env::temp_dir()];
    if let Some(t) = std::env::var_os("TMPDIR") {
        tmps.push(PathBuf::from(t));
    }
    tmps.iter().any(|t| {
        let t = t.canonicalize().unwrap_or_else(|_| t.clone());
        t.parent().is_some() && real.starts_with(&t)
    })
}

/// `folder<TAB>label` lines, as the spaces command prints them.
pub fn parse_spaces(text: &str) -> Vec<(PathBuf, String)> {
    text.lines()
        .filter_map(|l| {
            let (f, label) = l.split_once('\t')?;
            let (f, label) = (f.trim(), label.trim());
            (Path::new(f).is_absolute() && !label.is_empty()).then(|| {
                let p = PathBuf::from(f);
                (p.canonicalize().unwrap_or(p), label.to_string())
            })
        })
        .collect()
}

/// The space whose folder holds the project (the deepest one). A folder is the same one when the
/// file system says so, even by another path (`/home` and `/var/home` mounted twice in a container).
pub fn space_of(root: &Path, spaces: &[(PathBuf, String)]) -> Option<String> {
    let real = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    // Each folder from the project up, with its depth below the project (0 = the project).
    let ups: Vec<(usize, Option<(u64, u64)>, &Path)> =
        real.ancestors().enumerate().map(|(i, a)| (i, file_id(a), a)).collect();
    spaces
        .iter()
        .filter_map(|(f, label)| {
            let id = file_id(f);
            ups.iter()
                .find(|(_, aid, a)| *a == f.as_path() || (id.is_some() && *aid == id))
                .map(|(i, _, _)| (*i, label))
        })
        .min_by_key(|(i, _)| *i)
        .map(|(_, l)| l.clone())
}

/// The folder's identity on its file system (device, inode).
#[cfg(unix)]
pub fn file_id(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(not(unix))]
pub fn file_id(_: &Path) -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_given_name() {
        assert_eq!(given_name("[project]\nname = \"calc\"\n"), Some("calc".into()));
        assert_eq!(
            given_name("[rust]\nname = \"x\"\n[project]\n# note\nname='The calc'  # mine\n"),
            Some("The calc".into())
        );
        assert_eq!(given_name("name = \"top\"\n[project]\nroot = \"a\"\n"), None);
        assert_eq!(given_name("[[project]]\nname = \"x\"\n"), None);
        assert_eq!(given_name("[project]\nname = \"\"\n"), None);
    }

    #[test]
    fn reads_a_remote() {
        let c = "[core]\n\tbare = false\n[remote \"up\"]\n\turl = https://example.org/a/other.git\n[remote \"origin\"]\n\turl = git@example.org:me/nodewise.git\n";
        assert_eq!(remote_name(c), Some("nodewise".into()));
        assert_eq!(remote_name("[remote \"up\"]\nurl = /srv/git/thing/\n"), Some("thing".into()));
        assert_eq!(remote_name("[core]\n"), None);
    }

    #[test]
    fn reads_spaces() {
        let s = parse_spaces("/a/b\tWork\nnot a line\nrel/x\tNo\n/a/b/c\tDeeper\n/a/z\t\n");
        assert_eq!(s.len(), 2);
        assert_eq!(space_of(Path::new("/a/b/c/d"), &s), Some("Deeper".into()));
        assert_eq!(space_of(Path::new("/a/b/x"), &s), Some("Work".into()));
        assert_eq!(space_of(Path::new("/a/bb"), &s), None);
    }

    /// A main checkout, a linked worktree on another branch, and a nodewise root in a subfolder.
    #[test]
    fn names_by_repository_branch_and_subfolder() {
        let base = std::env::temp_dir().join(format!("nodewise-view-naming-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let main = base.join("repo");
        let git = main.join(".git");
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        std::fs::create_dir_all(main.join("toolchain")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(git.join("refs/heads/main"), "0\n").unwrap();
        std::fs::write(git.join("config"), "[core]\n").unwrap();
        let n = name_of(&main);
        assert_eq!((n.name.as_str(), n.temporary), ("repo", true));
        assert_eq!(name_of(&main.join("toolchain")).name, "repo · toolchain");
        // A linked worktree.
        let wt = base.join("repo-system");
        let wgit = git.join("worktrees/repo-system");
        std::fs::create_dir_all(&wgit).unwrap();
        std::fs::create_dir_all(wt.join("toolchain")).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wgit.display())).unwrap();
        std::fs::write(wgit.join("commondir"), "../..\n").unwrap();
        std::fs::write(wgit.join("HEAD"), "ref: refs/heads/system\n").unwrap();
        assert_eq!(name_of(&wt.join("toolchain")).name, "repo · system · toolchain");
        // A detached worktree is named by its folder; a given name wins.
        std::fs::write(wgit.join("HEAD"), "0123abcd\n").unwrap();
        assert_eq!(name_of(&wt).name, "repo · repo-system");
        std::fs::write(wt.join("nodewise.toml"), "[project]\nname = \"mine\"\n").unwrap();
        assert_eq!(name_of(&wt).name, "mine");
        // No repository: the folder and its parent.
        let plain = base.join("plain/calc");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(name_of(&plain).name, "plain/calc");
        let _ = std::fs::remove_dir_all(&base);
    }
}
