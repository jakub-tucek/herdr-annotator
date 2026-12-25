use herdr_annotator::{Anchor, ChangedFile, DiffLine, Engine, Request, Scope, Selection, Side};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};
use tempfile::TempDir;

fn git_out(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn git(repo: &Path, args: &[&str]) {
    let _ = git_out(repo, args);
}

struct Fixture {
    _dir: TempDir,
    repo: std::path::PathBuf,
    state: std::path::PathBuf,
}
impl Fixture {
    fn new(commit: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "--initial-branch=main"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.invalid"]);
        fs::write(repo.join("file.txt"), "one\ntwo\nthree\n").unwrap();
        if commit {
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "-m", "baseline"]);
        }
        let state = dir.path().join("state");
        Self {
            _dir: dir,
            repo,
            state,
        }
    }
    fn scope(&self) -> Scope {
        Scope {
            repo: self.repo.to_str().unwrap().to_owned(),
            machine: None,
            comparison: Default::default(),
        }
    }
    fn request(&self, value: Value) -> Result<Value, String> {
        let mut value = value;
        value["scope"] = json!(self.scope());
        Engine::new(self.state.clone()).handle(serde_json::from_value::<Request>(value).unwrap())
    }
    fn snapshot(&self) -> Value {
        self.request(json!({"op":"snapshot"})).unwrap()
    }
    fn branch_request(&self, mut value: Value, base: &str) -> Result<Value, String> {
        value["scope"] = json!(self.scope());
        value["scope"]["comparison"] = json!({"mode":"branch", "base":base});
        Engine::new(self.state.clone()).handle(serde_json::from_value(value).unwrap())
    }
    fn change(&self) {
        fs::write(self.repo.join("file.txt"), "one\nchanged\nthree\n").unwrap();
    }
    fn add(&self, selection: Value) -> Value {
        let s = self.snapshot();
        self.request(json!({"op":"add", "revision":s["snapshot"]["revision"], "path":"file.txt", "selection":selection, "body":"Please check this"})).unwrap()
    }
}

#[test]
fn branch_file_list_omits_changes_cancelled_by_worktree_edits_without_refreshing_index() {
    let f = Fixture::new(true);
    git(&f.repo, &["branch", "develop"]);
    f.change();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "branch change"]);
    // Working tree reverses the branch change, but differs from the index.
    fs::write(f.repo.join("file.txt"), "one\ntwo\nthree\n").unwrap();
    fs::write(f.repo.join("real-change.txt"), "keep this file visible\n").unwrap();
    let index = f.repo.join(".git/index");
    let before = fs::read(&index).unwrap();
    let snapshot = f
        .branch_request(
            json!({"op":"snapshot","view":{"file":"file.txt"}}),
            "develop",
        )
        .unwrap();
    let files = snapshot["snapshot"]["files"].as_array().unwrap();
    assert!(
        !files.iter().any(|file| file["path"] == "file.txt"),
        "{snapshot}"
    );
    assert!(files.iter().any(|file| file["path"] == "real-change.txt"));
    assert_eq!(fs::read(&index).unwrap(), before);
    // The same path really does differ from HEAD in Uncommitted mode.
    let snapshot = f
        .request(json!({"op":"snapshot","view":{"file":"file.txt"}}))
        .unwrap();
    let file = snapshot["snapshot"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["path"] == "file.txt")
        .unwrap();
    assert!(!file["rows"].as_array().unwrap().is_empty());
    assert_eq!(fs::read(index).unwrap(), before);
}

#[cfg(unix)]
#[test]
fn mode_only_changes_remain_visible_in_read_only_file_listing() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new(true);
    fs::set_permissions(f.repo.join("file.txt"), fs::Permissions::from_mode(0o755)).unwrap();
    let snapshot = f.snapshot();
    assert_eq!(snapshot["snapshot"]["files"][0]["path"], "file.txt");
    assert_eq!(snapshot["snapshot"]["files"][0]["loaded"], true);
}

#[test]
fn content_checked_listing_preserves_binary_changes_and_literal_tab_newline_paths() {
    let f = Fixture::new(true);
    let path = "tab\tname\n[notes].txt";
    fs::write(f.repo.join(path), "before\n").unwrap();
    fs::write(f.repo.join("binary.dat"), b"before\0binary").unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "add tracked fixtures"]);
    fs::write(f.repo.join(path), "after\n").unwrap();
    fs::write(f.repo.join("binary.dat"), b"after\0binary").unwrap();
    let snapshot = f
        .request(json!({"op":"snapshot","view":{"file":path}}))
        .unwrap();
    let files = snapshot["snapshot"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{snapshot}");
    let file = files.iter().find(|f| f["path"] == path).unwrap();
    assert!(
        file["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["text"] == "after")
    );
    assert!(files.iter().any(|f| f["path"] == "binary.dat"));
}

#[test]
fn general_note_exports_alone_or_after_comments_and_validates_size() {
    let f = Fixture::new(true);
    let s = f.snapshot();
    let export = |note: &str| {
        f.request(json!({"op":"export", "revision":s["snapshot"]["revision"], "note":note}))
    };
    let text = export("  Please keep this small.  ").unwrap();
    assert!(
        text["text"]
            .as_str()
            .unwrap()
            .ends_with("\n## General note\n\nPlease keep this small.\n")
    );
    assert!(export(" \n ").is_err());
    assert!(export(&"x".repeat(16_385)).unwrap_err().contains("16384"));
    f.change();
    let added = f.add(Value::Null);
    let text = f.request(json!({"op":"export", "revision":added["snapshot"]["revision"], "note":"Final direction"})).unwrap();
    let text = text["text"].as_str().unwrap();
    assert!(text.find("Please check this").unwrap() < text.find("## General note").unwrap());
    assert!(text.ends_with("Final direction\n"));
}

fn draft_context(snapshot: &Value, selection: Option<Selection>) -> Value {
    let file: ChangedFile =
        serde_json::from_value(snapshot["snapshot"]["files"][0].clone()).unwrap();
    json!({"branch":snapshot["snapshot"]["branch"], "head":snapshot["snapshot"]["head"],
        "baseline":snapshot["snapshot"]["baseline"], "anchor":Anchor::create(&file, selection).unwrap()})
}

#[test]
fn saving_a_reviewed_draft_survives_unrelated_edits_and_unique_line_movement() {
    for moved in [false, true] {
        let f = Fixture::new(true);
        f.change();
        let snapshot = f.snapshot();
        let selection = Selection {
            side: Side::New,
            start: 2,
            end: 2,
        };
        let reviewed = draft_context(&snapshot, Some(selection.clone()));
        fs::write(f.repo.join("unrelated.txt"), "agent is working\n").unwrap();
        if moved {
            fs::write(f.repo.join("file.txt"), "zero\none\nchanged\nthree\n").unwrap();
        }
        let result = f
            .request(
                json!({"op":"add", "revision":snapshot["snapshot"]["revision"],
            "view":snapshot["snapshot"]["view"], "path":"file.txt", "selection":selection,
            "body":"Keep this comment", "reviewed":reviewed}),
            )
            .unwrap();
        assert_eq!(result["comments"][0]["body"], "Keep this comment");
        assert_eq!(
            result["comments"][0]["position"]["start"],
            if moved { 3 } else { 2 }
        );
    }
}

#[test]
fn stale_draft_saving_never_guesses_changed_ambiguous_or_other_branch_code() {
    for kind in ["changed", "ambiguous", "branch"] {
        let f = Fixture::new(true);
        f.change();
        let snapshot = f.snapshot();
        let selection = Selection {
            side: Side::New,
            start: 2,
            end: 2,
        };
        let reviewed = draft_context(&snapshot, Some(selection.clone()));
        match kind {
            "changed" => fs::write(f.repo.join("file.txt"), "one\ndifferent\nthree\n").unwrap(),
            "ambiguous" => {
                fs::write(f.repo.join("file.txt"), "one\nchanged\nchanged\nthree\n").unwrap()
            }
            _ => git(&f.repo, &["switch", "-c", "different-branch"]),
        }
        let error = f
            .request(
                json!({"op":"add", "revision":snapshot["snapshot"]["revision"],
            "view":snapshot["snapshot"]["view"], "path":"file.txt", "selection":selection,
            "body":"Do not lose this", "reviewed":reviewed}),
            )
            .unwrap_err();
        assert!(
            error.contains("selected code") || error.contains("branch"),
            "{kind}: {error}"
        );
        assert_eq!(f.snapshot()["comments"].as_array().unwrap().len(), 0);
    }
}

#[test]
fn file_note_saving_survives_unrelated_changes_in_the_same_review() {
    let f = Fixture::new(true);
    f.change();
    let snapshot = f.snapshot();
    let reviewed = draft_context(&snapshot, None);
    fs::write(f.repo.join("unrelated.txt"), "new work\n").unwrap();
    let result = f
        .request(
            json!({"op":"add", "revision":snapshot["snapshot"]["revision"],
        "view":snapshot["snapshot"]["view"], "path":"file.txt", "selection":null,
        "body":"Whole file note", "reviewed":reviewed}),
        )
        .unwrap();
    assert_eq!(result["comments"][0]["anchor"]["lines"], Value::Null);
}

#[test]
fn automatic_base_does_not_include_upstream_work_when_local_develop_is_stale() {
    let f = Fixture::new(true);
    git(&f.repo, &["branch", "develop"]);
    git(&f.repo, &["switch", "-c", "upstream"]);
    fs::write(f.repo.join("upstream.txt"), "not feature work\n").unwrap();
    git(&f.repo, &["add", "."]);
    git(
        &f.repo,
        &["commit", "-m", "upstream advances beyond local develop"],
    );
    git(
        &f.repo,
        &["update-ref", "refs/remotes/origin/develop", "HEAD"],
    );
    git(&f.repo, &["switch", "-c", "feature", "origin/develop"]);
    fs::write(f.repo.join("committed.txt"), "feature commit\n").unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "feature"]);
    f.change();
    fs::write(f.repo.join("untracked.txt"), "new feature file\n").unwrap();
    let automatic = Engine::new(f.state.clone())
        .handle(
            serde_json::from_value(json!({
                "op":"snapshot", "scope":{"repo":f.repo,"comparison":{"mode":"branch"}}
            }))
            .unwrap(),
        )
        .unwrap();
    let files: Vec<_> = automatic["snapshot"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(files, vec!["committed.txt", "file.txt", "untracked.txt"]);
    assert_eq!(
        automatic["snapshot"]["scope"]["comparison"]["base"],
        "origin/develop"
    );
    // Explicitly selecting the older ref still means exactly that ref.
    let pinned = f
        .branch_request(json!({"op":"snapshot"}), "develop")
        .unwrap();
    assert!(
        pinned["snapshot"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "upstream.txt")
    );
}

#[test]
fn automatic_branch_base_prefers_local_develop_over_stale_origin_and_remote_head() {
    let f = Fixture::new(true);
    git(
        &f.repo,
        &["update-ref", "refs/remotes/origin/develop", "HEAD"],
    );
    git(&f.repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(
        &f.repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git(&f.repo, &["switch", "-c", "develop"]);
    fs::write(f.repo.join("base-work.txt"), "local develop work\n").unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "develop advances locally"]);
    let at_develop = Engine::new(f.state.clone())
        .handle(
            serde_json::from_value(json!({
                "op":"snapshot","scope":{"repo":f.scope().repo,"comparison":{"mode":"branch"}}
            }))
            .unwrap(),
        )
        .unwrap();
    assert_eq!(
        at_develop["snapshot"]["scope"]["comparison"]["base"],
        "develop"
    );
    assert_eq!(at_develop["snapshot"]["files"].as_array().unwrap().len(), 0);
    git(&f.repo, &["switch", "-c", "feature"]);
    fs::write(f.repo.join("feature.txt"), "feature only\n").unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "feature"]);
    let value =
        json!({"op":"snapshot","scope":{"repo":f.scope().repo,"comparison":{"mode":"branch"}}});
    let automatic = Engine::new(f.state.clone())
        .handle(serde_json::from_value(value).unwrap())
        .unwrap();
    assert_eq!(
        automatic["snapshot"]["scope"]["comparison"]["base"],
        "develop"
    );
    assert_eq!(automatic["snapshot"]["files"].as_array().unwrap().len(), 1);
    assert_eq!(automatic["snapshot"]["files"][0]["path"], "feature.txt");
    let remote = f
        .branch_request(json!({"op":"snapshot"}), "origin/develop")
        .unwrap();
    assert_eq!(remote["snapshot"]["files"].as_array().unwrap().len(), 2);
    assert_eq!(
        remote["snapshot"]["scope"]["comparison"]["base"],
        "origin/develop"
    );
}

#[test]
fn snapshot_covers_staged_unstaged_untracked_and_does_not_touch_index() {
    let f = Fixture::new(true);
    f.change();
    git(&f.repo, &["add", "file.txt"]);
    fs::write(f.repo.join("file.txt"), "one\nchanged again\nthree\n").unwrap();
    fs::write(f.repo.join("odd name\tnew.txt"), "hello\n").unwrap();
    let index = fs::read(f.repo.join(".git/index")).unwrap();
    let s = f.snapshot();
    assert_eq!(s["snapshot"]["files"].as_array().unwrap().len(), 2);
    assert!(s.to_string().contains("changed again"));
    assert_eq!(fs::read(f.repo.join(".git/index")).unwrap(), index);
}

#[test]
fn unborn_repo_and_deleted_files_have_reviewable_diffs() {
    let f = Fixture::new(false);
    assert_eq!(f.snapshot()["snapshot"]["files"][0]["rows"][1]["new"], 1);
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "initial"]);
    fs::remove_file(f.repo.join("file.txt")).unwrap();
    assert_eq!(f.snapshot()["snapshot"]["files"][0]["rows"][1]["old"], 1);
}

#[test]
fn line_and_file_comments_persist_across_engine_instances() {
    let f = Fixture::new(true);
    f.change();
    f.add(json!({"side":"new", "start":2, "end":2}));
    f.add(Value::Null);
    let s = f.snapshot();
    let comments = s["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 2);
    assert_eq!(comments[0]["stale"], false);
    assert_eq!(comments[0]["position"]["start"], 2);
    assert_eq!(comments[1]["position"], Value::Null);
    let export = f
        .request(json!({"op":"export", "revision":s["snapshot"]["revision"]}))
        .unwrap();
    assert!(
        export["text"]
            .as_str()
            .unwrap()
            .contains("file.txt:2-2 (New)")
    );
    assert!(export["text"].as_str().unwrap().contains("file.txt (file)"));
}

#[test]
fn old_side_anchors_and_diff_header_like_source_lines_work() {
    let f = Fixture::new(true);
    f.change();
    let s = f.add(json!({"side":"old", "start":2, "end":2}));
    assert_eq!(s["comments"][0]["position"]["side"], "old");
    fs::write(f.repo.join("file.txt"), "one\n+++ not a header\nthree\n").unwrap();
    let s = f.snapshot();
    assert!(
        s["snapshot"]["files"][0]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["text"] == "+++ not a header" && r["kind"] == "add")
    );
}

#[test]
fn stale_snapshot_is_rejected_without_saving() {
    let f = Fixture::new(true);
    f.change();
    let s = f.snapshot();
    fs::write(f.repo.join("file.txt"), "different\n").unwrap();
    assert!(f.request(json!({"op":"add", "revision":s["snapshot"]["revision"], "path":"file.txt", "selection":null, "body":"note"})).unwrap_err().contains("Diff changed"));
    assert_eq!(f.snapshot()["comments"].as_array().unwrap().len(), 0);
}

#[test]
fn commit_mode_diffs_single_commit_only_without_worktree_or_index_changes_and_isolates_notes() {
    let f = Fixture::new(true);
    let first_sha = git_out(&f.repo, &["rev-parse", "HEAD"]);
    fs::write(f.repo.join("older.txt"), "from older commit\n").unwrap();
    git(&f.repo, &["add", "older.txt"]);
    git(&f.repo, &["commit", "-m", "older change"]);
    let older_sha = git_out(&f.repo, &["rev-parse", "HEAD"]);
    f.change();
    git(&f.repo, &["add", "file.txt"]);
    git(&f.repo, &["commit", "-m", "latest change"]);
    let head_sha = git_out(&f.repo, &["rev-parse", "HEAD"]);
    fs::write(f.repo.join("staged.txt"), "staged\n").unwrap();
    git(&f.repo, &["add", "staged.txt"]);
    fs::write(f.repo.join("new.txt"), "untracked\n").unwrap();
    let index = fs::read(f.repo.join(".git/index")).unwrap();
    let request = |mut value: Value, comparison: Value| {
        value["scope"] = json!({"repo": f.repo, "comparison": comparison});
        Engine::new(f.state.clone()).handle(serde_json::from_value(value).unwrap())
    };
    let latest = request(
        json!({"op":"snapshot"}),
        json!({"mode": "commit", "base": "ignored"}),
    )
    .unwrap();
    assert_eq!(latest["snapshot"]["scope"]["comparison"]["mode"], "commit");
    assert_eq!(
        latest["snapshot"]["scope"]["comparison"]["base"],
        Value::Null
    );
    assert_eq!(
        latest["snapshot"]["scope"]["comparison"]["commit"],
        head_sha
    );
    let latest_files = latest["snapshot"]["files"].as_array().unwrap();
    assert_eq!(latest_files.len(), 1);
    assert_eq!(latest_files[0]["path"], "file.txt");
    assert!(latest_files[0].to_string().contains("changed"));
    let commits = latest["snapshot"]["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 3);
    assert_eq!(commits[0]["sha"], head_sha);
    assert_eq!(commits[0]["subject"], "latest change");
    assert_eq!(commits[1]["sha"], older_sha);
    assert_eq!(commits[1]["subject"], "older change");
    assert_eq!(commits[2]["sha"], first_sha);

    let older = request(
        json!({"op":"snapshot"}),
        json!({"mode": "commit", "commit": "HEAD~1"}),
    )
    .unwrap();
    assert_eq!(
        older["snapshot"]["scope"]["comparison"]["commit"],
        older_sha
    );
    let older_files = older["snapshot"]["files"].as_array().unwrap();
    assert_eq!(older_files.len(), 1);
    assert_eq!(older_files[0]["path"], "older.txt");
    assert!(older_files[0].to_string().contains("from older commit"));

    let legacy = request(json!({"op":"snapshot"}), json!({"mode": "last_commit"})).unwrap();
    assert_eq!(legacy["snapshot"]["scope"]["comparison"]["mode"], "commit");
    assert_eq!(
        legacy["snapshot"]["scope"]["comparison"]["commit"],
        head_sha
    );

    let added = request(
        json!({"op":"add", "revision":latest["snapshot"]["revision"], "path":"file.txt", "selection":null, "body":"commit note"}),
        json!({"mode": "commit"}),
    )
    .unwrap();
    assert_eq!(added["comments"].as_array().unwrap().len(), 1);
    let exported = request(
        json!({"op":"export", "revision":added["snapshot"]["revision"]}),
        json!({"mode": "commit"}),
    )
    .unwrap();
    assert!(
        exported["text"]
            .as_str()
            .unwrap()
            .contains(&format!("Commit: {head_sha}"))
    );
    assert!(
        request(
            json!({"op":"snapshot"}),
            json!({"mode": "commit", "commit": older_sha}),
        )
        .unwrap()["comments"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(f.snapshot()["comments"].as_array().unwrap().is_empty());
    assert_eq!(fs::read(f.repo.join(".git/index")).unwrap(), index);
}

#[test]
fn commit_mode_supports_root_commit_and_rejects_unborn_head_and_unknown_commits() {
    for committed in [false, true] {
        let f = Fixture::new(committed);
        let result = Engine::new(f.state.clone()).handle(
            serde_json::from_value(json!({
                "op":"snapshot", "scope":{"repo":f.repo,"comparison":{"mode":"commit"}}
            }))
            .unwrap(),
        );
        if committed {
            let s = result.unwrap();
            assert_eq!(s["snapshot"]["files"][0]["path"], "file.txt");
            assert!(
                s["snapshot"]["files"][0]["rows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["kind"] == "add" && r["text"] == "one")
            );
            for bad in ["nonexistent-ref", "--all"] {
                let err = Engine::new(f.state.clone())
                    .handle(
                        serde_json::from_value(json!({
                            "op":"snapshot",
                            "scope":{"repo":f.repo,"comparison":{"mode":"commit","commit":bad}}
                        }))
                        .unwrap(),
                    )
                    .unwrap_err();
                assert!(err.contains("not available locally"), "{bad}: {err}");
            }
        } else {
            assert!(result.unwrap_err().contains("needs a commit"));
        }
    }
}

#[test]
fn edit_delete_preserve_anchor_and_reject_concurrent_edits_and_delivery_history() {
    let f = Fixture::new(true);
    f.change();
    let s = f.add(json!({"side":"new","start":2,"end":2}));
    let id = s["comments"][0]["id"].clone();
    let edited = f
        .request(
            json!({"op":"edit", "revision":s["snapshot"]["revision"], "id":id,
        "expected_body":"Please check this", "body":"  Updated note  "}),
        )
        .unwrap();
    assert_eq!(edited["comments"][0]["body"], "Updated note");
    assert_eq!(edited["comments"][0]["anchor"], s["comments"][0]["anchor"]);
    assert_eq!(
        edited["comments"][0]["position"],
        s["comments"][0]["position"]
    );
    assert!(
        f.request(
            json!({"op":"delete", "revision":edited["snapshot"]["revision"], "id":id,
        "expected_body":"Please check this"})
        )
        .unwrap_err()
        .contains("changed elsewhere")
    );
    f.request(json!({"op":"resolve","id":id,"resolved":true}))
        .unwrap();
    assert!(
        f.request(
            json!({"op":"edit", "revision":edited["snapshot"]["revision"], "id":id,
        "expected_body":"Updated note", "body":"changed"})
        )
        .unwrap_err()
        .contains("Only open")
    );
    let reopened = f
        .request(json!({"op":"resolve","id":id,"resolved":false}))
        .unwrap();
    let deleted = f
        .request(
            json!({"op":"delete", "revision":reopened["snapshot"]["revision"], "id":id,
        "expected_body":"Updated note"}),
        )
        .unwrap();
    assert!(deleted["comments"].as_array().unwrap().is_empty());
    assert!(f.snapshot()["comments"].as_array().unwrap().is_empty());
}

#[test]
fn changed_or_committed_code_is_stale_and_excluded_from_feedback() {
    let f = Fixture::new(true);
    f.change();
    f.add(json!({"side":"new", "start":2, "end":2}));
    fs::write(f.repo.join("file.txt"), "one\nother\nthree\n").unwrap();
    let s = f.snapshot();
    assert_eq!(s["comments"][0]["stale"], true);
    assert!(
        f.request(json!({"op":"export", "revision":s["snapshot"]["revision"]}))
            .is_err()
    );
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "done"]);
    assert_eq!(f.snapshot()["comments"][0]["stale"], true);
}

#[test]
fn branch_switch_never_silently_reuses_notes() {
    let f = Fixture::new(true);
    f.change();
    f.add(Value::Null);
    git(&f.repo, &["switch", "-c", "other"]);
    assert_eq!(f.snapshot()["comments"][0]["stale"], true);
}

#[test]
fn resolve_and_reopen_control_feedback() {
    let f = Fixture::new(true);
    f.change();
    let s = f.add(Value::Null);
    let id = &s["comments"][0]["id"];
    let resolved = f
        .request(json!({"op":"resolve", "id":id, "resolved":true}))
        .unwrap();
    assert!(
        f.request(json!({"op":"export", "revision":resolved["snapshot"]["revision"]}))
            .is_err()
    );
    f.request(json!({"op":"resolve", "id":id, "resolved":false}))
        .unwrap();
    assert_eq!(f.snapshot()["comments"][0]["resolved"], false);
}

#[test]
fn invalid_ranges_and_file_paths_cannot_create_notes() {
    let f = Fixture::new(true);
    f.change();
    let s = f.snapshot();
    for selection in [
        json!({"side":"new","start":0,"end":2}),
        json!({"side":"new","start":2,"end":201}),
        json!({"side":"new","start":2,"end":99}),
    ] {
        assert!(f.request(json!({"op":"add", "revision":s["snapshot"]["revision"], "path":"file.txt", "selection":selection, "body":"note"})).is_err());
    }
    assert!(f.request(json!({"op":"add", "revision":s["snapshot"]["revision"], "path":"../secret", "selection":null, "body":"note"})).is_err());
}

#[test]
fn corrupt_stores_are_not_overwritten() {
    let f = Fixture::new(true);
    f.change();
    f.add(Value::Null);
    let path = fs::read_dir(&f.state)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .unwrap();
    fs::write(&path, "broken").unwrap();
    assert!(
        f.request(json!({"op":"snapshot"}))
            .unwrap_err()
            .contains("not overwritten")
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "broken");
}

fn file(lines: &[&str], first: u32) -> ChangedFile {
    ChangedFile {
        path: "a".into(),
        status: " M".into(),
        added: None,
        removed: None,
        note: None,
        truncated: false,
        loaded: true,
        uncommitted: false,
        rows: lines
            .iter()
            .enumerate()
            .map(|(i, s)| DiffLine {
                kind: "add".into(),
                old: None,
                new: Some(first + i as u32),
                text: (*s).into(),
            })
            .collect(),
    }
}

#[test]
fn anchors_move_only_to_unique_exact_context() {
    let anchor = Anchor::create(
        &file(&["before", "target", "after"], 1),
        Some(Selection {
            side: Side::New,
            start: 2,
            end: 2,
        }),
    )
    .unwrap();
    let moved = anchor
        .locate(&file(&["before", "target", "after"], 10))
        .unwrap()
        .unwrap();
    assert_eq!(moved.start, 11);
    assert!(
        anchor
            .locate(&file(
                &["before", "target", "after", "before", "target", "after"],
                1
            ))
            .is_none()
    );
    assert!(
        anchor
            .locate(&file(&["before", "changed", "after"], 1))
            .is_none()
    );
}

#[test]
fn file_line_counts_are_known_before_diffs_load() {
    let f = Fixture::new(true);
    f.change();
    fs::write(f.repo.join("new file.txt"), "a\nb\nc\n").unwrap();
    fs::write(f.repo.join("tail.txt"), "no newline").unwrap();
    fs::write(f.repo.join("blob.bin"), [0, 1, 2]).unwrap();
    let s = f
        .request(json!({"op":"snapshot","view":{"file":"tail.txt"}}))
        .unwrap();
    let file = |p: &str| {
        s["snapshot"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == p)
            .unwrap()
            .clone()
    };
    let changed = file("file.txt");
    assert_eq!(
        changed["loaded"], false,
        "counts must not require loading the diff"
    );
    assert_eq!(
        (changed["added"].clone(), changed["removed"].clone()),
        (json!(1), json!(1))
    );
    assert_eq!(
        (
            file("new file.txt")["added"].clone(),
            file("new file.txt")["removed"].clone()
        ),
        (json!(3), json!(0))
    );
    assert_eq!(file("tail.txt")["added"], 1);
    assert_eq!(file("blob.bin")["added"], Value::Null);
}

#[test]
fn oversized_files_and_binary_files_stay_visible() {
    let f = Fixture::new(true);
    fs::write(f.repo.join("big.txt"), "x".repeat(9000)).unwrap();
    fs::write(f.repo.join("binary.bin"), [0, 1, 2, 3]).unwrap();
    let s = f.snapshot();
    let files = s["snapshot"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert!(
        files
            .iter()
            .filter(|f| f["loaded"] == true)
            .all(|f| f["note"].is_string())
    );
    let binary = f
        .request(json!({"op":"snapshot","view":{"file":"binary.bin"}}))
        .unwrap();
    assert!(
        binary["snapshot"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == "binary.bin")
            .unwrap()["note"]
            .is_string()
    );
    assert_eq!(
        files.iter().find(|f| f["path"] == "big.txt").unwrap()["truncated"],
        true
    );
}

#[test]
fn large_diffs_above_the_old_byte_and_row_caps_are_reviewable() {
    let f = Fixture::new(true);
    let content: String = (0..6000)
        .map(|n| format!("line {n}: {}\n", "source ".repeat(20)))
        .collect();
    assert!(content.len() > 512 * 1024);
    fs::write(f.repo.join("large.txt"), content).unwrap();
    let collapsed = f
        .request(json!({"op":"snapshot","view":{"file":"large.txt"}}))
        .unwrap();
    let hidden = collapsed["snapshot"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "large.txt")
        .unwrap();
    assert_eq!(hidden["truncated"], true);
    assert!(hidden["rows"].as_array().unwrap().is_empty());
    let data = f
        .request(json!({"op":"snapshot","view":{"file":"large.txt","large_diff":true}}))
        .unwrap();
    let file = data["snapshot"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "large.txt")
        .unwrap();
    assert_eq!(file["truncated"], false);
    assert!(file["rows"].as_array().unwrap().len() > 6000);
    f.request(json!({"op":"add", "view":{"file":"large.txt","large_diff":true}, "revision":data["snapshot"]["revision"], "path":"large.txt",
        "selection":{"side":"new","start":6000,"end":6000}, "body":"Review the end"})).unwrap();
    assert_eq!(f.snapshot()["comments"][0]["stale"], false);
}

#[test]
fn diffs_above_the_byte_cap_keep_a_complete_line_prefix() {
    let f = Fixture::new(true);
    fs::write(
        f.repo.join("large.txt"),
        format!("{}\n", "x".repeat(999)).repeat(9000),
    )
    .unwrap();
    let data = f
        .request(json!({"op":"snapshot","view":{"file":"large.txt","large_diff":true}}))
        .unwrap();
    let file = data["snapshot"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "large.txt")
        .unwrap();
    assert_eq!(file["truncated"], true);
    let rows = file["rows"].as_array().unwrap();
    assert!(rows.len() > 8000);
    assert_eq!(rows.last().unwrap()["text"].as_str().unwrap().len(), 999);
}

#[test]
fn invalid_machine_is_rejected_before_running_a_command() {
    let f = Fixture::new(true);
    let request = Request::Snapshot {
        view: Default::default(),
        scope: Scope {
            repo: f.scope().repo,
            machine: Some("--bad".into()),
            comparison: Default::default(),
        },
    };
    assert!(
        Engine::new(f.state)
            .handle(request)
            .unwrap_err()
            .contains("Invalid")
    );
}

#[test]
fn cannot_send_to_another_machine_and_notes_remain_unsent() {
    let f = Fixture::new(true);
    f.change();
    let s = f.add(Value::Null);
    assert!(
        f.request(json!({"op":"send", "revision":s["snapshot"]["revision"], "target":"other/t1"}))
            .unwrap_err()
            .contains("reviewed machine")
    );
    assert_eq!(f.snapshot()["comments"][0]["delivery"], Value::Null);
}

#[cfg(unix)]
#[test]
fn notes_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new(true);
    f.change();
    f.add(Value::Null);
    for entry in fs::read_dir(f.state).unwrap() {
        assert_eq!(
            entry.unwrap().metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn literal_git_pathspecs_do_not_mix_up_bracketed_filenames() {
    let f = Fixture::new(true);
    fs::write(f.repo.join("[a].txt"), "bracket baseline\n").unwrap();
    fs::write(f.repo.join("a.txt"), "other baseline\n").unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "paths"]);
    fs::write(f.repo.join("[a].txt"), "bracket changed\n").unwrap();
    fs::write(f.repo.join("a.txt"), "other changed\n").unwrap();
    let s = f.snapshot();
    let file = s["snapshot"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["path"] == "[a].txt")
        .unwrap();
    assert!(file.to_string().contains("bracket changed"));
    assert!(!file.to_string().contains("other changed"));
}

#[test]
fn simultaneous_writers_keep_both_notes() {
    let f = Fixture::new(true);
    f.change();
    let s = f.snapshot();
    let scope = f.scope();
    let state = f.state.clone();
    let revision = s["snapshot"]["revision"].as_str().unwrap().to_owned();
    let threads: Vec<_> = (0..2)
        .map(|i| {
            let scope = scope.clone();
            let state = state.clone();
            let revision = revision.clone();
            std::thread::spawn(move || {
                Engine::new(state)
                    .handle(Request::Add {
                        view: Default::default(),
                        scope,
                        revision,
                        path: "file.txt".into(),
                        selection: None,
                        reviewed: None,
                        body: format!("note {i}"),
                    })
                    .unwrap()
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(f.snapshot()["comments"].as_array().unwrap().len(), 2);
}

#[test]
fn worktree_notes_are_isolated() {
    let f = Fixture::new(true);
    f.change();
    f.add(Value::Null);
    let second = f._dir.path().join("other");
    git(
        &f.repo,
        &["worktree", "add", "--detach", second.to_str().unwrap()],
    );
    fs::write(second.join("file.txt"), "second checkout\n").unwrap();
    let s = Engine::new(f.state.clone())
        .handle(Request::Snapshot {
            view: Default::default(),
            scope: Scope {
                repo: second.to_str().unwrap().into(),
                machine: None,
                comparison: Default::default(),
            },
        })
        .unwrap();
    assert_eq!(s["comments"].as_array().unwrap().len(), 0);
}

#[cfg(unix)]
#[test]
fn untracked_symlinks_show_the_target_path_not_its_contents() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new(true);
    let outside = f._dir.path().join("outside");
    fs::write(&outside, "SECRET-CONTENT\n").unwrap();
    symlink(&outside, f.repo.join("link")).unwrap();
    let s = f.snapshot();
    assert!(!s.to_string().contains("SECRET-CONTENT"));
    assert!(
        s["snapshot"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["path"] == "link")
    );
}

// Run the actual CLI against a fake hc. Never creates a terminal or sends to a real agent.
#[cfg(unix)]
struct FakeCore {
    fixture: Fixture,
    program: std::path::PathBuf,
    log: std::path::PathBuf,
}
#[cfg(unix)]
impl FakeCore {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new(true);
        fixture.change();
        let program = fixture._dir.path().join("hc");
        let log = fixture._dir.path().join("calls.jsonl");
        fs::write(&program, r#"#!/usr/bin/env python3
import json,os,subprocess,sys
import time
args=sys.argv[1:]
with open(os.environ['FAKE_LOG'],'a') as f: f.write(json.dumps(args)+'\n')
if args[0]=='exec' and os.environ.get('FAKE_REFUSE'):
    import fcntl
    with open(os.environ['FAKE_REFUSE'],'r+') as f:
        fcntl.flock(f,fcntl.LOCK_EX); left=int(f.read())
        if left>0: f.seek(0); f.truncate(); f.write(str(left-1))
    if left>0:
        print(json.dumps({'error':{'kind':'unavailable','message':'16 execs are running already'}})); sys.exit(5)
if args[0]=='exec':
    start=time.time(); time.sleep(float(os.environ.get('FAKE_DELAY','0')))
    p=subprocess.run(args[args.index('git'):])
    if os.environ.get('FAKE_TIMES'):
        with open(os.environ['FAKE_TIMES'],'a') as f: f.write(f'{start} {time.time()}\n')
    sys.exit(p.returncode)
if args[0]=='get':
    print(json.dumps({'state':'live','status':{'state':os.environ.get('FAKE_STATUS','idle'),'app':'opencode'},'foreground':{'cwd':os.environ['FAKE_CWD']}})); sys.exit(0)
if args[0]=='send':
    actual=os.environ.get('FAKE_SEND_STATUS',os.environ.get('FAKE_STATUS','idle'))
    if '--if' in args and args[args.index('--if')+1]!=actual: print('status changed; nothing typed',file=sys.stderr); sys.exit(10)
    if actual=='blocked' and '--force' not in args: print('blocked; nothing typed',file=sys.stderr); sys.exit(10)
    if os.environ.get('FAKE_FAIL_SEND')=='1': print('disconnected',file=sys.stderr); sys.exit(2)
    print(json.dumps({'turn':1,'started':True})); sys.exit(0)
sys.exit(2)
"#).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            fixture,
            program,
            log,
        }
    }
    fn request(&self, value: Value, status: &str, fail_send: bool) -> Value {
        self.request_with_send_status(value, status, status, fail_send)
    }
    fn request_with_send_status(
        &self,
        mut value: Value,
        status: &str,
        send_status: &str,
        fail_send: bool,
    ) -> Value {
        value["scope"] = json!({"repo":self.fixture.repo, "machine":"testserver"});
        let out = Command::new(env!("CARGO_BIN_EXE_herdr-annotator"))
            .args(["request", &value.to_string()])
            .env("HERDR_ANNOTATOR_HC", &self.program)
            .env("HERDR_ANNOTATOR_STATE_DIR", &self.fixture.state)
            .env("FAKE_CWD", &self.fixture.repo)
            .env("FAKE_LOG", &self.log)
            .env("FAKE_STATUS", status)
            .env("FAKE_SEND_STATUS", send_status)
            .env("FAKE_FAIL_SEND", if fail_send { "1" } else { "0" })
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).unwrap()
    }
    fn added(&self) -> Value {
        let s = self.request(json!({"op":"snapshot"}), "idle", false);
        assert_eq!(s["ok"], true);
        let added = self.request(json!({"op":"add", "revision":s["data"]["snapshot"]["revision"], "path":"file.txt", "selection":null, "body":"Human note"}), "idle", false);
        assert_eq!(added["ok"], true);
        added
    }
    /// Sequential batches of `hc exec` calls in one snapshot, with each call
    /// slowed down as on a high-latency link.
    fn snapshot_rounds(&self, comparison: Value) -> usize {
        let times = self.fixture._dir.path().join("times.txt");
        let _ = fs::remove_file(&times);
        let request = json!({"op":"snapshot","view":{"file":"file.txt"},
            "scope":{"repo":self.fixture.repo,"machine":"testserver","comparison":comparison}});
        let out = Command::new(env!("CARGO_BIN_EXE_herdr-annotator"))
            .args(["request", &request.to_string()])
            .env("HERDR_ANNOTATOR_HC", &self.program)
            .env("HERDR_ANNOTATOR_STATE_DIR", &self.fixture.state)
            .env("FAKE_LOG", &self.log)
            .env("FAKE_DELAY", "0.3")
            .env("FAKE_TIMES", &times)
            .output()
            .unwrap();
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["ok"], true, "{value}");
        let mut calls: Vec<(f64, f64)> = fs::read_to_string(&times)
            .unwrap()
            .lines()
            .map(|l| {
                let (a, b) = l.split_once(' ').unwrap();
                (a.parse().unwrap(), b.parse().unwrap())
            })
            .collect();
        calls.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (mut rounds, mut first_end) = (0, f64::NEG_INFINITY);
        for (start, end) in calls {
            if start >= first_end {
                rounds += 1;
                first_end = end;
            }
            first_end = first_end.min(end);
        }
        rounds
    }
    fn sends(&self) -> usize {
        fs::read_to_string(&self.log)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .filter(|v| v[0] == "send")
            .count()
    }
}

#[test]
fn reverting_one_file_returns_it_to_head_and_undo_restores_only_that_file() {
    let f = Fixture::new(true);
    for (name, text) in [("gone.txt", "x\n"), ("both.txt", "1\n")] {
        fs::write(f.repo.join(name), text).unwrap();
    }
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "more"]);
    fs::write(f.repo.join("file.txt"), "edited\n").unwrap();
    fs::write(f.repo.join("both.txt"), "2\n").unwrap();
    git(&f.repo, &["add", "both.txt"]);
    fs::write(f.repo.join("both.txt"), "3\n").unwrap();
    fs::write(f.repo.join("staged.txt"), "s\n").unwrap();
    git(&f.repo, &["add", "staged.txt"]);
    fs::write(f.repo.join("[new] *.txt"), "n\n").unwrap();
    fs::write(f.repo.join("new x.txt"), "neighbour\n").unwrap();
    fs::remove_file(f.repo.join("gone.txt")).unwrap();
    let read = |name: &str| fs::read_to_string(f.repo.join(name)).ok();
    let names = [
        "file.txt",
        "both.txt",
        "staged.txt",
        "[new] *.txt",
        "new x.txt",
        "gone.txt",
    ];
    let all = || names.map(read);
    let before = all();
    for (path, at_head) in [
        ("file.txt", Some("one\ntwo\nthree\n")),
        ("both.txt", Some("1\n")),
        ("staged.txt", None),
        ("[new] *.txt", None),
        ("gone.txt", Some("x\n")),
    ] {
        let revision = f.snapshot()["snapshot"]["revision"].clone();
        let done = f
            .request(json!({"op":"revert","revision":revision,"path":path}))
            .unwrap();
        assert_eq!(read(path).as_deref(), at_head, "{path}");
        for (name, old) in names.iter().zip(&before) {
            if *name != path {
                assert_eq!(&read(name), old, "{name} changed while reverting {path}");
            }
        }
        f.request(json!({"op":"undo_revert","path":path,"stash":done["stash"]}))
            .unwrap();
        assert_eq!(all(), before, "undo of {path}");
    }
}

#[test]
fn revert_refuses_stale_reviews_committed_files_and_undo_over_new_work() {
    let f = Fixture::new(true);
    f.change();
    let stale = f.snapshot()["snapshot"]["revision"].clone();
    fs::write(f.repo.join("file.txt"), "newer\n").unwrap();
    assert!(
        f.request(json!({"op":"revert","revision":stale,"path":"file.txt"}))
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(f.repo.join("file.txt")).unwrap(),
        "newer\n"
    );
    let revision = f.snapshot()["snapshot"]["revision"].clone();
    let done = f
        .request(json!({"op":"revert","revision":revision,"path":"file.txt"}))
        .unwrap();
    fs::write(f.repo.join("file.txt"), "agent work\n").unwrap();
    let undo = json!({"op":"undo_revert","path":"file.txt","stash":done["stash"]});
    assert!(
        f.request(undo)
            .unwrap_err()
            .contains("nothing was overwritten")
    );
    assert_eq!(
        fs::read_to_string(f.repo.join("file.txt")).unwrap(),
        "agent work\n"
    );
    let head = git_out(&f.repo, &["rev-parse", "HEAD"]);
    let other = json!({"op":"undo_revert","path":"file.txt","stash":head.trim()});
    assert!(f.request(other).is_err());

    git(&f.repo, &["branch", "develop"]);
    git(&f.repo, &["switch", "-c", "feature"]);
    git(&f.repo, &["commit", "-am", "committed"]);
    fs::write(f.repo.join("loose.txt"), "x\n").unwrap();
    let branch = f
        .branch_request(json!({"op":"snapshot"}), "develop")
        .unwrap();
    let flag = |path: &str| {
        let files = branch["snapshot"]["files"].as_array().unwrap();
        files.iter().find(|f| f["path"] == path).unwrap()["uncommitted"].clone()
    };
    assert_eq!(flag("file.txt"), false);
    assert_eq!(flag("loose.txt"), true);
    let revision = branch["snapshot"]["revision"].clone();
    assert!(
        f.branch_request(
            json!({"op":"revert","revision":revision,"path":"file.txt"}),
            "develop"
        )
        .unwrap_err()
        .contains("no uncommitted changes")
    );
}

#[test]
fn a_nested_repository_is_one_entry_and_does_not_break_the_review() {
    let f = Fixture::new(true);
    f.change();
    let nested = f.repo.join("undefined/other-worktree");
    fs::create_dir_all(&nested).unwrap();
    git(&nested, &["init"]);
    fs::write(nested.join("inner.txt"), "not ours\n").unwrap();
    for selected in [Value::Null, json!("undefined/other-worktree")] {
        let reply = Engine::new(f.state.clone())
            .handle(
                serde_json::from_value(json!({"op":"snapshot","view":{"file":selected},
                    "scope":{"repo":f.repo,"machine":null}}))
                .unwrap(),
            )
            .unwrap();
        let files = reply["snapshot"]["files"].as_array().unwrap();
        let entry = files
            .iter()
            .find(|f| f["path"] == "undefined/other-worktree")
            .unwrap();
        assert!(entry["note"].as_str().unwrap().contains("Separate Git"));
        assert_eq!(entry["rows"].as_array().unwrap().len(), 0);
        assert!(files.iter().any(|f| f["path"] == "file.txt"));
        assert!(
            !files
                .iter()
                .any(|f| f["path"].as_str().unwrap().contains("inner.txt"))
        );
    }
}

#[cfg(unix)]
#[test]
fn remote_snapshots_batch_git_queries_into_few_round_trips() {
    let core = FakeCore::new();
    core.added();
    // Uncommitted: refs/HEAD, then the file list with the selected and commented diffs.
    assert_eq!(core.snapshot_rounds(json!({"mode":"uncommitted"})), 2);
    git(&core.fixture.repo, &["commit", "-qam", "reviewed work"]);
    assert_eq!(core.snapshot_rounds(json!({"mode":"commit"})), 2);
}

#[cfg(unix)]
#[test]
fn remote_snapshots_wait_for_core_capacity_instead_of_failing() {
    let core = FakeCore::new();
    let refuse = core.fixture._dir.path().join("refuse.txt");
    fs::write(&refuse, "8").unwrap();
    let request =
        json!({"op":"snapshot","scope":{"repo":core.fixture.repo,"machine":"testserver"}});
    let out = Command::new(env!("CARGO_BIN_EXE_herdr-annotator"))
        .args(["request", &request.to_string()])
        .env("HERDR_ANNOTATOR_HC", &core.program)
        .env("HERDR_ANNOTATOR_STATE_DIR", &core.fixture.state)
        .env("FAKE_LOG", &core.log)
        .env("FAKE_REFUSE", &refuse)
        .output()
        .unwrap();
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["data"]["snapshot"]["files"][0]["path"], "file.txt");
    assert_eq!(fs::read_to_string(&refuse).unwrap(), "0");
}

#[cfg(unix)]
#[test]
fn remote_reads_and_confirmed_send_use_only_core_with_idle_guard() {
    let core = FakeCore::new();
    let s = core.added();
    let sent = core.request(json!({"op":"send", "target":"testserver/t1", "revision":s["data"]["snapshot"]["revision"]}), "idle", false);
    assert_eq!(sent["ok"], true, "{sent}");
    assert_eq!(sent["data"]["comments"][0]["delivery"], "sent");
    let again = core.request(json!({"op":"send", "target":"testserver/t1", "revision":s["data"]["snapshot"]["revision"]}), "idle", false);
    assert_eq!(again["ok"], false);
    assert_eq!(core.sends(), 1);
    let calls = fs::read_to_string(&core.log).unwrap();
    assert!(calls.contains("--if"));
    assert!(!calls.contains("--force"));
}

#[cfg(unix)]
#[test]
fn working_agents_receive_reviews_with_an_exact_working_guard_and_no_force() {
    let core = FakeCore::new();
    let s = core.added();
    let sent = core.request(
        json!({"op":"send","target":"testserver/t1","revision":s["data"]["snapshot"]["revision"]}),
        "working",
        false,
    );
    assert_eq!(sent["ok"], true, "{sent}");
    assert_eq!(sent["data"]["comments"][0]["delivery"], "sent");
    let calls = fs::read_to_string(&core.log).unwrap();
    let sends: Vec<Value> = calls
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|call: &Value| call[0] == "send")
        .collect();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0][1], "--if");
    assert_eq!(sends[0][2], "working");
    assert!(!calls.contains("--force"));
}

#[cfg(unix)]
#[test]
fn done_agents_like_claude_code_receive_reviews_and_questions_without_force() {
    let core = FakeCore::new();
    let s = core.added();
    let revision = s["data"]["snapshot"]["revision"].clone();
    let sent = core.request(
        json!({"op":"send","target":"testserver/t1","revision":revision}),
        "done",
        false,
    );
    assert_eq!(sent["ok"], true, "{sent}");
    assert_eq!(sent["data"]["comments"][0]["delivery"], "sent");
    let asked = core.request(
        json!({"op":"ask","target":"testserver/t1","revision":revision,"question_id":"q-done",
        "path":"file.txt","context":{"kind":"file"},"body":"Explain this"}),
        "done",
        false,
    );
    assert_eq!(asked["ok"], true, "{asked}");
    let calls = fs::read_to_string(&core.log).unwrap();
    let sends: Vec<Value> = calls
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|call: &Value| call[0] == "send")
        .collect();
    assert_eq!(sends.len(), 2);
    assert!(
        sends.iter().all(|call| call[1] == "testserver/t1"),
        "done sends carry no --if"
    );
    assert!(!calls.contains("--force"));
}

#[cfg(unix)]
#[test]
fn a_done_agent_becoming_blocked_is_refused_and_kept_uncertain() {
    let core = FakeCore::new();
    let s = core.added();
    let request =
        json!({"op":"send","target":"testserver/t1","revision":s["data"]["snapshot"]["revision"]});
    let refused = core.request_with_send_status(request, "done", "blocked", false);
    assert_eq!(refused["ok"], false);
    let loaded = core.request(json!({"op":"snapshot"}), "idle", false);
    assert_eq!(loaded["data"]["comments"][0]["delivery"], "uncertain");
}

#[cfg(unix)]
#[test]
fn a_working_agent_becoming_blocked_is_refused_without_retry_or_force() {
    let core = FakeCore::new();
    let s = core.added();
    let request =
        json!({"op":"send","target":"testserver/t1","revision":s["data"]["snapshot"]["revision"]});
    let refused = core.request_with_send_status(request.clone(), "working", "blocked", false);
    assert_eq!(refused["ok"], false);
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("Delivery not confirmed")
    );
    let loaded = core.request(json!({"op":"snapshot"}), "idle", false);
    assert_eq!(loaded["data"]["comments"][0]["delivery"], "uncertain");
    let retry = core.request(request, "working", false);
    assert_eq!(retry["ok"], false);
    assert_eq!(core.sends(), 1);
    assert!(!fs::read_to_string(&core.log).unwrap().contains("--force"));
}

#[cfg(unix)]
#[test]
fn failed_send_is_uncertain_and_never_automatically_retried() {
    let core = FakeCore::new();
    let s = core.added();
    let failed = core.request(json!({"op":"send", "target":"testserver/t1", "revision":s["data"]["snapshot"]["revision"]}), "idle", true);
    assert_eq!(failed["ok"], false);
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("Delivery not confirmed")
    );
    let loaded = core.request(json!({"op":"snapshot"}), "idle", false);
    assert_eq!(loaded["data"]["comments"][0]["delivery"], "uncertain");
    let again = core.request(json!({"op":"send", "target":"testserver/t1", "revision":s["data"]["snapshot"]["revision"]}), "idle", false);
    assert_eq!(again["ok"], false);
    assert_eq!(core.sends(), 1);
}

#[cfg(unix)]
#[test]
fn blocked_and_unknown_agents_never_receive_review_text() {
    let core = FakeCore::new();
    let s = core.added();
    for status in ["blocked", "error", "unknown"] {
        let rejected = core.request(json!({"op":"send", "target":"testserver/t1", "revision":s["data"]["snapshot"]["revision"]}), status, false);
        assert_eq!(rejected["ok"], false);
    }
    assert_eq!(core.sends(), 0);
}

#[cfg(unix)]
#[test]
fn quick_questions_send_only_selected_context_and_keep_review_comments() {
    let core = FakeCore::new();
    let s = core.added();
    let question = json!({"op":"ask", "target":"testserver/t1", "question_id":"q-1", "path":"file.txt",
        "revision":s["data"]["snapshot"]["revision"], "context":{"kind":"selection","selection":{"side":"new","start":2,"end":2}},
        "body":"Why did this change?"});
    let sent = core.request(question.clone(), "idle", false);
    assert_eq!(sent["data"]["question"]["status"], "confirmed", "{sent}");
    let again = core.request(question, "idle", false);
    assert_eq!(again["data"]["question"]["status"], "confirmed");
    assert_eq!(core.sends(), 1);
    let loaded = core.request(json!({"op":"snapshot"}), "idle", false);
    assert_eq!(loaded["data"]["comments"][0]["delivery"], Value::Null);
    let log = fs::read_to_string(core.log).unwrap();
    let message: Value = log
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v[0] == "send")
        .unwrap();
    let text = message
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .as_str()
        .unwrap();
    assert!(text.contains("Why did this change?"));
    assert!(text.contains("changed"));
    assert!(!text.contains("Human note"));
    assert!(!text.contains("three"));
}

#[cfg(unix)]
#[test]
fn quick_questions_persist_uncertainty_and_require_explicit_checked_retry() {
    let core = FakeCore::new();
    let s = core.added();
    let mut question = json!({"op":"ask", "target":"testserver/t1", "question_id":"q-1", "path":"file.txt",
        "revision":s["data"]["snapshot"]["revision"], "context":{"kind":"file"}, "body":"Explain this diff"});
    let failed = core.request(question.clone(), "idle", true);
    assert_eq!(
        failed["data"]["question"]["status"], "uncertain",
        "{failed}"
    );
    question["question_id"] = json!("q-new-composer");
    let again = core.request(question.clone(), "idle", false);
    assert_eq!(again["data"]["question"]["status"], "uncertain");
    assert_eq!(core.sends(), 1);
    question["retry"] = json!(true);
    let retried = core.request(question, "idle", false);
    assert_eq!(retried["data"]["question"]["status"], "confirmed");
    assert_eq!(core.sends(), 2);
}

#[cfg(unix)]
#[test]
fn hunk_questions_include_both_sides_without_crossing_into_the_next_hunk() {
    let core = FakeCore::new();
    let baseline = (1..=40).map(|n| format!("line {n}\n")).collect::<String>();
    fs::write(core.fixture.repo.join("file.txt"), &baseline).unwrap();
    git(&core.fixture.repo, &["add", "."]);
    git(&core.fixture.repo, &["commit", "-m", "long baseline"]);
    fs::write(
        core.fixture.repo.join("file.txt"),
        baseline
            .replace("line 2\n", "first change\n")
            .replace("line 38\n", "second change\n"),
    )
    .unwrap();
    let s = core.request(json!({"op":"snapshot"}), "idle", false);
    let rows = s["data"]["snapshot"]["files"][0]["rows"]
        .as_array()
        .unwrap();
    let hunks = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row["kind"] == "hunk")
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    assert_eq!(hunks.len(), 2);
    let sent = core.request(json!({"op":"ask", "target":"testserver/t1", "question_id":"hunk-1", "path":"file.txt",
        "revision":s["data"]["snapshot"]["revision"], "context":{"kind":"hunk","row":hunks[0]}, "body":"Explain this hunk"}), "idle", false);
    assert_eq!(sent["data"]["question"]["status"], "confirmed", "{sent}");
    let log = fs::read_to_string(core.log).unwrap();
    let message: Value = log
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v[0] == "send")
        .unwrap();
    let text = message
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .as_str()
        .unwrap();
    assert!(text.contains("line 2"));
    assert!(text.contains("first change"));
    assert!(!text.contains("second change"));
}

#[cfg(unix)]
#[test]
fn questions_refuse_busy_agents_stale_previews_invalid_hunks_and_wrong_machines() {
    let core = FakeCore::new();
    let s = core.added();
    let question = json!({"op":"ask", "target":"testserver/t1", "question_id":"q-1", "path":"file.txt",
        "revision":s["data"]["snapshot"]["revision"], "context":{"kind":"hunk","row":2}, "body":"Explain this"});
    assert_eq!(core.request(question.clone(), "idle", false)["ok"], false);
    let mut valid = question;
    valid["context"] = json!({"kind":"file"});
    for status in ["working", "blocked", "error"] {
        assert_eq!(core.request(valid.clone(), status, false)["ok"], false);
    }
    valid["target"] = json!("other/t1");
    assert_eq!(core.request(valid.clone(), "idle", false)["ok"], false);
    valid["target"] = json!("testserver/t1");
    valid["revision"] = json!("old");
    assert_eq!(core.request(valid, "idle", false)["ok"], false);
    assert_eq!(core.sends(), 0);
}

#[test]
fn branch_scope_combines_committed_staged_unstaged_and_untracked_changes() {
    let f = Fixture::new(true);
    git(&f.repo, &["switch", "-c", "123-feature"]);
    fs::write(f.repo.join("file.txt"), "committed feature\n").unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "feature"]);
    fs::write(
        f.repo.join("file.txt"),
        "committed feature\nunstaged change\n",
    )
    .unwrap();
    fs::write(f.repo.join("staged.txt"), "staged addition\n").unwrap();
    git(&f.repo, &["add", "staged.txt"]);
    fs::write(f.repo.join("new.txt"), "untracked addition\n").unwrap();
    let index = fs::read(f.repo.join(".git/index")).unwrap();
    let branch = f.branch_request(json!({"op":"snapshot"}), "main").unwrap();
    let files = branch["snapshot"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 3);
    assert!(
        serde_json::to_string(files)
            .unwrap()
            .contains("committed feature")
    );
    assert!(
        serde_json::to_string(files)
            .unwrap()
            .contains("unstaged change")
    );
    assert!(files.iter().any(|file| file["path"] == "staged.txt"));
    assert!(files.iter().any(|file| file["path"] == "new.txt"));
    let file = files.iter().find(|f| f["path"] == "file.txt").unwrap();
    assert!(
        file["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "delete" && r["text"] == "one")
    );
    assert_eq!(fs::read(f.repo.join(".git/index")).unwrap(), index);
    let local = f.snapshot();
    assert!(
        local["snapshot"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == "file.txt")
            .unwrap()["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "context" && r["text"] == "committed feature")
    );
}

#[test]
fn branch_scope_uses_merge_base_not_the_newer_base_tip() {
    let f = Fixture::new(true);
    git(&f.repo, &["switch", "-c", "feature"]);
    fs::write(f.repo.join("feature.txt"), "feature\n").unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "feature"]);
    git(&f.repo, &["switch", "main"]);
    fs::write(f.repo.join("base-only.txt"), "new base work\n").unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "base advances"]);
    git(&f.repo, &["switch", "feature"]);
    let s = f.branch_request(json!({"op":"snapshot"}), "main").unwrap();
    assert_eq!(s["snapshot"]["files"].as_array().unwrap().len(), 1);
    assert_eq!(s["snapshot"]["files"][0]["path"], "feature.txt");
    assert!(s["snapshot"]["merge_base"].as_str().is_some());
}

#[test]
fn branch_and_working_tree_annotations_are_isolated_and_legacy_store_stays_readable() {
    let f = Fixture::new(true);
    f.change();
    f.add(Value::Null);
    let branch = f.branch_request(json!({"op":"snapshot"}), "main").unwrap();
    assert_eq!(branch["comments"].as_array().unwrap().len(), 0);
    f.branch_request(json!({"op":"add","revision":branch["snapshot"]["revision"],"path":"file.txt","selection":null,"body":"Branch note"}), "main").unwrap();
    assert_eq!(f.snapshot()["comments"].as_array().unwrap().len(), 1);
    assert_eq!(
        f.branch_request(json!({"op":"snapshot"}), "main").unwrap()["comments"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        f.branch_request(json!({"op":"snapshot"}), "not-fetched")
            .unwrap_err()
            .contains("not available locally")
    );
}

#[test]
fn comparison_rejects_stale_revision_from_a_different_scope() {
    let f = Fixture::new(true);
    f.change();
    let local = f.snapshot();
    assert!(f.branch_request(json!({"op":"add", "revision":local["snapshot"]["revision"], "path":"file.txt", "selection":null, "body":"wrong scope"}), "main").unwrap_err().contains("Diff changed"));
}

#[test]
fn large_reviews_list_every_file_and_load_a_file_beyond_the_old_cutoff() {
    let f = Fixture::new(true);
    for n in 0..250 {
        fs::write(
            f.repo.join(format!("item-{n:03}.txt")),
            format!("file {n}\n"),
        )
        .unwrap();
    }
    let first = f.snapshot();
    let files = first["snapshot"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 250);
    assert_eq!(files.iter().filter(|f| f["loaded"] == true).count(), 1);
    assert_eq!(first["snapshot"]["limited"], false);
    let view = json!({"file":"item-249.txt","context":3});
    let late = f.request(json!({"op":"snapshot","view":view})).unwrap();
    let file = late["snapshot"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "item-249.txt")
        .unwrap();
    assert_eq!(file["loaded"], true);
    assert!(file.to_string().contains("file 249"));
    f.request(
        json!({"op":"add","view":view,"revision":late["snapshot"]["revision"],"path":"item-249.txt",
        "selection":{"side":"new","start":1,"end":1},"body":"Late file note"}),
    )
    .unwrap();
    let first = f.snapshot();
    assert_eq!(first["comments"][0]["stale"], false);
    assert_eq!(
        first["snapshot"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["loaded"] == true)
            .count(),
        2
    );
    let exported = f
        .request(json!({"op":"export","revision":first["snapshot"]["revision"]}))
        .unwrap();
    assert!(
        exported["text"]
            .as_str()
            .unwrap()
            .contains("Late file note")
    );
}

#[test]
fn unchanged_context_expands_and_its_notes_survive_collapsing() {
    let f = Fixture::new(true);
    let original = (1..=120)
        .map(|n| format!("source line {n}\n"))
        .collect::<String>();
    fs::write(f.repo.join("file.txt"), &original).unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "long baseline"]);
    fs::write(
        f.repo.join("file.txt"),
        original.replace("source line 60\n", "changed line 60\n"),
    )
    .unwrap();
    let small = f.snapshot();
    assert!(
        !small["snapshot"]["files"][0]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["new"] == 40)
    );
    let view = json!({"file":"file.txt","context":23});
    let expanded = f.request(json!({"op":"snapshot","view":view})).unwrap();
    assert!(
        expanded["snapshot"]["files"][0]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["new"] == 40 && r["kind"] == "context")
    );
    assert!(f.request(json!({"op":"add","view":view,"revision":small["snapshot"]["revision"],"path":"file.txt","body":"wrong view","selection":null})).is_err());
    f.request(json!({"op":"add","view":view,"revision":expanded["snapshot"]["revision"],"path":"file.txt","body":"Unchanged context note",
        "selection":{"side":"new","start":40,"end":40}})).unwrap();
    let collapsed = f.snapshot();
    assert_eq!(collapsed["comments"][0]["stale"], false);
    assert!(
        !collapsed["snapshot"]["files"][0]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["new"] == 40)
    );
    let exported = f
        .request(json!({"op":"export","revision":collapsed["snapshot"]["revision"]}))
        .unwrap();
    assert!(
        exported["text"]
            .as_str()
            .unwrap()
            .contains("Unchanged context note")
    );
    let full = f
        .request(json!({"op":"snapshot","view":{"file":"file.txt","context":1000000}}))
        .unwrap();
    assert!(
        full["snapshot"]["files"][0]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["new"] == 120)
    );
    assert!(
        f.request(json!({"op":"snapshot","view":{"context":1000001}}))
            .is_err()
    );
    fs::write(
        f.repo.join("file.txt"),
        original
            .replace("source line 60\n", "changed line 60\n")
            .replace("source line 40\n", "edited context 40\n"),
    )
    .unwrap();
    assert_eq!(f.snapshot()["comments"][0]["stale"], true);
}

#[test]
fn preparation_keeps_multiple_anchor_depths_out_of_visible_rows() {
    let f = Fixture::new(true);
    let original = (1..=120)
        .map(|n| format!("source line {n}\n"))
        .collect::<String>();
    for path in ["file.txt", "second.txt"] {
        fs::write(f.repo.join(path), &original).unwrap();
    }
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-m", "two long files"]);
    for path in ["file.txt", "second.txt"] {
        fs::write(
            f.repo.join(path),
            original.replace("source line 60\n", "changed line 60\n"),
        )
        .unwrap();
    }
    for (path, context, line) in [("file.txt", 23, 40), ("second.txt", 45, 20)] {
        let view = json!({"file":path,"context":context});
        let preview = f.request(json!({"op":"snapshot","view":view})).unwrap();
        f.request(
            json!({"op":"add","view":view,"revision":preview["snapshot"]["revision"],
            "path":path,"body":path,"selection":{"side":"new","start":line,"end":line}}),
        )
        .unwrap();
    }
    let collapsed = f.snapshot();
    assert!(
        collapsed["comments"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["stale"] == false)
    );
    for file in collapsed["snapshot"]["files"].as_array().unwrap() {
        assert!(
            file["rows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["new"] != 20 && r["new"] != 40)
        );
    }
    let id = &collapsed["comments"][0]["id"];
    let read = f.request(json!({"op":"read","id":id,"read":true})).unwrap();
    assert_eq!(
        read["snapshot"]["revision"],
        collapsed["snapshot"]["revision"]
    );
    let exported = f
        .request(json!({"op":"export","revision":read["snapshot"]["revision"]}))
        .unwrap();
    assert!(exported["text"].as_str().unwrap().contains("second.txt"));
    // Editing only hidden validation context still changes the coherent revision.
    fs::write(
        f.repo.join("second.txt"),
        original
            .replace("source line 60\n", "changed line 60\n")
            .replace("source line 20\n", "edited hidden context\n"),
    )
    .unwrap();
    assert!(
        f.request(json!({"op":"export","revision":read["snapshot"]["revision"]}))
            .unwrap_err()
            .contains("Diff changed")
    );
}

#[test]
fn read_markers_persist_without_resolving_or_excluding_feedback() {
    let f = Fixture::new(true);
    f.change();
    let added = f.add(Value::Null);
    let id = &added["comments"][0]["id"];
    assert_eq!(added["comments"][0]["read"], false);
    let read = f.request(json!({"op":"read","id":id,"read":true})).unwrap();
    assert_eq!(read["comments"][0]["read"], true);
    assert_eq!(read["comments"][0]["resolved"], false);
    assert_eq!(read["comments"][0]["delivery"], Value::Null);
    let persisted = f.snapshot();
    assert_eq!(persisted["comments"][0]["read"], true);
    assert_eq!(
        persisted["snapshot"]["revision"],
        added["snapshot"]["revision"]
    );
    assert!(
        f.request(json!({"op":"export","revision":persisted["snapshot"]["revision"]}))
            .is_ok()
    );
    let unread = f
        .request(json!({"op":"read","id":id,"read":false}))
        .unwrap();
    assert_eq!(unread["comments"][0]["read"], false);
    assert!(
        f.request(json!({"op":"read","id":"unknown","read":true}))
            .is_err()
    );
}
