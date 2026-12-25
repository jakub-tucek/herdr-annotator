use crate::process::{MAX_OUTPUT, Output};
use crate::{
    ChangedFile, CommitSummary, Comparison, DiffLine, DiffMode, Result, Scope, Snapshot, ViewSpec,
    model::hash, process,
};
use serde_json::Value;
use std::{cell::RefCell, collections::HashMap, process::Command};

const MAX_ROWS: usize = 50_000;
const MAX_DIFF_OUTPUT: usize = 8 * 1024 * 1024;

pub(crate) fn run(mut command: Command) -> Result<Output> {
    let out = process::run(&mut command, MAX_OUTPUT)?;
    if out.code != 0 {
        return Err(out.failure("herdr-core command"));
    }
    Ok(out)
}

fn hc() -> Command {
    Command::new(std::env::var_os("HERDR_ANNOTATOR_HC").unwrap_or_else(|| "hc".into()))
}

pub(crate) fn git(scope: &Scope, args: &[&str]) -> Result<Output> {
    git_with_limit(scope, args, MAX_DIFF_OUTPUT)
}

type PrefetchKey = (Option<String>, String, Vec<String>, usize);

thread_local! {
    static PREFETCHED: RefCell<HashMap<PrefetchKey, Result<Output>>> = RefCell::new(HashMap::new());
}

/// Each remote Git command is a separate `hc exec` round trip. Read-only
/// queries whose arguments are known early run together in one batch; the
/// sequential code below then consumes their outputs instead of waiting for
/// one round trip per command. Outputs are used at most once and are discarded
/// when the session ends, so a later request never sees them.
pub(crate) struct Prefetch(());

impl Prefetch {
    pub(crate) fn session() -> Self {
        PREFETCHED.with(|p| p.borrow_mut().clear());
        Self(())
    }
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        PREFETCHED.with(|p| p.borrow_mut().clear());
    }
}

// herdr-core refuses more than 16 concurrent execs across all its clients,
// and several Annotator panels may load at once.
const PREFETCH_WORKERS: usize = 10;

fn prefetch_key(scope: &Scope, args: &[&str], limit: usize) -> PrefetchKey {
    (
        scope.machine.clone(),
        scope.repo.clone(),
        args.iter().map(|&a| a.to_owned()).collect(),
        limit,
    )
}

fn prefetch(scope: &Scope, batch: &[(Vec<String>, usize)]) {
    let mut pending = Vec::new();
    for (args, diff_limit) in batch {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let key = prefetch_key(scope, &args, output_limit(&args, *diff_limit));
        if !pending.contains(&key) && !PREFETCHED.with(|p| p.borrow().contains_key(&key)) {
            pending.push(key);
        }
    }
    // A lone command gains nothing from running early.
    if pending.len() < 2 {
        return;
    }
    for chunk in pending.chunks(PREFETCH_WORKERS) {
        let outputs: Vec<Result<Output>> = std::thread::scope(|threads| {
            let workers: Vec<_> = chunk
                .iter()
                .map(|(_, _, args, limit)| {
                    threads.spawn(process::inherited_budget(move || {
                        let args: Vec<&str> = args.iter().map(String::as_str).collect();
                        process::run(&mut git_command(scope, &args), *limit)
                    }))
                })
                .collect();
            workers
                .into_iter()
                .map(|w| {
                    w.join()
                        .unwrap_or_else(|_| Err("Git worker panicked".into()))
                })
                .collect()
        });
        PREFETCHED.with(|p| p.borrow_mut().extend(chunk.iter().cloned().zip(outputs)));
    }
}

// Ref and HEAD queries do not depend on the working directory, so outputs
// fetched before the checkout root was known also answer for the root.
fn rebase_prefetched(from: &Scope, to: &Scope) {
    if from.repo == to.repo {
        return;
    }
    PREFETCHED.with(|p| {
        let mut p = p.borrow_mut();
        let moved: Vec<_> = p
            .keys()
            .filter(|(machine, repo, _, _)| *machine == from.machine && *repo == from.repo)
            .cloned()
            .collect();
        for key in moved {
            let output = p.remove(&key).expect("key listed above");
            p.insert((key.0, to.repo.clone(), key.2, key.3), output);
        }
    });
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|&a| a.to_owned()).collect()
}

fn output_limit(args: &[&str], diff_limit: usize) -> usize {
    let metadata = args.contains(&"--name-status")
        || args.contains(&"--raw")
        || args.contains(&"--numstat")
        || args.first() == Some(&"status")
        || args.first() == Some(&"for-each-ref")
        || args.first() == Some(&"log");
    if metadata {
        8 * 1024 * 1024
    } else if args.first() == Some(&"diff") {
        diff_limit
    } else {
        MAX_OUTPUT
    }
}

fn git_with_limit(scope: &Scope, args: &[&str], diff_limit: usize) -> Result<Output> {
    let limit = output_limit(args, diff_limit);
    let key = prefetch_key(scope, args, limit);
    // A failed early run may have lost a race for core capacity; run it again.
    let out = match PREFETCHED.with(|p| p.borrow_mut().remove(&key)) {
        Some(Ok(out)) if out.code == 0 || out.code == 1 => out,
        _ => run_when_core_has_room(scope, args, limit)?,
    };
    // Exit 1 is meaningful for negative Git queries and no-index diffs.
    if out.code != 0 && out.code != 1 {
        return Err(out.failure("Git command"));
    }
    Ok(out)
}

fn run_when_core_has_room(scope: &Scope, args: &[&str], limit: usize) -> Result<Output> {
    let mut delay = std::time::Duration::from_millis(50);
    loop {
        let out = process::run(&mut git_command(scope, args), limit)?;
        let refused = scope.machine.is_some()
            && out.code != 0
            && [&out.text, &out.stderr]
                .iter()
                .any(|s| s.contains("execs are running already"));
        if !refused || delay > std::time::Duration::from_millis(800) {
            return Ok(out);
        }
        std::thread::sleep(delay);
        delay *= 2;
    }
}

fn git_command(scope: &Scope, args: &[&str]) -> Command {
    let mut command = if let Some(machine) = &scope.machine {
        let mut command = hc();
        command.args([
            "exec",
            "--on",
            machine,
            "--timeout",
            "25",
            "--env",
            "GIT_TERMINAL_PROMPT=0",
            "git",
        ]);
        command
    } else {
        Command::new("git")
    };
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    command
        .args([
            "--literal-pathspecs",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "diff.autoRefreshIndex=false",
            "-C",
            &scope.repo,
        ])
        .args(args);
    command
}

pub(crate) fn required(scope: &Scope, args: &[&str]) -> Result<String> {
    let out = git(scope, args)?;
    if out.code != 0 || out.truncated {
        return Err(format!(
            "Git query failed or exceeded its size limit: {}",
            args.first().unwrap_or(&"git")
        ));
    }
    Ok(out.text)
}

pub(crate) fn canonical_scope(scope: &Scope) -> Result<Scope> {
    if scope.repo.is_empty() || scope.repo.contains('\0') {
        return Err("A checkout folder is required".into());
    }
    if scope.machine.as_ref().is_some_and(|m| {
        m.is_empty()
            || m.starts_with('-')
            || !m
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    }) {
        return Err("Invalid herdr-core machine name".into());
    }
    let root = required(scope, &["rev-parse", "--show-toplevel"])?;
    Ok(Scope {
        repo: root.trim_end_matches('\n').to_owned(),
        machine: scope.machine.clone(),
        comparison: scope.comparison.clone(),
    })
}

const REFS: [&str; 4] = [
    "for-each-ref",
    "--format=%(refname:short)",
    "refs/heads",
    "refs/remotes",
];
const RECENT_COMMITS: [&str; 6] = [
    "log",
    "-n",
    "50",
    "-z",
    "--format=%H%x1f%h%x1f%cr%x1f%s",
    "HEAD",
];
const STATUS: [&str; 5] = [
    "status",
    "--porcelain=v1",
    "-z",
    "--no-renames",
    "--untracked-files=all",
];
const ORIGIN_HEAD: [&str; 4] = [
    "symbolic-ref",
    "--quiet",
    "--short",
    "refs/remotes/origin/HEAD",
];

fn strs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

fn verify_commit(name: &str) -> Vec<String> {
    owned(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{name}^{{commit}}"),
    ])
}

fn merge_base_with_head(name: &str) -> Vec<String> {
    owned(&[
        "merge-base",
        "--end-of-options",
        &format!("{name}^{{commit}}"),
        "HEAD",
    ])
}

fn commit_parent(name: &str) -> Vec<String> {
    owned(&[
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &format!("{name}^{{commit}}^"),
    ])
}

/// The chosen base and, when already computed, its merge-base with HEAD.
fn automatic_develop(scope: &Scope, bases: &[String]) -> Result<(String, Option<Output>)> {
    if bases.iter().any(|base| base == "origin/develop") {
        let local = git(scope, &strs(&merge_base_with_head("develop")))?;
        let remote = git(scope, &strs(&merge_base_with_head("origin/develop")))?;
        if remote.code == 0
            && (local.code != 0
                || (local.text != remote.text
                    && git(
                        scope,
                        &[
                            "merge-base",
                            "--is-ancestor",
                            local.text.trim(),
                            remote.text.trim(),
                        ],
                    )?
                    .code
                        == 0))
        {
            return Ok(("origin/develop".into(), Some(remote)));
        }
        return Ok(("develop".into(), Some(local)));
    }
    Ok(("develop".into(), None))
}

fn recent_commits(scope: &Scope, head: Option<&str>) -> Result<Vec<CommitSummary>> {
    if head.is_none() {
        return Ok(Vec::new());
    }
    let out = required(scope, &RECENT_COMMITS)?;
    let mut commits = Vec::new();
    for record in out.split('\0').filter(|s| !s.is_empty()) {
        let mut fields = record.splitn(4, '\x1f');
        let (Some(sha), Some(short_sha), Some(relative_date), Some(subject)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err("Invalid Git log output".into());
        };
        commits.push(CommitSummary {
            sha: sha.to_owned(),
            short_sha: short_sha.to_owned(),
            subject: subject.to_owned(),
            relative_date: relative_date.to_owned(),
        });
    }
    Ok(commits)
}

// Ref, HEAD and base queries a snapshot may need, all known before any answer.
fn first_batch(scope: &Scope) -> Vec<(Vec<String>, usize)> {
    let mut batch = vec![
        owned(&["rev-parse", "--show-toplevel"]),
        owned(&["rev-parse", "--verify", "--quiet", "HEAD"]),
        owned(&["symbolic-ref", "--short", "-q", "HEAD"]),
        owned(&REFS),
        owned(&RECENT_COMMITS),
    ];
    match scope.comparison.mode {
        DiffMode::Branch => match &scope.comparison.base {
            Some(base) => batch.extend([verify_commit(base), merge_base_with_head(base)]),
            None => {
                batch.push(owned(&ORIGIN_HEAD));
                for base in ["develop", "origin/develop"] {
                    batch.extend([verify_commit(base), merge_base_with_head(base)]);
                }
            }
        },
        DiffMode::Commit => {
            let target = scope.comparison.commit.as_deref().unwrap_or("HEAD");
            batch.extend([verify_commit(target), commit_parent(target)]);
        }
        DiffMode::Uncommitted => (),
    }
    batch.into_iter().map(|args| (args, MAX_OUTPUT)).collect()
}

/// Diffs worth fetching alongside the file list: `None` loads a file at the
/// view's context, `Some(context)` at a wider anchor-validation context.
pub(crate) type Speculation = Vec<(String, Option<u32>)>;

fn speculated_diff(
    snapshot_scope: &Scope,
    baseline: Option<&str>,
    view: &ViewSpec,
    status: &str,
    (path, context): &(String, Option<u32>),
) -> (Vec<String>, usize) {
    match context {
        None => (
            diff_args(snapshot_scope, baseline, status, path, view.context),
            diff_limit(view, path),
        ),
        Some(context) => (
            diff_args(snapshot_scope, baseline, status, path, *context),
            MAX_DIFF_OUTPUT,
        ),
    }
}

/// `speculate` sees the resolved scope and branch and names diffs the caller
/// will load next, so they share the file list's round trip.
pub(crate) fn snapshot(
    scope: &Scope,
    view: &ViewSpec,
    speculate: impl FnOnce(&Scope, Option<&str>) -> Result<Speculation>,
) -> Result<Snapshot> {
    if view.context > 1_000_000 {
        return Err("Context must be between 0 and 1000000 lines".into());
    }
    let given = scope;
    prefetch(given, &first_batch(given));
    let mut scope = canonical_scope(given)?;
    rebase_prefetched(given, &scope);
    let head_result = git(&scope, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
    let head = (head_result.code == 0).then(|| head_result.text.trim().to_owned());
    let branch_result = git(&scope, &["symbolic-ref", "--short", "-q", "HEAD"])?;
    let branch = (branch_result.code == 0).then(|| branch_result.text.trim().to_owned());
    let bases: Vec<String> = required(&scope, &REFS)?
        .lines()
        .filter(|s| !s.ends_with("/HEAD"))
        .map(str::to_owned)
        .collect();
    let commits = recent_commits(&scope, head.as_deref())?;
    let merge_base = if scope.comparison.mode == DiffMode::Branch {
        if head.is_none() {
            return Err("Branch scope needs a commit and a base branch".into());
        }
        let mut known_merge = None;
        let base = if let Some(base) = &scope.comparison.base {
            base.clone()
        } else if bases.iter().any(|base| base == "develop") {
            // Either local or remote-tracking develop may be stale. Prefer the
            // one whose common ancestor is closer to HEAD, never upstream work
            // already present when the feature branch was created. No fetch.
            let (base, merge) = automatic_develop(&scope, &bases)?;
            known_merge = merge;
            base
        } else {
            let remote_head = git(&scope, &ORIGIN_HEAD)?;
            let default = (remote_head.code == 0).then(|| remote_head.text.trim().to_owned());
            let base = default
                .filter(|s| bases.contains(s))
                .or_else(|| {
                    [
                        "origin/develop",
                        "origin/main",
                        "origin/master",
                        "develop",
                        "main",
                        "master",
                    ]
                    .into_iter()
                    .find(|s| bases.iter().any(|b| b == s) && branch.as_deref() != Some(s))
                    .map(str::to_owned)
                })
                .ok_or("Choose a base branch; no default base is available locally")?;
            prefetch(
                &scope,
                &[
                    (verify_commit(&base), MAX_OUTPUT),
                    (merge_base_with_head(&base), MAX_OUTPUT),
                ],
            );
            base
        };
        required(&scope, &strs(&verify_commit(&base))).map_err(|_| {
            format!(
                "Base '{base}' is not available locally; choose a local ref (no automatic fetch)"
            )
        })?;
        let merge = match known_merge {
            Some(out) if out.code == 0 && !out.truncated => out.text,
            Some(_) => return Err("Base and HEAD have no common ancestor".into()),
            None => required(&scope, &strs(&merge_base_with_head(&base)))
                .map_err(|_| "Base and HEAD have no common ancestor")?,
        };
        scope.comparison.base = Some(base);
        Some(merge.trim().to_owned())
    } else {
        scope.comparison.base = None;
        None
    };
    let commit = if scope.comparison.mode == DiffMode::Commit {
        if scope.comparison.commit.is_none() && head.is_none() {
            return Err("Commit scope needs a commit".into());
        }
        let target_ref = scope
            .comparison
            .commit
            .clone()
            .unwrap_or_else(|| "HEAD".into());
        let resolved = required(&scope, &strs(&verify_commit(&target_ref)))
            .map_err(|_| format!("Commit '{target_ref}' is not available locally"))?;
        let sha = resolved.trim().to_owned();
        let parent = git(&scope, &strs(&commit_parent(&target_ref)))?;
        scope.comparison.commit = Some(sha.clone());
        Some((sha, parent))
    } else {
        scope.comparison.commit = None;
        None
    };
    let (commit, baseline) = if let Some((sha, parent)) = commit {
        let baseline = if parent.code == 0 {
            parent.text.trim().to_owned()
        } else {
            // The root commit compares against the empty tree. hash-object reads
            // only; without -w it never creates an object or changes the index.
            required(&scope, &["hash-object", "-t", "tree", "/dev/null"])?
                .trim()
                .to_owned()
        };
        (Some(sha), Some(baseline))
    } else {
        (None, merge_base.clone().or(head.clone()))
    };
    let changed_args = baseline.as_deref().map(|base| {
        let mut args = owned(&[
            "diff",
            "--raw",
            "--numstat",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            base,
        ]);
        args.extend(commit.clone());
        args.push("--".into());
        args
    });
    let mut planned: Speculation = speculate(&scope, branch.as_deref())?;
    if let Some(file) = &view.file {
        planned.insert(0, (file.clone(), None));
    }
    let mut batch: Vec<_> = changed_args
        .iter()
        .cloned()
        .chain((scope.comparison.mode != DiffMode::Commit).then(|| owned(&STATUS)))
        .map(|args| (args, MAX_OUTPUT))
        .collect();
    if baseline.is_some() {
        // Assume tracked files; an untracked one is fetched once its status is known.
        batch.extend(
            planned
                .iter()
                .map(|plan| speculated_diff(&scope, baseline.as_deref(), view, "M", plan)),
        );
    }
    prefetch(&scope, &batch);
    let mut entries = std::collections::BTreeMap::<String, (String, LineStats)>::new();
    let mut nested = std::collections::HashSet::<String>::new();
    let mut uncommitted = std::collections::HashSet::<String>::new();
    if let Some(args) = &changed_args {
        let changed = required(&scope, &strs(args))?;
        entries.extend(changed_entries(&changed)?);
    }
    if scope.comparison.mode != DiffMode::Commit {
        let status = required(&scope, &STATUS)?;
        for entry in status.split('\0').filter(|s| !s.is_empty()) {
            if entry.len() < 4 || !entry.is_char_boundary(3) {
                return Err("Invalid Git status record".into());
            }
            if head.is_some() && !entry.ends_with('/') {
                uncommitted.insert(entry[3..].to_owned());
            }
            if baseline.is_none() || entry.starts_with("?? ") {
                // Git reports an untracked nested repository as `dir/` and never
                // lists its contents.
                let path = entry[3..].strip_suffix('/').inspect(|path| {
                    nested.insert((*path).to_owned());
                });
                entries.insert(
                    path.unwrap_or(&entry[3..]).to_owned(),
                    (entry[..2].to_owned(), None),
                );
            }
        }
    }
    let untracked: Vec<&String> = entries
        .iter()
        .filter(|(path, (xy, _))| xy == "??" && !nested.contains(*path))
        .map(|(path, _)| path)
        .collect();
    let selected = view
        .file
        .as_ref()
        .filter(|path| entries.contains_key(*path))
        .cloned()
        .or_else(|| entries.keys().next().cloned());
    let mut batch: Vec<_> = untracked
        .chunks(UNTRACKED_CHUNK)
        .map(|chunk| (untracked_count_args(chunk), MAX_OUTPUT))
        .collect();
    batch.extend(
        selected
            .iter()
            .map(|path| (path.clone(), None))
            .chain(planned)
            .filter_map(|plan| {
                let (status, _) = entries.get(&plan.0).filter(|_| !nested.contains(&plan.0))?;
                Some(speculated_diff(
                    &scope,
                    baseline.as_deref(),
                    view,
                    status,
                    &plan,
                ))
            }),
    );
    prefetch(&scope, &batch);
    let new_lines = if untracked.is_empty() {
        Default::default()
    } else {
        untracked_line_counts(&scope, &untracked)?
    };
    let limited = false;
    let mut files = Vec::new();
    for (path, (xy, stats)) in &entries {
        if !safe_path(path) {
            return Err("Git returned an invalid relative path".into());
        }
        let stats = stats.or_else(|| new_lines.get(path).map(|&n| (n, 0)));
        let file = ChangedFile {
            path: path.to_owned(),
            status: xy.to_owned(),
            added: stats.map(|s| s.0),
            removed: stats.map(|s| s.1),
            rows: Vec::new(),
            note: nested
                .contains(path)
                .then(|| "Separate Git repository or worktree inside this checkout".into()),
            truncated: false,
            loaded: nested.contains(path),
            uncommitted: uncommitted.contains(path),
        };
        files.push(file);
    }
    let mut snapshot = Snapshot {
        scope,
        branch,
        head,
        revision: String::new(),
        files,
        limited,
        bases,
        commits,
        merge_base,
        baseline,
        view: ViewSpec {
            file: selected.clone(),
            context: view.context,
            large_diff: view.large_diff,
        },
    };
    if let Some(path) = selected {
        hydrate(&mut snapshot, &[path])?;
    }
    seal(&mut snapshot)?;
    Ok(snapshot)
}

type LineStats = Option<(u32, u32)>;

fn changed_entries(
    output: &str,
) -> Result<std::collections::BTreeMap<String, (String, LineStats)>> {
    let mut raw = std::collections::BTreeMap::new();
    let mut content_changes = std::collections::HashMap::<String, LineStats>::new();
    let mut records = output.split_terminator('\0');
    while let Some(record) = records.next() {
        if let Some(metadata) = record.strip_prefix(':') {
            let fields: Vec<_> = metadata.split_ascii_whitespace().collect();
            if fields.len() != 5 {
                return Err("Invalid Git raw diff output".into());
            }
            let path = records.next().ok_or("Missing Git raw diff path")?;
            let structural = fields[0] != fields[1] || fields[4] != "M" || fields[0] == "160000";
            raw.insert(path.to_owned(), (fields[4].to_owned(), structural));
        } else {
            let mut fields = record.splitn(3, '\t');
            let (added, removed) = (fields.next(), fields.next());
            let path = fields.next().ok_or("Invalid Git numstat output")?;
            // Binary files report "-" counts.
            let stats = added
                .and_then(|a| a.parse().ok())
                .zip(removed.and_then(|r| r.parse().ok()));
            content_changes.insert(path.to_owned(), stats);
        }
    }
    // Without index refresh, raw/name-status can report M solely from stat/index
    // differences even when content equals the comparison base. Numstat computes
    // the actual content diff without updating the index. Keep mode-only changes
    // and submodules too, even when no line counts are emitted.
    Ok(raw
        .into_iter()
        .filter_map(|(path, (status, structural))| {
            let stats = content_changes.get(&path).copied();
            (structural || stats.is_some()).then(|| (path, (status, stats.flatten())))
        })
        .collect())
}

const UNTRACKED_CHUNK: usize = 200;

fn untracked_count_args(paths: &[&String]) -> Vec<String> {
    let mut args = owned(&["grep", "-z", "-c", "-I", "--untracked", "-e", "", "--"]);
    args.extend(paths.iter().map(|p| p.to_string()));
    args
}

// No external diff drivers, textconv, index updates, staging or private Git refs.
fn diff_args(
    scope: &Scope,
    baseline: Option<&str>,
    status: &str,
    path: &str,
    context: u32,
) -> Vec<String> {
    let unified = format!("--unified={context}");
    match baseline {
        Some(baseline) if status != "??" => {
            let mut args = owned(&["diff", baseline]);
            if scope.comparison.mode == DiffMode::Commit {
                args.extend(scope.comparison.commit.clone());
            }
            args.extend(owned(&[
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-renames",
                &unified,
                "--",
                path,
            ]));
            args
        }
        _ => owned(&[
            "diff",
            "--no-index",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            &unified,
            "--",
            "/dev/null",
            path,
        ]),
    }
}

fn diff_limit(view: &ViewSpec, path: &str) -> usize {
    if view.large_diff && view.file.as_deref() == Some(path) {
        MAX_DIFF_OUTPUT
    } else {
        MAX_OUTPUT
    }
}

// Line counts of new untracked files, without reading them into the snapshot or
// touching the index. Binary and empty files are absent from grep's output.
fn untracked_line_counts(
    scope: &Scope,
    paths: &[&String],
) -> Result<std::collections::HashMap<String, u32>> {
    let mut counts = std::collections::HashMap::new();
    for chunk in paths.chunks(UNTRACKED_CHUNK) {
        let out = git(scope, &strs(&untracked_count_args(chunk)))?;
        if out.truncated {
            break;
        }
        for line in out.text.lines() {
            if let Some((path, count)) = line.split_once('\0')
                && let Ok(count) = count.parse()
            {
                counts.insert(path.to_owned(), count);
            }
        }
    }
    Ok(counts)
}

pub(crate) fn hydrate(snapshot: &mut Snapshot, paths: &[String]) -> Result<()> {
    let scope = &snapshot.scope;
    let baseline = snapshot.baseline.as_deref();
    let view = &snapshot.view;
    let batch: Vec<_> = snapshot
        .files
        .iter()
        .filter(|f| !f.loaded && paths.contains(&f.path))
        .map(|f| {
            (
                diff_args(scope, baseline, &f.status, &f.path, view.context),
                diff_limit(view, &f.path),
            )
        })
        .collect();
    prefetch(scope, &batch);
    let mut budget = MAX_DIFF_OUTPUT.saturating_sub(
        snapshot
            .files
            .iter()
            .flat_map(|f| &f.rows)
            .map(|r| r.text.len())
            .sum::<usize>(),
    );
    for file in &mut snapshot.files {
        if file.loaded || !paths.contains(&file.path) {
            continue;
        }
        file.loaded = true;
        if budget == 0 {
            file.truncated = true;
            file.note = Some("Preview budget reached; select this file to load it first".into());
            continue;
        }
        let path = file.path.as_str();
        let args = diff_args(scope, baseline, &file.status, path, view.context);
        let no_index = args.iter().any(|a| a == "--no-index");
        let large = view.large_diff && view.file.as_deref() == Some(path);
        let out = git_with_limit(scope, &strs(&args), diff_limit(view, path))?;
        if out.code != 0 && !(no_index && out.code == 1) {
            return Err(format!(
                "Cannot load diff for {}: {}",
                file.path,
                out.text.trim()
            ));
        }
        if !large && (out.truncated || out.text.lines().count() > 2020) {
            file.truncated = true;
            file.note = Some("Large diff hidden. Choose Load large diff to read it.".into());
            continue;
        }
        let too_wide = out.text.lines().any(|line| line.len() > 8192);
        if too_wide {
            file.truncated = true;
            file.note = Some("Diff contains lines over 8192 bytes; file notes only".into());
            budget = budget.saturating_sub(out.text.len());
        } else {
            let limited = out.truncated || out.text.len() > budget;
            let patch = if limited {
                let mut end = out.text.len().min(budget);
                while !out.text.is_char_boundary(end) {
                    end -= 1;
                }
                let prefix = &out.text[..end];
                &prefix[..prefix.rfind('\n').map_or(0, |i| i + 1)]
            } else {
                &out.text
            };
            file.rows = parse_diff(patch)?;
            budget = budget.saturating_sub(out.text.len());
            if limited {
                file.truncated = true;
                file.note = Some("Showing the first 8 MiB of this diff; file notes only".into());
            }
            if !large && file.rows.len() > 2000 {
                file.rows.clear();
                file.truncated = true;
                file.note = Some("Large diff hidden. Choose Load large diff to read it.".into());
            } else if file.rows.len() > MAX_ROWS {
                file.rows.truncate(MAX_ROWS);
                file.truncated = true;
                file.note = Some(format!(
                    "Only the first {MAX_ROWS} rows are shown; file notes only"
                ));
            }
            if file.rows.is_empty() && !file.truncated {
                file.note = Some("Binary, mode-only, submodule, or no text diff".into());
            }
        }
    }
    Ok(())
}

pub(crate) fn seal(snapshot: &mut Snapshot) -> Result<()> {
    snapshot.revision.clear();
    // Exclude time-varying commit picker metadata (relative dates) from revision hashing.
    let commits = std::mem::take(&mut snapshot.commits);
    let bytes = serde_json::to_vec(&snapshot).map_err(|e| e.to_string());
    snapshot.commits = commits;
    snapshot.revision = hash(&bytes?);
    Ok(())
}

/// The widest context each commented file was written in, per path.
pub(crate) fn validation_contexts(
    comments: &[crate::Comment],
    branch: Option<&str>,
) -> std::collections::BTreeMap<String, u32> {
    let mut contexts = std::collections::BTreeMap::<String, u32>::new();
    for comment in comments {
        if comment.anchor.lines.is_some() && comment.branch.as_deref() == branch {
            let context = contexts.entry(comment.path.clone()).or_default();
            *context = (*context).max(comment.context.min(1_000_000));
        }
    }
    contexts
}

// Anchor validation retains the context in which each note was written, even
// when the visible preview is collapsed. It never changes the visible rows.
pub(crate) fn validation(snapshot: &Snapshot, comments: &[crate::Comment]) -> Result<Snapshot> {
    let mut result = snapshot.clone();
    let mut wanted = Vec::new();
    for (path, context) in validation_contexts(comments, snapshot.branch.as_deref()) {
        let Some(index) = result.files.iter().position(|f| f.path == path) else {
            continue;
        };
        if context <= snapshot.view.context && !result.files[index].truncated {
            continue;
        }
        wanted.push((index, path, context));
    }
    let batch: Vec<_> = wanted
        .iter()
        .map(|(index, path, context)| {
            let file = &snapshot.files[*index];
            let context = (*context).max(snapshot.view.context);
            (
                diff_args(
                    &snapshot.scope,
                    snapshot.baseline.as_deref(),
                    &file.status,
                    path,
                    context,
                ),
                MAX_DIFF_OUTPUT,
            )
        })
        .collect();
    prefetch(&snapshot.scope, &batch);
    for (index, path, context) in wanted {
        let mut expanded = snapshot.clone();
        expanded.files = vec![snapshot.files[index].clone()];
        expanded.files[0].rows.clear();
        expanded.files[0].loaded = false;
        expanded.files[0].truncated = false;
        expanded.files[0].note = None;
        expanded.view.context = context.max(snapshot.view.context);
        expanded.view.file = Some(path.clone());
        expanded.view.large_diff = true;
        hydrate(&mut expanded, &[path])?;
        result.files[index] = expanded.files.remove(0);
    }
    Ok(result)
}

const REVERT_MESSAGE: &str = "Annotator revert";

fn has_changes(scope: &Scope, path: &str) -> Result<bool> {
    let mut args = STATUS.to_vec();
    args.extend(["--", path]);
    Ok(!required(scope, &args)?.is_empty())
}

/// Returns one file to HEAD and gives the stash commit that keeps its changes.
/// The stash can also hold other files' staged changes, so `undo_revert`
/// restores from it by path; `git stash pop` could conflict with them.
pub(crate) fn revert(scope: &Scope, path: &str, id: &str) -> Result<String> {
    let message = format!("{REVERT_MESSAGE} {id}: {path}");
    let out = git(
        scope,
        &[
            "stash",
            "push",
            "--quiet",
            "--include-untracked",
            "-m",
            &message,
            "--",
            path,
        ],
    )?;
    if out.code != 0 {
        return Err(out.failure("Git stash"));
    }
    // Every worktree shares one stash list, so find this entry by its ID.
    let list = required(scope, &["stash", "list", "-n", "20", "--format=%H %gs"])?;
    let stash = list
        .lines()
        .find(|line| line.contains(&format!("{REVERT_MESSAGE} {id}:")))
        .and_then(|line| line.split(' ').next())
        .ok_or("Git found nothing to revert in this file")?
        .to_owned();
    if has_changes(scope, path)? {
        return Err(format!(
            "The file changed again during the revert. Its earlier changes are in Git stash {stash}"
        ));
    }
    Ok(stash)
}

pub(crate) fn undo_revert(scope: &Scope, path: &str, stash: &str) -> Result<()> {
    if !safe_path(path) || stash.len() < 40 || !stash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid revert to undo".into());
    }
    let message = required(scope, &["log", "-1", "--format=%B", stash])?;
    if !message.contains(REVERT_MESSAGE) || !message.trim_end().ends_with(&format!(": {path}")) {
        return Err("This stash entry does not belong to the reverted file".into());
    }
    if has_changes(scope, path)? {
        return Err(format!(
            "{path} has changed since the revert, so nothing was overwritten. The reverted version is in Git stash {stash}"
        ));
    }
    // A stash keeps untracked files in its third parent.
    for source in [format!("{stash}^3"), stash.to_owned()] {
        let object = format!("{source}:{path}");
        if git(scope, &["rev-parse", "--verify", "--quiet", &object])?.code == 0 {
            let source = format!("--source={source}");
            let out = git(scope, &["restore", &source, "--worktree", "--", path])?;
            return if out.code == 0 {
                Ok(())
            } else {
                Err(out.failure("Git restore"))
            };
        }
    }
    // In neither: the reverted change was the file's deletion.
    let out = git(scope, &["rm", "--quiet", "--", path])?;
    if out.code == 0 {
        Ok(())
    } else {
        Err(out.failure("Git rm"))
    }
}

fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.split('/').any(|p| p == ".." || p.is_empty())
        && !path.contains('\0')
}

pub fn parse_diff(patch: &str) -> Result<Vec<DiffLine>> {
    let mut rows = Vec::new();
    let mut old = 0u32;
    let mut new = 0u32;
    let mut hunk = false;
    for line in patch.lines() {
        if line.starts_with("@@ ") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            let parse = |s: &str| -> Result<u32> {
                s.get(1..)
                    .and_then(|s| s.split(',').next())
                    .ok_or("Invalid diff header")?
                    .parse()
                    .map_err(|_| "Invalid diff line number".into())
            };
            old = parse(parts.get(1).ok_or("Missing old hunk range")?)?;
            new = parse(parts.get(2).ok_or("Missing new hunk range")?)?;
            hunk = true;
            rows.push(DiffLine {
                kind: "hunk".into(),
                old: None,
                new: None,
                text: line.to_owned(),
            });
            continue;
        }
        if !hunk {
            continue;
        }
        let mut row = DiffLine {
            kind: "meta".into(),
            old: None,
            new: None,
            text: line.to_owned(),
        };
        match line.as_bytes().first() {
            Some(b'+') => {
                row.kind = "add".into();
                row.new = Some(new);
                new = new.checked_add(1).ok_or("Line number overflow")?;
                row.text = line[1..].to_owned();
            }
            Some(b'-') => {
                row.kind = "delete".into();
                row.old = Some(old);
                old = old.checked_add(1).ok_or("Line number overflow")?;
                row.text = line[1..].to_owned();
            }
            Some(b' ') => {
                row.kind = "context".into();
                row.old = Some(old);
                row.new = Some(new);
                old = old.checked_add(1).ok_or("Line number overflow")?;
                new = new.checked_add(1).ok_or("Line number overflow")?;
                row.text = line[1..].to_owned();
            }
            _ => (),
        }
        rows.push(row);
    }
    Ok(rows)
}

#[derive(Clone, Copy)]
pub(crate) enum SendStatus {
    Idle,
    Working,
    /// Finished a turn and waits for input. Claude Code stays here instead of
    /// returning to idle.
    Done,
}

pub(crate) fn validate_target(scope: &Scope, target: &str) -> Result<SendStatus> {
    inspect_target(scope, target, false)
}

pub(crate) fn validate_review_target(scope: &Scope, target: &str) -> Result<SendStatus> {
    inspect_target(scope, target, true)
}

fn inspect_target(scope: &Scope, target: &str, allow_working: bool) -> Result<SendStatus> {
    let (machine, address) = match target.split_once('/') {
        Some((m, a)) => (Some(m), a),
        None => (None, target),
    };
    if machine != scope.machine.as_deref()
        || address.len() < 2
        || !address.starts_with('t')
        || !address[1..].bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(
            "Choose a terminal ID on the reviewed machine, not a name or another machine".into(),
        );
    }
    let mut command = hc();
    command.args(["get", target]);
    let out = run(command)?;
    if out.code != 0 || out.truncated {
        return Err("Cannot inspect target agent".into());
    }
    let terminal: Value = serde_json::from_str(&out.text).map_err(|e| e.to_string())?;
    let status = match terminal["status"]["state"].as_str() {
        Some("idle") => SendStatus::Idle,
        Some("done") => SendStatus::Done,
        Some("working") if allow_working => SendStatus::Working,
        _ => {
            return Err(if allow_working {
                "Target must be an idle, done or working agent; blocked/unknown states are refused"
            } else {
                "Target must be an idle or done agent; blocked/working/unknown states are refused"
            }
            .into());
        }
    };
    if terminal["state"] != "live" || terminal["status"]["app"].as_str().is_none_or(str::is_empty) {
        return Err(
            "Target must be a live, reported agent; unreported terminals are refused".into(),
        );
    }
    let cwd = terminal["foreground"]["cwd"]
        .as_str()
        .or_else(|| terminal["cwd"].as_str())
        .ok_or("Agent has no working folder")?;
    let target_scope = Scope {
        repo: cwd.to_owned(),
        machine: scope.machine.clone(),
        comparison: Comparison::default(),
    };
    let root = required(&target_scope, &["rev-parse", "--show-toplevel"])?;
    if root.trim_end_matches('\n') != scope.repo {
        return Err("Target agent is in another worktree".into());
    }
    Ok(status)
}

pub(crate) fn send_review(target: &str, text: &str, status: SendStatus) -> Result<()> {
    let mut command = hc();
    command.arg("send");
    // `--if` accepts only idle or working. A done agent is sent without it:
    // without `--force`, hc still refuses a terminal that became blocked.
    match status {
        SendStatus::Idle => command.args(["--if", "idle"]),
        SendStatus::Working => command.args(["--if", "working"]),
        SendStatus::Done => &mut command,
    };
    command.args([target, text]);
    let out = run(command)?;
    if out.code != 0 {
        return Err("herdr-core refused delivery".into());
    }
    Ok(())
}
