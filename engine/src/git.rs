use crate::core::{branch_ok, fail, Fail, Res};
use base64::Engine;
use git2::build::CheckoutBuilder;
use git2::{
    AnnotatedCommit, BranchType, Cred, DiffFormat, DiffOptions, ErrorCode, FetchOptions, FetchPrune, IndexAddOption, Oid, PushOptions,
    RemoteCallbacks, Repository, RepositoryState, ResetType, Signature, Sort, StashFlags, Status, StatusOptions,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

const MAX_LINES: usize = 4000;
const MAX_FILES: usize = 2000;
const PAGE: usize = 50;

pub struct Ctx {
    pub path: PathBuf,
    pub token: String,
    pub name: String,
    pub email: String,
    pub git: Option<PathBuf>,
}

impl From<git2::Error> for Fail {
    fn from(error: git2::Error) -> Fail {
        let message = match error.code() {
            ErrorCode::Conflict => "Your uncommitted changes overlap with the incoming ones. Commit or discard them first.".to_string(),
            ErrorCode::NotFastForward => "GitHub has commits this PC does not have yet. Pull first, then push.".to_string(),
            ErrorCode::Auth => "GitHub did not accept the sign-in for this repository.".to_string(),
            _ => error.message().to_string(),
        };
        Fail { status: if error.code() == ErrorCode::Conflict { 409 } else { 400 }, message }
    }
}

pub fn can_use_git() -> bool {
    !cfg!(any(target_os = "ios", target_os = "android"))
}

fn quiet(mut command: Command) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
}

pub fn find_git() -> Option<PathBuf> {
    static FOUND: Mutex<Option<PathBuf>> = Mutex::new(None);
    if !can_use_git() {
        return None;
    }
    let mut found = FOUND.lock().unwrap();
    if found.is_some() {
        return found.clone();
    }
    let mut names = vec![PathBuf::from("git")];
    if cfg!(windows) {
        names.push(PathBuf::from("C:\\Program Files\\Git\\cmd\\git.exe"));
    }
    *found = names
        .into_iter()
        .find(|name| quiet(Command::new(name)).arg("--version").output().map(|output| output.status.success()).unwrap_or(false));
    found.clone()
}

pub fn parse_remote(url: &str) -> Option<String> {
    let rest = ["https://github.com/", "http://github.com/", "git@github.com:", "ssh://git@github.com/"]
        .iter()
        .find_map(|prefix| url.strip_prefix(prefix))?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let mut parts = rest.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(name), None) if !owner.is_empty() && !name.is_empty() => Some(format!("{owner}/{name}")),
        _ => None,
    }
}

pub fn parse_address(given: &str) -> Result<String, String> {
    let bad = || "That is not a repository address. Paste one such as https://github.com/owner/name".to_string();
    let elsewhere = || "AEMU works with repositories on GitHub. That address is somewhere else.".to_string();
    let given = given.trim();
    let given = given.strip_prefix("git clone ").unwrap_or(given).trim();
    let given = given.split(['?', '#']).next().unwrap_or("");
    let lower = given.to_ascii_lowercase();
    let starts = ["https://github.com/", "http://github.com/", "https://www.github.com/", "http://www.github.com/", "github.com/", "www.github.com/", "git@github.com:", "ssh://git@github.com/", "git://github.com/"];
    let rest = match starts.iter().find(|start| lower.starts_with(*start)) {
        Some(start) => &given[start.len()..],
        None if lower.contains("://") || lower.contains('@') => return Err(elsewhere()),
        None => given,
    };
    let mut parts = rest.split('/').filter(|part| !part.is_empty());
    let (Some(owner), Some(name)) = (parts.next(), parts.next()) else { return Err(bad()) };
    let short = rest.len() == given.len();
    if short && owner.contains('.') {
        return Err(elsewhere());
    }
    if short && parts.next().is_some() {
        return Err(bad());
    }
    let name = name.strip_suffix(".git").unwrap_or(name);
    let fine = |part: &str| !part.is_empty() && !part.chars().all(|c| c == '.') && part.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if !fine(owner) || !fine(name) {
        return Err(bad());
    }
    let wiki = !short && parts.next().is_some_and(|part| part.eq_ignore_ascii_case("wiki")) && !name.to_ascii_lowercase().ends_with(".wiki");
    Ok(format!("{owner}/{name}{}", if wiki { ".wiki" } else { "" }))
}

fn origin_url(repo: &Repository) -> String {
    repo.find_remote("origin").ok().and_then(|remote| remote.url().map(String::from)).unwrap_or_default()
}

fn needs(repo: &Repository) -> Vec<&'static str> {
    let mut out = Vec::new();
    if let Some(dir) = repo.workdir() {
        if std::fs::read_to_string(dir.join(".gitattributes")).map(|text| text.contains("filter=lfs")).unwrap_or(false) {
            out.push("lfs");
        }
    }
    if let Ok(entries) = std::fs::read_dir(repo.path().join("hooks")) {
        if entries.flatten().any(|entry| entry.path().is_file() && !entry.file_name().to_string_lossy().ends_with(".sample")) {
            out.push("hooks");
        }
    }
    let url = origin_url(repo);
    if !url.is_empty() && !url.starts_with("https://") {
        out.push("ssh");
    }
    out
}

fn tail(text: &str) -> String {
    let clean = text.trim();
    let count = clean.chars().count();
    if count > 600 {
        clean.chars().skip(count - 600).collect()
    } else {
        clean.to_string()
    }
}

fn run_git(ctx: &Ctx, git: &Path, args: &[&str]) -> Res<String> {
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{}", ctx.token));
    let mut command = quiet(Command::new(git));
    command
        .current_dir(&ctx.path)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraheader")
        .env("GIT_CONFIG_VALUE_0", format!("Authorization: Basic {basic}"));
    let unsigned = Repository::open(&ctx.path).map(|repo| repo.signature().is_err()).unwrap_or(false);
    if unsigned {
        command
            .env("GIT_AUTHOR_NAME", &ctx.name)
            .env("GIT_AUTHOR_EMAIL", &ctx.email)
            .env("GIT_COMMITTER_NAME", &ctx.name)
            .env("GIT_COMMITTER_EMAIL", &ctx.email);
    }
    let output = command.output().map_err(|error| fail(format!("Could not run git: {error}")))?;
    let out = String::from_utf8_lossy(&output.stdout).to_string();
    if output.status.success() {
        return Ok(out);
    }
    let err = String::from_utf8_lossy(&output.stderr).to_string();
    let message = tail(if err.trim().is_empty() { &out } else { &err });
    let status = if message.contains("would be overwritten") { 409 } else { 400 };
    Err(Fail { status, message: if message.is_empty() { "git did not finish".into() } else { message } })
}

fn creds(token: &str) -> RemoteCallbacks<'_> {
    let mut tried = false;
    let mut callbacks = RemoteCallbacks::new();
    callbacks.credentials(move |_url, _user, _allowed| {
        if tried {
            return Err(git2::Error::from_str("GitHub did not accept the sign-in for this repository."));
        }
        tried = true;
        Cred::userpass_plaintext("x-access-token", token)
    });
    callbacks
}

fn text<'a>(body: &'a Value, key: &str) -> &'a str {
    body.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

fn paths(body: &Value) -> Res<Vec<String>> {
    let mut out = Vec::new();
    for item in body.get("paths").and_then(Value::as_array).cloned().unwrap_or_default() {
        let Some(path) = item.as_str() else { continue };
        let fine = !path.is_empty() && Path::new(path).components().all(|part| matches!(part, Component::Normal(_)));
        if !fine {
            return Err(fail("That is not a file in this repository"));
        }
        out.push(path.replace('\\', "/"));
    }
    Ok(out)
}

fn branch_name(body: &Value, key: &str) -> Res<String> {
    let name = text(body, key);
    if !branch_ok(name) || name.starts_with('-') || name.starts_with('/') || name.ends_with('/') || name.ends_with('.') {
        return Err(fail("Use letters, numbers, dashes, dots, underscores and slashes in a branch name"));
    }
    Ok(name.to_string())
}

fn current(repo: &Repository) -> Option<String> {
    let head = repo.find_reference("HEAD").ok()?;
    head.symbolic_target()?.strip_prefix("refs/heads/").map(String::from)
}

fn on_branch(repo: &Repository) -> Res<String> {
    current(repo).ok_or_else(|| fail("This copy is not on a branch. Switch to a branch first."))
}

fn head_oid(repo: &Repository) -> Option<Oid> {
    repo.head().ok().and_then(|head| head.target())
}

fn signature<'a>(repo: &Repository, ctx: &Ctx) -> Res<Signature<'a>> {
    Ok(repo.signature().or_else(|_| Signature::now(&ctx.name, &ctx.email))?)
}

fn unpushed(repo: &Repository, limit: usize) -> HashSet<Oid> {
    let Ok(mut walk) = repo.revwalk() else { return HashSet::new() };
    if walk.push_head().is_err() {
        return HashSet::new();
    }
    let _ = walk.hide_glob("refs/remotes/*");
    walk.take(limit).flatten().collect()
}

fn conflicted(repo: &Repository) -> Vec<String> {
    let Ok(index) = repo.index() else { return Vec::new() };
    let Ok(conflicts) = index.conflicts() else { return Vec::new() };
    let mut names: Vec<String> = conflicts
        .flatten()
        .filter_map(|conflict| conflict.our.or(conflict.their).or(conflict.ancestor))
        .map(|entry| String::from_utf8_lossy(&entry.path).to_string())
        .collect();
    names.sort();
    names.dedup();
    names
}

fn kind(status: Status) -> Option<&'static str> {
    if status.is_conflicted() {
        return Some("conflicted");
    }
    if status.contains(Status::INDEX_NEW) && status.contains(Status::WT_DELETED) {
        return None;
    }
    if status.contains(Status::INDEX_DELETED) && status.contains(Status::WT_NEW) {
        return Some("modified");
    }
    if status.intersects(Status::INDEX_NEW | Status::WT_NEW) {
        return Some("new");
    }
    if status.intersects(Status::INDEX_DELETED | Status::WT_DELETED) {
        return Some("deleted");
    }
    Some("modified")
}

fn status(ctx: &Ctx) -> Res {
    let mut repo = Repository::open(&ctx.path)?;
    let mut stashes = 0;
    let _ = repo.stash_foreach(|_, _, _| {
        stashes += 1;
        true
    });
    let repo = repo;
    let branch = current(&repo);
    let mut files = Vec::new();
    let mut more = false;
    {
        let mut options = StatusOptions::new();
        options.include_untracked(true).recurse_untracked_dirs(true).include_ignored(false).exclude_submodules(true);
        let statuses = repo.statuses(Some(&mut options))?;
        for entry in statuses.iter() {
            let (Some(path), Some(kind)) = (entry.path(), kind(entry.status())) else { continue };
            if files.len() >= MAX_FILES {
                more = true;
                break;
            }
            files.push(json!({ "path": path, "status": kind }));
        }
    }
    let ahead_all = unpushed(&repo, 1000);
    let mut ahead = ahead_all.len();
    let mut behind = 0;
    let mut upstream = false;
    if let (Some(name), Some(local)) = (&branch, head_oid(&repo)) {
        if let Ok(found) = repo.find_branch(name, BranchType::Local) {
            if let Ok(other) = found.upstream() {
                if let Some(target) = other.get().target() {
                    upstream = true;
                    if let Ok((a, b)) = repo.graph_ahead_behind(local, target) {
                        ahead = a;
                        behind = b;
                    }
                }
            }
        }
    }
    let last = repo.head().ok().and_then(|head| head.peel_to_commit().ok()).map(|commit| {
        json!({
            "sha": commit.id().to_string(),
            "summary": commit.summary().unwrap_or(""),
            "body": commit.body().unwrap_or(""),
            "unpushed": ahead_all.contains(&commit.id()),
            "parents": commit.parent_count()
        })
    });
    let mut locals: Vec<String> = Vec::new();
    if let Ok(branches) = repo.branches(Some(BranchType::Local)) {
        for (found, _) in branches.flatten() {
            if let Ok(Some(name)) = found.name() {
                locals.push(name.to_string());
            }
        }
    }
    let mut remotes: Vec<String> = Vec::new();
    if let Ok(branches) = repo.branches(Some(BranchType::Remote)) {
        for (found, _) in branches.flatten() {
            if let Ok(Some(name)) = found.name() {
                if let Some(short) = name.strip_prefix("origin/") {
                    if short != "HEAD" {
                        remotes.push(short.to_string());
                    }
                }
            }
        }
    }
    let needs = needs(&repo);
    Ok(json!({
        "local": true,
        "path": ctx.path.to_string_lossy(),
        "branch": branch,
        "upstream": upstream,
        "ahead": ahead,
        "behind": behind,
        "files": files,
        "more": more,
        "busy": repo.state() != RepositoryState::Clean,
        "merging": repo.state() == RepositoryState::Merge,
        "conflicts": conflicted(&repo),
        "last": last,
        "stashes": stashes,
        "locals": locals,
        "remotes": remotes,
        "needs": needs,
        "hasGit": ctx.git.is_some(),
        "canGit": can_use_git(),
        "usingGit": !needs.is_empty() && ctx.git.is_some()
    }))
}

fn lines(diff: &git2::Diff) -> Value {
    let mut out: Vec<Value> = Vec::new();
    let mut binary = false;
    let mut cut = false;
    let _ = diff.print(DiffFormat::Patch, |delta, _hunk, line| {
        if delta.flags().is_binary() {
            binary = true;
        }
        let kind = match line.origin() {
            '+' => "+",
            '-' => "-",
            ' ' => " ",
            'H' => "@",
            'B' => {
                binary = true;
                return true;
            }
            _ => return true,
        };
        if out.len() >= MAX_LINES {
            cut = true;
            return false;
        }
        let content = String::from_utf8_lossy(line.content());
        let shown: String = content.trim_end_matches(['\n', '\r']).chars().take(2000).collect();
        out.push(json!([kind, shown]));
        true
    });
    json!({ "lines": out, "binary": binary, "cut": cut })
}

fn diff(ctx: &Ctx, body: &Value) -> Res {
    let repo = Repository::open(&ctx.path)?;
    let wanted = paths(&json!({ "paths": [text(body, "path")] }))?;
    let Some(path) = wanted.first() else { return Err(fail("Pick a file first")) };
    let tree = repo.head().ok().and_then(|head| head.peel_to_tree().ok());
    let mut options = DiffOptions::new();
    options
        .pathspec(path)
        .disable_pathspec_match(true)
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .show_untracked_content(true)
        .context_lines(3);
    let found = repo.diff_tree_to_workdir_with_index(tree.as_ref(), Some(&mut options))?;
    Ok(lines(&found))
}

fn history(ctx: &Ctx, body: &Value) -> Res {
    let repo = Repository::open(&ctx.path)?;
    let skip = body.get("skip").and_then(Value::as_u64).unwrap_or(0) as usize;
    let mut walk = repo.revwalk()?;
    walk.set_sorting(Sort::TIME)?;
    if walk.push_head().is_err() {
        return Ok(json!({ "commits": [], "more": false }));
    }
    let fresh = unpushed(&repo, 1000);
    let mut commits = Vec::new();
    let mut more = false;
    for oid in walk.skip(skip).flatten() {
        if commits.len() >= PAGE {
            more = true;
            break;
        }
        let Ok(commit) = repo.find_commit(oid) else { continue };
        commits.push(json!({
            "sha": oid.to_string(),
            "summary": commit.summary().unwrap_or(""),
            "author": commit.author().name().unwrap_or(""),
            "time": commit.time().seconds(),
            "unpushed": fresh.contains(&oid)
        }));
    }
    Ok(json!({ "commits": commits, "more": more }))
}

fn commit_diff(ctx: &Ctx, body: &Value) -> Res {
    let repo = Repository::open(&ctx.path)?;
    let commit = repo.find_commit(Oid::from_str(text(body, "sha")).map_err(|_| fail("Pick a commit first"))?)?;
    let tree = commit.tree()?;
    let parent = commit.parent(0).ok().and_then(|parent| parent.tree().ok());
    let mut options = DiffOptions::new();
    options.context_lines(3);
    let wanted = text(body, "path");
    if !wanted.is_empty() {
        let clean = paths(&json!({ "paths": [wanted] }))?;
        options.pathspec(&clean[0]).disable_pathspec_match(true);
    }
    let found = repo.diff_tree_to_tree(parent.as_ref(), Some(&tree), Some(&mut options))?;
    if !wanted.is_empty() {
        return Ok(lines(&found));
    }
    let files: Vec<Value> = found
        .deltas()
        .take(MAX_FILES)
        .filter_map(|delta| {
            let path = delta.new_file().path().or(delta.old_file().path())?.to_string_lossy().replace('\\', "/");
            let kind = match delta.status() {
                git2::Delta::Added => "new",
                git2::Delta::Deleted => "deleted",
                _ => "modified",
            };
            Some(json!({ "path": path, "status": kind }))
        })
        .collect();
    Ok(json!({
        "sha": commit.id().to_string(),
        "summary": commit.summary().unwrap_or(""),
        "body": commit.body().unwrap_or(""),
        "author": commit.author().name().unwrap_or(""),
        "time": commit.time().seconds(),
        "parents": commit.parent_count(),
        "files": files
    }))
}

fn message(body: &Value) -> Res<String> {
    let summary = text(body, "summary");
    if summary.is_empty() {
        return Err(fail("Write a summary first"));
    }
    let description = text(body, "description");
    Ok(if description.is_empty() { summary.to_string() } else { format!("{summary}\n\n{description}") })
}

fn marked(repo: &Repository) -> Option<String> {
    let dir = repo.workdir()?;
    conflicted(repo).into_iter().find(|name| {
        std::fs::read_to_string(dir.join(name)).map(|text| text.lines().any(|line| line.starts_with("<<<<<<< "))).unwrap_or(false)
    })
}

fn merge_heads(repo: &Repository) -> Vec<Oid> {
    std::fs::read_to_string(repo.path().join("MERGE_HEAD"))
        .map(|text| text.lines().filter_map(|line| Oid::from_str(line.trim()).ok()).collect())
        .unwrap_or_default()
}

fn every_change(repo: &Repository) -> Res<Vec<String>> {
    let mut options = StatusOptions::new();
    options.include_untracked(true).recurse_untracked_dirs(true).include_ignored(false).exclude_submodules(true);
    let statuses = repo.statuses(Some(&mut options))?;
    Ok(statuses
        .iter()
        .filter(|entry| kind(entry.status()).is_some())
        .filter_map(|entry| entry.path().map(String::from))
        .filter(|path| !path.ends_with('/'))
        .collect())
}

fn commit(ctx: &Ctx, body: &Value, git: Option<&Path>) -> Res {
    let repo = Repository::open(&ctx.path)?;
    let message = message(body)?;
    let special = repo.state() != RepositoryState::Clean;
    let all = body["all"] == true;
    if all && special {
        return Err(fail("A merge is waiting here. Finish it in the Repo tab first."));
    }
    let wanted = if all { every_change(&repo)? } else { paths(body)? };
    if let Some(name) = marked(&repo) {
        return Err(fail(format!("{name} still has conflict markers. Fix the file first.")));
    }
    if !special && wanted.is_empty() {
        return Err(fail(if all { "There is nothing to commit" } else { "Tick at least one file to commit" }));
    }
    if let Some(git) = git {
        if special {
            run_git(ctx, git, &["add", "-A"])?;
        } else {
            run_git(ctx, git, &["reset", "-q"])?;
            for group in wanted.chunks(100) {
                let mut args = vec!["add", "-A", "--"];
                args.extend(group.iter().map(String::as_str));
                run_git(ctx, git, &args)?;
            }
        }
        run_git(ctx, git, &["commit", "-m", &message])?;
        return Ok(json!({}));
    }
    let signature = signature(&repo, ctx)?;
    let head = repo.head().ok().and_then(|head| head.peel_to_commit().ok());
    let mut index = repo.index()?;
    let mut parents = Vec::new();
    if let Some(commit) = &head {
        parents.push(commit.clone());
    }
    if special {
        index.add_all(["*"], IndexAddOption::DEFAULT, None)?;
        index.update_all(["*"], None)?;
        for oid in merge_heads(&repo) {
            parents.push(repo.find_commit(oid)?);
        }
    } else {
        match &head {
            Some(commit) => index.read_tree(&commit.tree()?)?,
            None => index.clear()?,
        }
        let dir = repo.workdir().ok_or_else(|| fail("This copy has no working folder"))?;
        for path in &wanted {
            if dir.join(path).symlink_metadata().is_ok() {
                index.add_path(Path::new(path))?;
            } else {
                let _ = index.remove_path(Path::new(path));
            }
        }
    }
    index.write()?;
    let tree = repo.find_tree(index.write_tree()?)?;
    if let (Some(commit), false) = (&head, special) {
        if commit.tree_id() == tree.id() {
            return Err(fail("Those files have no changes to commit"));
        }
    }
    let refs: Vec<&git2::Commit> = parents.iter().collect();
    repo.commit(Some("HEAD"), &signature, &signature, &message, &tree, &refs)?;
    if special {
        repo.cleanup_state()?;
    }
    Ok(json!({}))
}

fn undo(ctx: &Ctx) -> Res {
    let repo = Repository::open(&ctx.path)?;
    let head = repo.head()?.peel_to_commit()?;
    if !unpushed(&repo, 1000).contains(&head.id()) {
        return Err(fail("That commit is already on GitHub. Use Revert in History instead."));
    }
    if head.parent_count() != 1 {
        return Err(fail("This commit cannot be undone here"));
    }
    let parent = head.parent(0)?;
    repo.reset(parent.as_object(), ResetType::Soft, None)?;
    Ok(json!({ "summary": head.summary().unwrap_or(""), "description": head.body().unwrap_or("") }))
}

fn https_only(repo: &Repository) -> Res<()> {
    let url = origin_url(repo);
    if url.is_empty() {
        return Err(fail("This copy has no link to GitHub (no \"origin\" remote)"));
    }
    if !url.starts_with("https://") {
        return Err(fail("This copy connects to GitHub over SSH. Install Git and AEMU will use it for this repository."));
    }
    Ok(())
}

fn fetch_in(repo: &Repository, ctx: &Ctx) -> Res<()> {
    https_only(repo)?;
    let mut remote = repo.find_remote("origin")?;
    let mut options = FetchOptions::new();
    options.remote_callbacks(creds(&ctx.token));
    options.prune(FetchPrune::On);
    remote.fetch(&[] as &[&str], Some(&mut options), None)?;
    Ok(())
}

fn fetch(ctx: &Ctx, git: Option<&Path>) -> Res {
    if let Some(git) = git {
        run_git(ctx, git, &["fetch", "--prune", "origin"])?;
        return Ok(json!({}));
    }
    let repo = Repository::open(&ctx.path)?;
    fetch_in(&repo, ctx)?;
    Ok(json!({}))
}

fn push(ctx: &Ctx, git: Option<&Path>) -> Res {
    let repo = Repository::open(&ctx.path)?;
    let branch = on_branch(&repo)?;
    if let Some(git) = git {
        run_git(ctx, git, &["push", "-u", "origin", &branch])?;
        return Ok(json!({ "branch": branch }));
    }
    https_only(&repo)?;
    let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
    let rejected: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
    {
        let mut callbacks = creds(&ctx.token);
        callbacks.push_update_reference(|_name, status| {
            if let Some(reason) = status {
                *rejected.borrow_mut() = Some(reason.to_string());
            }
            Ok(())
        });
        let mut options = PushOptions::new();
        options.remote_callbacks(callbacks);
        let mut remote = repo.find_remote("origin")?;
        remote.push(&[refspec.as_str()], Some(&mut options))?;
    }
    if let Some(reason) = rejected.into_inner() {
        return Err(fail(format!("GitHub refused the push: {reason}")));
    }
    if let Ok(mut local) = repo.find_branch(&branch, BranchType::Local) {
        if local.upstream().is_err() {
            let _ = local.set_upstream(Some(&format!("origin/{branch}")));
        }
    }
    Ok(json!({ "branch": branch }))
}

fn merge_in(repo: &Repository, ctx: &Ctx, theirs: &AnnotatedCommit, label: &str) -> Res {
    let (analysis, _) = repo.merge_analysis(&[theirs])?;
    if analysis.is_up_to_date() {
        return Ok(json!({ "result": "current" }));
    }
    let branch = on_branch(repo)?;
    let name = format!("refs/heads/{branch}");
    if analysis.is_fast_forward() || analysis.is_unborn() {
        let target = repo.find_object(theirs.id(), None)?;
        repo.checkout_tree(&target, Some(CheckoutBuilder::new().safe()))?;
        repo.reference(&name, theirs.id(), true, "fast-forward")?;
        repo.set_head(&name)?;
        return Ok(json!({ "result": "updated" }));
    }
    repo.merge(&[theirs], None, Some(CheckoutBuilder::new().safe()))?;
    let mut index = repo.index()?;
    if index.has_conflicts() {
        return Ok(json!({ "result": "conflicts", "files": conflicted(repo) }));
    }
    let signature = signature(repo, ctx)?;
    let tree = repo.find_tree(index.write_tree()?)?;
    let ours = repo.head()?.peel_to_commit()?;
    let other = repo.find_commit(theirs.id())?;
    repo.commit(Some("HEAD"), &signature, &signature, &format!("Merge {label} into {branch}"), &tree, &[&ours, &other])?;
    repo.cleanup_state()?;
    Ok(json!({ "result": "merged" }))
}

fn after_git_merge(ctx: &Ctx, result: Res<String>) -> Res {
    match result {
        Ok(_) => Ok(json!({ "result": "merged" })),
        Err(error) => {
            let repo = Repository::open(&ctx.path)?;
            let files = conflicted(&repo);
            if files.is_empty() {
                Err(error)
            } else {
                Ok(json!({ "result": "conflicts", "files": files }))
            }
        }
    }
}

fn pull(ctx: &Ctx, git: Option<&Path>) -> Res {
    if let Some(git) = git {
        return after_git_merge(ctx, run_git(ctx, git, &["pull", "--no-rebase", "--no-edit"]));
    }
    let repo = Repository::open(&ctx.path)?;
    fetch_in(&repo, ctx)?;
    let branch = on_branch(&repo)?;
    let local = repo.find_branch(&branch, BranchType::Local).map_err(|_| fail("This branch has no commits yet"))?;
    let upstream = local.upstream().map_err(|_| fail("This branch is not on GitHub yet. Push it first."))?;
    let label = upstream.name().ok().flatten().unwrap_or("GitHub").to_string();
    let theirs = repo.reference_to_annotated_commit(upstream.get())?;
    merge_in(&repo, ctx, &theirs, &label)
}

fn resolve<'a>(repo: &'a Repository, name: &str) -> Res<git2::Reference<'a>> {
    if let Ok(found) = repo.find_branch(name, BranchType::Local) {
        return Ok(found.into_reference());
    }
    repo.find_branch(&format!("origin/{name}"), BranchType::Remote)
        .map(|found| found.into_reference())
        .map_err(|_| fail(format!("There is no branch called {name}")))
}

fn merge(ctx: &Ctx, body: &Value, git: Option<&Path>) -> Res {
    let from = branch_name(body, "from")?;
    let repo = Repository::open(&ctx.path)?;
    let reference = resolve(&repo, &from)?;
    if let Some(git) = git {
        let target = reference.name().unwrap_or("").to_string();
        return after_git_merge(ctx, run_git(ctx, git, &["merge", "--no-edit", &target]));
    }
    let theirs = repo.reference_to_annotated_commit(&reference)?;
    merge_in(&repo, ctx, &theirs, &from)
}

fn compare(ctx: &Ctx, body: &Value) -> Res {
    let with = branch_name(body, "with")?;
    let repo = Repository::open(&ctx.path)?;
    let other = resolve(&repo, &with)?.target().ok_or_else(|| fail("That branch has no commits"))?;
    let ours = head_oid(&repo).ok_or_else(|| fail("This branch has no commits yet"))?;
    let (ahead, behind) = repo.graph_ahead_behind(ours, other)?;
    let mut walk = repo.revwalk()?;
    walk.push(other)?;
    walk.hide(ours)?;
    let incoming: Vec<String> = walk
        .flatten()
        .take(10)
        .filter_map(|oid| repo.find_commit(oid).ok().map(|commit| commit.summary().unwrap_or("").to_string()))
        .collect();
    Ok(json!({ "ahead": ahead, "behind": behind, "incoming": incoming }))
}

fn checkout(ctx: &Ctx, body: &Value, git: Option<&Path>) -> Res {
    let name = branch_name(body, "name")?;
    let stash = body.get("stash").and_then(Value::as_bool).unwrap_or(false);
    let mut repo = Repository::open(&ctx.path)?;
    let label = format!("AEMU: set aside on {}", current(&repo).unwrap_or_default());
    if let Some(git) = git {
        if stash {
            run_git(ctx, git, &["stash", "push", "-u", "-m", &label])?;
        }
        run_git(ctx, git, &["checkout", &name])?;
        return Ok(json!({}));
    }
    if stash {
        let signature = signature(&repo, ctx)?;
        repo.stash_save(&signature, &label, Some(StashFlags::INCLUDE_UNTRACKED))?;
    }
    let repo = repo;
    if repo.find_branch(&name, BranchType::Local).is_err() {
        let remote = repo
            .find_branch(&format!("origin/{name}"), BranchType::Remote)
            .map_err(|_| fail(format!("There is no branch called {name} on this PC. Fetch first.")))?;
        let commit = remote.get().peel_to_commit()?;
        let mut made = repo.branch(&name, &commit, false)?;
        let _ = made.set_upstream(Some(&format!("origin/{name}")));
    }
    let reference = format!("refs/heads/{name}");
    let target = repo.revparse_single(&reference)?;
    repo.checkout_tree(&target, Some(CheckoutBuilder::new().safe()))?;
    repo.set_head(&reference)?;
    Ok(json!({}))
}

fn unstash(ctx: &Ctx, git: Option<&Path>) -> Res {
    if let Some(git) = git {
        run_git(ctx, git, &["stash", "pop"])?;
        return Ok(json!({}));
    }
    let mut repo = Repository::open(&ctx.path)?;
    repo.stash_pop(0, None)?;
    Ok(json!({}))
}

fn branch_new(ctx: &Ctx, body: &Value) -> Res {
    let name = branch_name(body, "name")?;
    let repo = Repository::open(&ctx.path)?;
    let head = repo.head().map_err(|_| fail("Make a first commit before adding branches"))?.peel_to_commit()?;
    repo.branch(&name, &head, false).map_err(|error| {
        if error.code() == ErrorCode::Exists {
            fail(format!("There is already a branch called {name}"))
        } else {
            error.into()
        }
    })?;
    repo.set_head(&format!("refs/heads/{name}"))?;
    Ok(json!({}))
}

fn branch_rename(ctx: &Ctx, body: &Value) -> Res {
    let name = branch_name(body, "name")?;
    let to = branch_name(body, "to")?;
    let repo = Repository::open(&ctx.path)?;
    let mut found = repo.find_branch(&name, BranchType::Local).map_err(|_| fail(format!("There is no branch called {name} on this PC")))?;
    found.rename(&to, false)?;
    Ok(json!({}))
}

fn branch_delete(ctx: &Ctx, body: &Value) -> Res {
    let name = branch_name(body, "name")?;
    let repo = Repository::open(&ctx.path)?;
    if current(&repo).as_deref() == Some(name.as_str()) {
        return Err(fail("Switch to another branch before deleting this one"));
    }
    let mut found = repo.find_branch(&name, BranchType::Local).map_err(|_| fail(format!("There is no branch called {name} on this PC")))?;
    found.delete()?;
    Ok(json!({}))
}

fn discard(ctx: &Ctx, body: &Value, git: Option<&Path>) -> Res {
    let repo = Repository::open(&ctx.path)?;
    let dir = repo.workdir().ok_or_else(|| fail("This copy has no working folder"))?.to_path_buf();
    let head = repo.head().ok().and_then(|head| head.peel_to_commit().ok());
    let tree = head.as_ref().and_then(|commit| commit.tree().ok());
    let mut tracked: Vec<String> = Vec::new();
    for path in paths(body)? {
        let known = tree.as_ref().map(|tree| tree.get_path(Path::new(&path)).is_ok()).unwrap_or(false);
        if known {
            tracked.push(path);
        } else {
            let _ = std::fs::remove_file(dir.join(&path));
            if let Ok(mut index) = repo.index() {
                let _ = index.remove_path(Path::new(&path));
                let _ = index.write();
            }
        }
    }
    if tracked.is_empty() {
        return Ok(json!({}));
    }
    if let Some(git) = git {
        for group in tracked.chunks(100) {
            let mut args = vec!["checkout", "HEAD", "--"];
            args.extend(group.iter().map(String::as_str));
            run_git(ctx, git, &args)?;
        }
        return Ok(json!({}));
    }
    let Some(commit) = head else { return Ok(json!({})) };
    repo.reset_default(Some(commit.as_object()), tracked.iter())?;
    let mut options = CheckoutBuilder::new();
    options.force().disable_pathspec_match(true);
    for path in &tracked {
        options.path(path);
    }
    repo.checkout_head(Some(&mut options))?;
    Ok(json!({}))
}

fn abort(ctx: &Ctx, git: Option<&Path>) -> Res {
    if let Some(git) = git {
        run_git(ctx, git, &["reset", "--hard", "HEAD"])?;
        return Ok(json!({}));
    }
    let repo = Repository::open(&ctx.path)?;
    let head = repo.head()?.peel_to_commit()?;
    repo.reset(head.as_object(), ResetType::Hard, None)?;
    repo.cleanup_state()?;
    Ok(json!({}))
}

fn revert(ctx: &Ctx, body: &Value, git: Option<&Path>) -> Res {
    let repo = Repository::open(&ctx.path)?;
    let commit = repo.find_commit(Oid::from_str(text(body, "sha")).map_err(|_| fail("Pick a commit first"))?)?;
    if commit.parent_count() > 1 {
        return Err(fail("A merge commit cannot be reverted here"));
    }
    let sha = commit.id().to_string();
    if let Some(git) = git {
        return after_git_merge(ctx, run_git(ctx, git, &["revert", "--no-edit", &sha])).map(|_| json!({ "result": "reverted" }));
    }
    repo.revert(&commit, None)?;
    let mut index = repo.index()?;
    if index.has_conflicts() {
        return Ok(json!({ "result": "conflicts", "files": conflicted(&repo) }));
    }
    let signature = signature(&repo, ctx)?;
    let tree = repo.find_tree(index.write_tree()?)?;
    let head = repo.head()?.peel_to_commit()?;
    let message = format!("Revert \"{}\"\n\nThis reverts commit {sha}.", commit.summary().unwrap_or(""));
    repo.commit(Some("HEAD"), &signature, &signature, &message, &tree, &[&head])?;
    repo.cleanup_state()?;
    Ok(json!({ "result": "reverted" }))
}

pub fn clone(ctx: &Ctx, url: &str) -> Res<()> {
    let mut options = FetchOptions::new();
    options.remote_callbacks(creds(&ctx.token));
    let repo = git2::build::RepoBuilder::new().fetch_options(options).clone(url, &ctx.path)?;
    if needs(&repo).contains(&"lfs") {
        if let Some(git) = &ctx.git {
            let _ = run_git(ctx, git, &["lfs", "pull"]);
        }
    }
    Ok(())
}

pub fn unpublished(path: &Path) -> Option<PathBuf> {
    match Repository::open(path).or_else(|_| Repository::discover(path)) {
        Ok(repo) if origin_url(&repo).is_empty() => repo.workdir().map(Path::to_path_buf),
        Ok(_) => None,
        Err(_) => path.is_dir().then(|| path.to_path_buf()),
    }
}

fn looks_secret(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    let ending = [".jks", ".keystore", ".p8", ".p12", ".pfx", ".pem", ".key", ".mobileprovision"].iter().any(|end| name.ends_with(end));
    let env = (name == ".env" || name.starts_with(".env.")) && ![".example", ".sample", ".template"].iter().any(|end| name.ends_with(end));
    let account = name.ends_with(".json") && (name.contains("service-account") || name.contains("service_account") || name == "credentials.json");
    ending || env || account
}

pub fn start(ctx: &Ctx, url: &str) -> Res {
    let repo = match Repository::open(&ctx.path) {
        Ok(repo) => repo,
        Err(_) => {
            let mut options = git2::RepositoryInitOptions::new();
            options.initial_head("main").no_reinit(true).external_template(false);
            Repository::init_opts(&ctx.path, &options)?
        }
    };
    if origin_url(&repo).is_empty() {
        repo.remote("origin", url)?;
    }
    let mut files = 0;
    let mut large: Vec<String> = Vec::new();
    let mut secret: Vec<String> = Vec::new();
    let mut problem = None;
    if head_oid(&repo).is_none() {
        let attributes = ctx.path.join(".gitattributes");
        if !attributes.exists() {
            std::fs::write(&attributes, "* text=auto\n").map_err(|error| fail(format!("Could not write .gitattributes: {error}")))?;
        }
        let found = every_change(&repo)?;
        large = found
            .iter()
            .filter(|path| ctx.path.join(path).metadata().map(|data| data.len() > 100 * 1024 * 1024).unwrap_or(false))
            .cloned()
            .collect();
        secret = found.iter().filter(|path| looks_secret(path)).cloned().collect();
        if large.is_empty() && !found.is_empty() {
            let git = if needs(&repo).is_empty() { None } else { ctx.git.as_deref() };
            match commit(ctx, &json!({ "summary": "Initial commit", "all": true }), git) {
                Ok(_) => files = found.len(),
                Err(error) => problem = Some(error.message),
            }
        }
    }
    Ok(json!({ "files": files, "large": large, "secret": secret, "problem": problem, "commits": head_oid(&repo).is_some() }))
}

pub fn locate(path: &Path) -> Res<(PathBuf, String)> {
    let repo = Repository::open(path).or_else(|_| Repository::discover(path)).map_err(|_| fail("That folder is not a git repository"))?;
    let dir = repo.workdir().ok_or_else(|| fail("That folder is not a working copy"))?.to_path_buf();
    let full = parse_remote(&origin_url(&repo)).ok_or_else(|| fail("That folder is not linked to a GitHub repository"))?;
    Ok((dir, full))
}

fn picked<'a>(repo: &'a Repository, body: &Value) -> Res<git2::Commit<'a>> {
    Ok(repo.find_commit(Oid::from_str(text(body, "sha")).map_err(|_| fail("Pick a commit first"))?)?)
}

fn clean_tree(repo: &Repository) -> Res<()> {
    let mut options = git2::StatusOptions::new();
    options.include_untracked(false).include_ignored(false);
    if repo.statuses(Some(&mut options))?.iter().any(|entry| entry.status() != git2::Status::CURRENT) {
        return Err(fail("Commit or discard your changes first"));
    }
    Ok(())
}

fn all_unpushed(repo: &Repository, from: Oid, until: Oid) -> Res<bool> {
    let mut every = repo.revwalk()?;
    every.push(from)?;
    every.hide(until)?;
    let total = every.count();
    let mut local = repo.revwalk()?;
    local.push(from)?;
    local.hide(until)?;
    let _ = local.hide_glob("refs/remotes/*");
    Ok(total == local.count())
}

fn branch_at(ctx: &Ctx, body: &Value) -> Res {
    let name = branch_name(body, "name")?;
    let repo = Repository::open(&ctx.path)?;
    let commit = picked(&repo, body)?;
    clean_tree(&repo)?;
    repo.branch(&name, &commit, false).map_err(|error| {
        if error.code() == ErrorCode::Exists {
            fail(format!("There is already a branch called {name}"))
        } else {
            error.into()
        }
    })?;
    let mut safe = git2::build::CheckoutBuilder::new();
    safe.safe();
    repo.checkout_tree(commit.as_object(), Some(&mut safe))?;
    repo.set_head(&format!("refs/heads/{name}"))?;
    Ok(json!({ "branch": name }))
}

fn tag(ctx: &Ctx, body: &Value) -> Res {
    let name = branch_name(body, "name")?;
    let repo = Repository::open(&ctx.path)?;
    let commit = picked(&repo, body)?;
    repo.tag_lightweight(&name, commit.as_object(), false).map_err(|error| {
        if error.code() == ErrorCode::Exists {
            fail(format!("There is already a tag called {name}"))
        } else {
            error.into()
        }
    })?;
    Ok(json!({ "tag": name }))
}

fn checkout_commit(ctx: &Ctx, body: &Value) -> Res {
    let repo = Repository::open(&ctx.path)?;
    let commit = picked(&repo, body)?;
    clean_tree(&repo)?;
    let mut safe = git2::build::CheckoutBuilder::new();
    safe.safe();
    repo.checkout_tree(commit.as_object(), Some(&mut safe))?;
    repo.set_head_detached(commit.id())?;
    Ok(json!({}))
}

fn cherry_pick(ctx: &Ctx, body: &Value) -> Res {
    let repo = Repository::open(&ctx.path)?;
    let commit = picked(&repo, body)?;
    if commit.parent_count() > 1 {
        return Err(fail("A merge commit cannot be cherry-picked here"));
    }
    clean_tree(&repo)?;
    repo.cherrypick(&commit, None)?;
    let mut index = repo.index()?;
    if index.has_conflicts() {
        return Ok(json!({ "result": "conflicts", "files": conflicted(&repo) }));
    }
    let committer = signature(&repo, ctx)?;
    let tree = repo.find_tree(index.write_tree()?)?;
    let head = repo.head()?.peel_to_commit()?;
    repo.commit(Some("HEAD"), &commit.author(), &committer, commit.message().unwrap_or(""), &tree, &[&head])?;
    repo.cleanup_state()?;
    Ok(json!({ "result": "picked" }))
}

fn reset_to(ctx: &Ctx, body: &Value) -> Res {
    let repo = Repository::open(&ctx.path)?;
    let commit = picked(&repo, body)?;
    let head = repo.head()?.peel_to_commit()?;
    if !repo.graph_descendant_of(head.id(), commit.id()).unwrap_or(false) {
        return Err(fail("That commit is not behind the current one on this branch"));
    }
    if !all_unpushed(&repo, head.id(), commit.id())? {
        return Err(fail("Some of the commits after that one are already on GitHub, so they cannot be taken back here"));
    }
    repo.reset(commit.as_object(), git2::ResetType::Mixed, None)?;
    Ok(json!({}))
}

fn amend(ctx: &Ctx, body: &Value) -> Res {
    let summary = text(body, "summary");
    if summary.is_empty() {
        return Err(fail("Write a summary first"));
    }
    let repo = Repository::open(&ctx.path)?;
    let head = repo.head()?.peel_to_commit()?;
    if head.parent_count() == 1 && !all_unpushed(&repo, head.id(), head.parent_id(0)?)? {
        return Err(fail("That commit is already on GitHub, so its message cannot be changed here"));
    }
    let description = text(body, "description");
    let message = if description.is_empty() { summary.to_string() } else { format!("{summary}\n\n{description}") };
    let committer = signature(&repo, ctx)?;
    head.amend(Some("HEAD"), None, Some(&committer), None, Some(&message), None)?;
    Ok(json!({}))
}

fn squash(ctx: &Ctx) -> Res {
    let repo = Repository::open(&ctx.path)?;
    let head = repo.head()?.peel_to_commit()?;
    if head.parent_count() != 1 {
        return Err(fail("The latest commit cannot be squashed"));
    }
    let before = head.parent(0)?;
    if before.parent_count() != 1 {
        return Err(fail("The commit before it cannot take a squash"));
    }
    if !all_unpushed(&repo, head.id(), before.parent_id(0)?)? {
        return Err(fail("Both commits must still be only on this PC to squash them"));
    }
    let message = format!("{}\n\n{}", before.message().unwrap_or("").trim_end(), head.message().unwrap_or("").trim_end());
    let committer = signature(&repo, ctx)?;
    let tree = head.tree()?;
    let base = before.parent(0)?;
    let made = repo.commit(None, &before.author(), &committer, &message, &tree, &[&base])?;
    repo.reference(repo.head()?.name().ok_or_else(|| fail("Switch to a branch first"))?, made, true, "squash")?;
    Ok(json!({}))
}

pub fn brief(ctx: &Ctx, refresh: bool, exact: bool) -> Value {
    let Ok(repo) = Repository::open(&ctx.path) else { return json!({ "missing": true }) };
    let mut unread = None;
    if refresh {
        let wants_git = !needs(&repo).is_empty();
        let fetched = match ctx.git.as_deref().filter(|_| wants_git) {
            Some(git) => run_git(ctx, git, &["fetch", "--prune", "origin"]).map(|_| ()),
            None => fetch_in(&repo, ctx),
        };
        unread = fetched.err().map(|error| error.message);
    }
    let branch = current(&repo);
    let mut options = StatusOptions::new();
    options.include_untracked(true).recurse_untracked_dirs(false).include_ignored(false).exclude_submodules(true);
    let changes = if exact {
        every_change(&repo).map(|found| found.len()).unwrap_or(0)
    } else {
        repo.statuses(Some(&mut options)).map(|found| found.iter().filter(|entry| kind(entry.status()).is_some()).count()).unwrap_or(0)
    };
    let mut ahead = unpushed(&repo, 1000).len();
    let mut behind = 0;
    let mut upstream = false;
    if let (Some(name), Some(local)) = (&branch, head_oid(&repo)) {
        if let Ok(found) = repo.find_branch(name, BranchType::Local) {
            if let Ok(other) = found.upstream() {
                if let Some(target) = other.get().target() {
                    upstream = true;
                    if let Ok((a, b)) = repo.graph_ahead_behind(local, target) {
                        ahead = a;
                        behind = b;
                    }
                }
            }
        }
    }
    let on_github = repo.references_glob("refs/remotes/origin/*").map(|mut found| found.next().is_some()).unwrap_or(false);
    let gone = !upstream && on_github && branch.as_ref().is_some_and(|name| repo.branch_upstream_name(&format!("refs/heads/{name}")).is_ok());
    json!({
        "branch": branch,
        "changes": changes,
        "ahead": ahead,
        "behind": behind,
        "upstream": upstream,
        "gone": gone,
        "busy": repo.state() != RepositoryState::Clean,
        "unread": unread
    })
}

pub fn run(op: &str, ctx: &Ctx, body: &Value) -> Res {
    let wants_git = Repository::open(&ctx.path).map(|repo| !needs(&repo).is_empty()).unwrap_or(false);
    let git = if wants_git { ctx.git.as_deref() } else { None };
    match op {
        "gitStatus" => status(ctx),
        "gitDiff" => diff(ctx, body),
        "gitHistory" => history(ctx, body),
        "gitCommitDiff" => commit_diff(ctx, body),
        "gitCommit" => commit(ctx, body, git),
        "gitUndo" => undo(ctx),
        "gitPush" => push(ctx, git),
        "gitPull" => pull(ctx, git),
        "gitFetch" => fetch(ctx, git),
        "gitCheckout" => checkout(ctx, body, git),
        "gitUnstash" => unstash(ctx, git),
        "gitBranchNew" => branch_new(ctx, body),
        "gitBranchRename" => branch_rename(ctx, body),
        "gitBranchDelete" => branch_delete(ctx, body),
        "gitMerge" => merge(ctx, body, git),
        "gitCompare" => compare(ctx, body),
        "gitDiscard" => discard(ctx, body, git),
        "gitAbort" => abort(ctx, git),
        "gitRevert" => revert(ctx, body, git),
        "gitBranchAt" => branch_at(ctx, body),
        "gitTag" => tag(ctx, body),
        "gitCheckoutCommit" => checkout_commit(ctx, body),
        "gitCherryPick" => cherry_pick(ctx, body),
        "gitReset" => reset_to(ctx, body),
        "gitAmend" => amend(ctx, body),
        "gitSquash" => squash(ctx),
        _ => Err(Fail { status: 404, message: "Not found".into() }),
    }
}

#[cfg(test)]
mod address_tests {
    use super::parse_address;

    #[test]
    fn reads_repository_addresses() {
        for given in [
            "https://github.com/octo/Hello-World", "https://github.com/octo/Hello-World.git", "https://github.com/octo/Hello-World/", "HTTPS://GitHub.com/octo/Hello-World",
            "https://github.com/octo/Hello-World/tree/main/src", "https://github.com/octo/Hello-World?tab=readme#top", "git@github.com:octo/Hello-World.git",
            "ssh://git@github.com/octo/Hello-World.git", "github.com/octo/Hello-World", "  octo/Hello-World ", "git clone https://github.com/octo/Hello-World.git",
        ] {
            assert_eq!(parse_address(given).as_deref(), Ok("octo/Hello-World"), "{given}");
        }
        for given in ["https://github.com/octo/Hello-World.wiki.git", "https://github.com/octo/Hello-World/wiki", "https://github.com/octo/Hello-World/wiki/Some-Page", "octo/Hello-World.wiki"] {
            assert_eq!(parse_address(given).as_deref(), Ok("octo/Hello-World.wiki"), "{given}");
        }
        for given in ["", "hello", "https://github.com/octo", "https://gitlab.com/a/b", "gitlab.com/a/b", "git@gitlab.com:a/b.git", "a/b/c", "https://github.com/a/..", "https://github.com.evil.com/a/b", "a b/c"] {
            assert!(parse_address(given).is_err(), "{given}");
        }
    }
}
