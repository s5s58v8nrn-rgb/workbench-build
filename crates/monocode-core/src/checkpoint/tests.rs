use super::*;

struct Fixture {
    dir: PathBuf,
    repo: PathBuf,
    store: Store,
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("monocode-turn-test-{}", unique_id()));
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init"]).unwrap();
        run_git(&repo, &["config", "user.name", "Test"]).unwrap();
        run_git(&repo, &["config", "user.email", "test@example.invalid"]).unwrap();
        run_git(&repo, &["config", "core.autocrlf", "false"]).unwrap();
        std::fs::write(repo.join("a.txt"), "original\n").unwrap();
        std::fs::write(repo.join("delete.txt"), "remove me\n").unwrap();
        run_git(&repo, &["add", "."]).unwrap();
        run_git(&repo, &["commit", "-m", "initial"]).unwrap();
        Self {
            store: Store::new(dir.join("checkpoints")),
            dir,
            repo,
        }
    }
    fn cwd(&self) -> &str {
        self.repo.to_str().unwrap()
    }
    fn write(&self, path: &str, text: &str) {
        let path = self.repo.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn records_shell_changes_and_preserves_the_index_head_and_saved_result() {
    let f = Fixture::new();
    f.write("a.txt", "user change\n");
    f.write("user.txt", "existing untracked work\n");
    run_git(&f.repo, &["add", "a.txt"]).unwrap();
    let index = std::fs::read(f.repo.join(".git/index")).unwrap();
    let head = run_git(&f.repo, &["rev-parse", "HEAD"]).unwrap();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    // No structured edit events: the actual file state is authoritative.
    f.write("a.txt", "user change\nagent change\n");
    f.write("new.txt", "one\ntwo\n");
    std::fs::remove_file(f.repo.join("delete.txt")).unwrap();
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect::<Vec<_>>(),
        ["a.txt", "delete.txt", "new.txt"]
    );
    assert_eq!(
        (status.files[0].additions, status.files[0].deletions),
        (1, 0)
    );
    assert!(status.files.iter().all(|file| file.exact && file.undoable));
    assert_eq!(std::fs::read(f.repo.join(".git/index")).unwrap(), index);
    assert_eq!(run_git(&f.repo, &["rev-parse", "HEAD"]).unwrap(), head);

    f.write("a.txt", "a later editor change\n");
    // Reopening the store proves the review survives a restart and never reads
    // later contents as though they were this turn's result.
    let reopened = Store::new(f.dir.join("checkpoints"));
    let diff = reopened.file_diff("session", f.cwd(), "a.txt").unwrap();
    assert_eq!(diff.original, "user change\n");
    assert_eq!(diff.current, "user change\nagent change\n");
    let status = reopened.status("session", f.cwd()).unwrap();
    assert!(status.files[0].exact);
    assert!(!status.files[0].undoable);
    assert!(reopened.undo("session", f.cwd(), None).is_err());
    assert!(f.repo.join("new.txt").exists());
    assert!(!f.repo.join("delete.txt").exists());
}

#[test]
fn pending_work_carries_into_later_turns_until_kept_undone_or_committed() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "original\nfirst turn\n");
    f.write("new.txt", "created\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    f.store.begin_turn("session", f.cwd(), "second").unwrap();
    f.write("a.txt", "first turn\nsecond turn\n");
    f.store.finish_turn("session", f.cwd(), "second").unwrap();
    // A turn without edits still shows the session's work.
    f.store.begin_turn("session", f.cwd(), "third").unwrap();
    f.store.finish_turn("session", f.cwd(), "third").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|file| (file.relative.as_str(), file.additions, file.deletions))
            .collect::<Vec<_>>(),
        [("a.txt", 2, 1), ("new.txt", 1, 0)]
    );
    let diff = f.store.file_diff("session", f.cwd(), "a.txt").unwrap();
    assert_eq!(diff.original, "original\n");
    assert_eq!(diff.current, "first turn\nsecond turn\n");
    assert!(status.files.iter().all(|file| file.undoable));

    // Undo reverts the whole session, including files from earlier turns.
    f.store.undo("session", f.cwd(), None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "original\n"
    );
    assert!(!f.repo.join("new.txt").exists());
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
    assert!(f.dir.join("checkpoints/session/turns/first.json").exists());
}

#[test]
fn question_after_user_edits_does_not_reenable_undo_for_those_paths() {
    let f = Fixture::new();
    f.store.begin_turn("s", f.cwd(), "first").unwrap();
    for path in ["a.txt", "new.txt", "untouched.txt"] {
        f.write(path, "agent\n");
    }
    f.store.finish_turn("s", f.cwd(), "first").unwrap();
    f.write("a.txt", "my edits\n");
    f.write("new.txt", "my edits\n");
    f.store.begin_turn("s", f.cwd(), "question").unwrap();
    f.store.finish_turn("s", f.cwd(), "question").unwrap();
    let status = f.store.status("s", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "untouched.txt");
    f.store.undo("s", f.cwd(), None).unwrap();
    assert!(!f.repo.join("untouched.txt").exists());
    for path in ["a.txt", "new.txt"] {
        assert_eq!(std::fs::read(f.repo.join(path)).unwrap(), b"my edits\n");
    }
}

#[test]
fn files_discarded_outside_the_app_leave_the_review_for_good() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent\n");
    f.write("new.txt", "created\n");
    std::fs::remove_file(f.repo.join("delete.txt")).unwrap();
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    assert_eq!(f.store.status("session", f.cwd()).unwrap().files.len(), 3);
    // The Git panel's Discard: restore tracked files, remove the new one.
    run_git(&f.repo, &["checkout", "--", "a.txt", "delete.txt"]).unwrap();
    std::fs::remove_file(f.repo.join("new.txt")).unwrap();
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
    // A later edit outside a turn does not bring the old diff back.
    f.write("a.txt", "agent\n");
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
}

#[test]
fn discarding_one_file_keeps_the_others_pending() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent\n");
    f.write("b.txt", "agent b\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    run_git(&f.repo, &["checkout", "--", "a.txt"]).unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|f| f.relative.as_str())
            .collect::<Vec<_>>(),
        ["b.txt"]
    );
}

#[test]
fn kept_committed_and_untouched_files_start_each_turn_fresh() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent\n");
    f.write("b.txt", "agent b\n");
    f.write("c.txt", "agent c\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    f.store.keep("session", f.cwd(), Some("b.txt")).unwrap();
    run_git(&f.repo, &["add", "c.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "c"]).unwrap();
    f.write("user.txt", "edited between turns\n");
    f.store.begin_turn("session", f.cwd(), "second").unwrap();
    f.write("b.txt", "agent b\nagain\n");
    f.store.finish_turn("session", f.cwd(), "second").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|file| (file.relative.as_str(), file.additions, file.deletions))
            .collect::<Vec<_>>(),
        // a.txt carries over; b.txt was kept, so only its new line counts;
        // the commit took c.txt and nobody's turn wrote user.txt.
        [("a.txt", 1, 1), ("b.txt", 1, 0)]
    );
}

#[test]
fn continuing_an_unfinished_turn_preserves_its_baseline_and_edit_evidence() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.store.begin_turn("other", f.cwd(), "other").unwrap();
    f.write("a.txt", "session edit\n");
    f.store
        .capture("session", f.cwd(), &["a.txt".into()])
        .unwrap();
    f.write("foreign.txt", "other session\n");
    // The UI reloads before it can finish the first checkpoint, then continues.
    let reopened = Store::new(f.dir.join("checkpoints"));
    reopened.begin_turn("session", f.cwd(), "continue").unwrap();
    reopened
        .finish_turn("session", f.cwd(), "continue")
        .unwrap();
    let status = reopened.status("session", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "a.txt");
    assert!(!status.files[0].undoable);
    let diff = reopened.file_diff("session", f.cwd(), "a.txt").unwrap();
    assert_eq!(diff.original, "original\n");
    assert_eq!(diff.current, "session edit\n");
}

#[test]
fn recovers_edits_when_an_older_version_replaced_an_unfinished_baseline() {
    for committed in [false, true] {
        let f = Fixture::new();
        f.store.begin_turn("session", f.cwd(), "first").unwrap();
        f.write("a.txt", "session edit\n");
        f.write("foreign.txt", "other session\n");
        // Simulate the old Continue path losing the active metadata, but
        // leaving its original Git-backed baseline reference intact.
        let mut review = read_review(&f.store.session_dir("session"))
            .unwrap()
            .unwrap();
        review.active = None;
        write_review(&f.store.session_dir("session"), &review).unwrap();
        if committed {
            run_git(&f.repo, &["add", "a.txt"]).unwrap();
            run_git(&f.repo, &["commit", "-m", "accept edit"]).unwrap();
        }
        f.store.begin_turn("session", f.cwd(), "continue").unwrap();
        f.store.finish_turn("session", f.cwd(), "continue").unwrap();
        assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
        f.store
            .recover_orphaned_turn("session", f.cwd(), &["removed-fixture.txt".into()])
            .unwrap();
        assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
        f.store
            .recover_orphaned_turn("session", f.cwd(), &["a.txt".into()])
            .unwrap();
        let reopened = Store::new(f.dir.join("checkpoints"));
        let status = reopened.status("session", f.cwd()).unwrap();
        if committed {
            assert!(status.files.is_empty());
        } else {
            assert_eq!(status.files.len(), 1);
            assert_eq!(status.files[0].relative, "a.txt");
            assert!(!status.files[0].undoable);
            let diff = reopened.file_diff("session", f.cwd(), "a.txt").unwrap();
            assert_eq!(diff.original, "original\n");
            assert_eq!(diff.current, "session edit\n");
        }
    }
}

#[test]
fn overlapping_turns_keep_exact_diffs_but_cannot_restore_shared_work() {
    let f = Fixture::new();
    f.write("a.txt", "top\n\nbottom\n");
    f.store.begin_turn("a", f.cwd(), "first").unwrap();
    f.store.begin_turn("b", f.cwd(), "second").unwrap();
    f.write("a.txt", "top edited by a\n\nbottom edited by b\n");
    for id in ["a", "b"] {
        f.store.capture(id, f.cwd(), &["a.txt".into()]).unwrap();
    }
    f.store.finish_turn("a", f.cwd(), "first").unwrap();
    f.store.finish_turn("b", f.cwd(), "second").unwrap();
    for id in ["a", "b"] {
        let status = f.store.status(id, f.cwd()).unwrap();
        assert_eq!(
            (status.files[0].additions, status.files[0].deletions),
            (2, 2)
        );
        assert!(status.files[0].exact);
        assert!(!status.files[0].undoable);
        assert!(f.store.undo(id, f.cwd(), None).is_err());
        assert_eq!(
            f.store.file_diff(id, f.cwd(), "a.txt").unwrap().current,
            "top edited by a\n\nbottom edited by b\n"
        );
    }
}

#[test]
fn interrupted_save_or_crash_cannot_claim_edits_between_turns() {
    for crash in [false, true] {
        let f = Fixture::new();
        f.store.begin_turn("s", f.cwd(), "first").unwrap();
        f.write("a.txt", "provider\n");
        let dir = f.store.session_dir("s");
        if crash {
            let mut review = read_review(&dir).unwrap().unwrap();
            let owner = review.active.as_mut().unwrap().owner.as_mut().unwrap();
            owner.launch = "previous".into();
            write_review(&dir, &review).unwrap();
        } else {
            f.store.interrupt_turn("s", f.cwd(), "first").unwrap();
        }
        f.write("personal.txt", "mine\n");
        f.write("a.txt", "my edit\n");
        let reopened = Store::new(f.dir.join("checkpoints"));
        reopened.begin_turn("s", f.cwd(), "question").unwrap();
        reopened.finish_turn("s", f.cwd(), "question").unwrap();
        assert!(reopened.status("s", f.cwd()).unwrap().files.is_empty());
        reopened.undo("s", f.cwd(), None).unwrap();
        assert_eq!(
            std::fs::read(f.repo.join("personal.txt")).unwrap(),
            b"mine\n"
        );
        assert_eq!(std::fs::read(f.repo.join("a.txt")).unwrap(), b"my edit\n");
    }
}

#[test]
fn abandoned_turns_from_exited_processes_do_not_share_later_turns() {
    let f = Fixture::new();
    f.store.begin_turn("crashed", f.cwd(), "first").unwrap();
    f.store.begin_turn("legacy", f.cwd(), "second").unwrap();
    let crashed = f.store.session_dir("crashed");
    let mut review = read_review(&crashed).unwrap().unwrap();
    review
        .active
        .as_mut()
        .unwrap()
        .owner
        .as_mut()
        .unwrap()
        .launch = "exited".into();
    write_review(&crashed, &review).unwrap();
    let legacy = f.store.session_dir("legacy");
    let mut review = read_review(&legacy).unwrap().unwrap();
    review.active.as_mut().unwrap().owner = None;
    write_review(&legacy, &review).unwrap();

    f.store.begin_turn("live", f.cwd(), "third").unwrap();
    f.write("a.txt", "edited from the shell\n");
    f.store.finish_turn("live", f.cwd(), "third").unwrap();
    let status = f.store.status("live", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "a.txt");
    assert!(status.files[0].undoable);
}

#[test]
fn shared_turns_only_review_files_with_their_own_successful_edit_events() {
    let f = Fixture::new();
    f.store.begin_turn("reader", f.cwd(), "first").unwrap();
    f.store.begin_turn("writer", f.cwd(), "second").unwrap();
    f.write("a.txt", "edited by the writer\n");
    f.store
        .capture("writer", f.cwd(), &["a.txt".into()])
        .unwrap();
    // The reader's temporary test fixture is removed before it finishes.
    f.write("temporary.txt", "temporary test\n");
    f.store
        .capture("reader", f.cwd(), &["temporary.txt".into()])
        .unwrap();
    std::fs::remove_file(f.repo.join("temporary.txt")).unwrap();
    f.store.finish_turn("reader", f.cwd(), "first").unwrap();
    f.store.finish_turn("writer", f.cwd(), "second").unwrap();

    let reopened = Store::new(f.dir.join("checkpoints"));
    assert!(reopened.status("reader", f.cwd()).unwrap().files.is_empty());
    let status = reopened.status("writer", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "a.txt");
    assert!(!status.files[0].undoable);
    // The complete workspace recording is retained separately from attribution.
    assert_eq!(
        reopened
            .file_diff("reader", f.cwd(), "a.txt")
            .unwrap()
            .current,
        "edited by the writer\n"
    );
}

#[test]
fn shared_turns_with_different_edits_do_not_claim_each_others_files() {
    let f = Fixture::new();
    f.store.begin_turn("a", f.cwd(), "first").unwrap();
    f.store.begin_turn("b", f.cwd(), "second").unwrap();
    f.write("a.txt", "edited by a\n");
    // Windows strips trailing spaces from file names, so only the leading
    // space can be exercised there.
    let literal = if cfg!(windows) {
        " literal name .txt"
    } else {
        " literal name .txt "
    };
    f.write(literal, "edited by b\n");
    f.store.capture("a", f.cwd(), &["a.txt".into()]).unwrap();
    f.store
        .capture(
            "b",
            f.cwd(),
            &[f.repo.join(literal).to_string_lossy().into()],
        )
        .unwrap();
    f.store.finish_turn("a", f.cwd(), "first").unwrap();
    f.store.finish_turn("b", f.cwd(), "second").unwrap();
    for (id, relative) in [("a", "a.txt"), ("b", literal)] {
        let status = f.store.status(id, f.cwd()).unwrap();
        assert_eq!(status.files.len(), 1);
        assert_eq!(status.files[0].relative, relative);
    }
}

#[test]
fn old_shared_recordings_without_edit_evidence_do_not_claim_workspace_changes() {
    let f = Fixture::new();
    f.store.begin_turn("reader", f.cwd(), "first").unwrap();
    f.store.begin_turn("writer", f.cwd(), "second").unwrap();
    f.write("a.txt", "foreign change\n");
    f.store.finish_turn("reader", f.cwd(), "first").unwrap();
    let path = f.dir.join("checkpoints/reader/turn-review.json");
    let mut review: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    review["latest"].as_object_mut().unwrap().remove("edited");
    std::fs::write(path, serde_json::to_vec(&review).unwrap()).unwrap();
    let reopened = Store::new(f.dir.join("checkpoints"));
    assert!(reopened.status("reader", f.cwd()).unwrap().files.is_empty());
}

#[test]
fn nested_turns_share_work_but_sibling_path_prefixes_do_not() {
    let f = Fixture::new();
    f.write("nested/a.txt", "child baseline\n");
    f.write("nested-other/a.txt", "sibling baseline\n");
    let child = f.repo.join("nested");
    let sibling = f.repo.join("nested-other");
    let child_cwd = child.to_str().unwrap();
    let sibling_cwd = sibling.to_str().unwrap();

    f.store.begin_turn("child", child_cwd, "first").unwrap();
    f.store.begin_turn("sibling", sibling_cwd, "first").unwrap();
    f.write("nested/a.txt", "independent child change\n");
    f.store.finish_turn("child", child_cwd, "first").unwrap();
    let status = f.store.status("child", child_cwd).unwrap();
    assert_eq!(status.files.len(), 1);
    assert!(status.files[0].undoable);
    f.store
        .finish_turn("sibling", sibling_cwd, "first")
        .unwrap();

    f.store.begin_turn("parent", f.cwd(), "second").unwrap();
    f.store.begin_turn("child", child_cwd, "second").unwrap();
    f.write("nested/a.txt", "shared parent and child change\n");
    f.store
        .capture("parent", f.cwd(), &["nested/a.txt".into()])
        .unwrap();
    f.store
        .capture("child", child_cwd, &["a.txt".into()])
        .unwrap();
    f.store.finish_turn("parent", f.cwd(), "second").unwrap();
    f.store.finish_turn("child", child_cwd, "second").unwrap();
    for (id, cwd) in [("parent", f.cwd()), ("child", child_cwd)] {
        let status = f.store.status(id, cwd).unwrap();
        assert_eq!(status.files.len(), 1);
        assert!(status.files[0].exact);
        assert!(!status.files[0].undoable);
        assert!(f.store.undo(id, cwd, None).is_err());
    }
}

#[test]
fn undo_restores_only_recorded_files_and_keep_retains_history() {
    let f = Fixture::new();
    f.write("user.txt", "user baseline\n");
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent\n");
    f.write("user.txt", "user baseline\nagent addition\n");
    f.write("new.txt", "created\n");
    std::fs::remove_file(f.repo.join("delete.txt")).unwrap();
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    f.write("unrelated.txt", "later work\n");
    let index = std::fs::read(f.repo.join(".git/index")).unwrap();
    f.store.keep("session", f.cwd(), Some("a.txt")).unwrap();
    f.store.undo("session", f.cwd(), None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "agent\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.join("user.txt")).unwrap(),
        "user baseline\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.join("delete.txt")).unwrap(),
        "remove me\n"
    );
    assert!(f.repo.join("unrelated.txt").exists());
    assert!(!f.repo.join("new.txt").exists());
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
    assert_eq!(std::fs::read(f.repo.join(".git/index")).unwrap(), index);
    assert!(f.dir.join("checkpoints/session/turns/first.json").exists());
    f.store.forget("session").unwrap();
    assert!(
        run_git(
            &f.repo,
            &["for-each-ref", "refs/monocode/checkpoints/session/"]
        )
        .unwrap()
        .is_empty()
    );
}

#[test]
fn failures_and_incomplete_turns_never_fall_back_to_the_previous_result() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "first\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    f.store.begin_turn("session", f.cwd(), "second").unwrap();
    assert!(
        f.store
            .status("session", f.cwd())
            .unwrap_err()
            .contains("without a final")
    );
    // Stale completion from a cancelled turn must not settle a newer turn.
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    assert!(f.store.status("session", f.cwd()).is_err());
    run_git(&f.repo, &["config", "core.sparseCheckout", "true"]).unwrap();
    assert!(f.store.finish_turn("session", f.cwd(), "second").is_err());
    assert!(
        f.store
            .status("session", f.cwd())
            .unwrap_err()
            .contains("sparse")
    );
    run_git(&f.repo, &["config", "core.sparseCheckout", "false"]).unwrap();
    f.store.begin_turn("session", f.cwd(), "third").unwrap();
    f.store.finish_turn("session", f.cwd(), "third").unwrap();
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
}

#[test]
fn records_empty_binary_and_unusual_paths_without_the_old_file_limit() {
    let f = Fixture::new();
    f.write(".gitignore", "ignored/\n");
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("ignored/file.txt", "ignored\n");
    for index in 0..501 {
        f.write(&format!("new/{index}.txt"), "");
    }
    f.write("binary.bin", "\0binary");
    let path = if cfg!(windows) {
        "café name.txt"
    } else {
        "café\tname\n.txt"
    };
    f.write(path, "new\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 503);
    assert!(
        status
            .files
            .iter()
            .any(|file| file.relative == path && file.additions == 1)
    );
    assert!(
        f.store
            .file_diff("session", f.cwd(), "binary.bin")
            .unwrap()
            .binary
    );
    assert_eq!(
        f.store.file_diff("session", f.cwd(), path).unwrap().current,
        "new\n"
    );
}

#[test]
fn commits_during_the_turn_clear_review_but_preserve_the_recorded_diff() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "committed during the turn\n");
    run_git(&f.repo, &["add", "."]).unwrap();
    run_git(&f.repo, &["commit", "-m", "agent changes"]).unwrap();
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    assert!(
        run_git(&f.repo, &["status", "--porcelain"])
            .unwrap()
            .is_empty()
    );
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
    let diff = f.store.file_diff("session", f.cwd(), "a.txt").unwrap();
    assert_eq!(diff.original, "original\n");
    assert_eq!(diff.current, "committed during the turn\n");
}

#[test]
fn commits_after_the_turn_clear_modified_created_and_deleted_files() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent change\n");
    f.write("new.txt", "new file\n");
    std::fs::remove_file(f.repo.join("delete.txt")).unwrap();
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    assert_eq!(f.store.status("session", f.cwd()).unwrap().files.len(), 3);

    // The commit can include further edits made after the recorded turn.
    f.write("a.txt", "agent change\nuser addition\n");
    run_git(&f.repo, &["add", "-A"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "accept changes"]).unwrap();
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
    assert_eq!(
        f.store
            .file_diff("session", f.cwd(), "a.txt")
            .unwrap()
            .current,
        "agent change\n"
    );
    assert!(f.dir.join("checkpoints/session/turns/first.json").exists());
}

#[test]
fn unrelated_and_partial_commits_preserve_pending_files_and_exact_counts() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent change\n");
    f.write("new.txt", "new file\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();

    f.write("unrelated.txt", "other work\n");
    run_git(&f.repo, &["add", "unrelated.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "unrelated work"]).unwrap();
    assert_eq!(f.store.status("session", f.cwd()).unwrap().files.len(), 2);

    run_git(&f.repo, &["add", "a.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "accept one file"]).unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "new.txt");
    assert_eq!(
        (status.files[0].additions, status.files[0].deletions),
        (1, 0)
    );
    assert!(status.files[0].exact);
    assert!(!status.files[0].undoable);
}

#[test]
fn committing_only_part_of_a_files_changes_keeps_it_pending() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "first change\nsecond change\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "first change\n");
    run_git(&f.repo, &["add", "a.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "accept part of the file"]).unwrap();
    f.write("a.txt", "first change\nsecond change\n");
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "a.txt");
    assert_eq!(
        (status.files[0].additions, status.files[0].deletions),
        (2, 1)
    );
}

#[test]
fn committed_results_do_not_reappear_after_later_edits_or_restarts() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent change\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    run_git(&f.repo, &["add", "a.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "accept changes"]).unwrap();
    // A later edit must not keep the already committed turn's card alive.
    f.write("a.txt", "later editor change\n");
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());

    run_git(&f.repo, &["add", "a.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "later work"]).unwrap();
    f.write("a.txt", "another editor change\n");
    let reopened = Store::new(f.dir.join("checkpoints"));
    assert!(
        reopened
            .status("session", f.cwd())
            .unwrap()
            .files
            .is_empty()
    );
    assert_eq!(
        reopened
            .file_diff("session", f.cwd(), "a.txt")
            .unwrap()
            .current,
        "agent change\n"
    );
}

#[test]
fn presentation_status_never_writes_the_recording_index_head_or_dirty_files() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write("a.txt", "agent change\n");
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    assert_eq!(
        f.store
            .status_readonly("session", f.cwd())
            .unwrap()
            .files
            .len(),
        1
    );
    run_git(&f.repo, &["add", "a.txt"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "accept changes"]).unwrap();
    f.write("a.txt", "later user edit\n");
    f.write("user.txt", "untracked user work\n");
    let review = f.store.session_dir("session").join("turn-review.json");
    let recording = std::fs::read(&review).unwrap();
    let index = std::fs::read(f.repo.join(".git/index")).unwrap();
    let head = run_git(&f.repo, &["rev-parse", "HEAD"]).unwrap();
    assert!(
        f.store
            .status_readonly("session", f.cwd())
            .unwrap()
            .files
            .is_empty()
    );
    assert_eq!(std::fs::read(&review).unwrap(), recording);
    assert_eq!(std::fs::read(f.repo.join(".git/index")).unwrap(), index);
    assert_eq!(run_git(&f.repo, &["rev-parse", "HEAD"]).unwrap(), head);
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "later user edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.join("user.txt")).unwrap(),
        "untracked user work\n"
    );
    // The ordinary review read still durably dismisses accepted paths.
    assert!(f.store.status("session", f.cwd()).unwrap().files.is_empty());
    assert_ne!(std::fs::read(&review).unwrap(), recording);
}

#[test]
fn presentation_status_reads_the_latest_native_or_original_desktop_session_id_in_place() {
    let f = Fixture::new();
    let desktop = "44f70dd0-6ad2-47f0-baea-aebad5f36d2c";
    let aliases = vec!["42".to_string(), desktop.to_string()];
    f.store.begin_turn(desktop, f.cwd(), "desktop").unwrap();
    f.write("a.txt", "desktop result\n");
    f.store.finish_turn(desktop, f.cwd(), "desktop").unwrap();
    assert_eq!(
        f.store
            .status_readonly_aliases(&aliases, f.cwd())
            .unwrap()
            .files[0]
            .relative,
        "a.txt"
    );
    assert!(!f.store.session_dir("42").exists());
    f.store.begin_turn("42", f.cwd(), "native").unwrap();
    f.write("delete.txt", "native result\n");
    f.store.finish_turn("42", f.cwd(), "native").unwrap();
    let set_time = |session: &str, seconds| {
        std::fs::File::options()
            .write(true)
            .open(f.store.session_dir(session).join("turn-review.json"))
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds)),
            )
            .unwrap();
    };
    set_time(desktop, 1_000);
    set_time("42", 2_000);
    assert_eq!(
        f.store
            .status_readonly_aliases(&aliases, f.cwd())
            .unwrap()
            .files[0]
            .relative,
        "delete.txt"
    );
    set_time(desktop, 3_000);
    assert_eq!(
        f.store
            .status_readonly_aliases(&aliases, f.cwd())
            .unwrap()
            .files[0]
            .relative,
        "a.txt"
    );
}

#[test]
fn commits_clear_review_in_nested_workspaces_and_repositories_without_head() {
    let f = Fixture::new();
    let nested = f.repo.join("nested");
    let unborn = f.dir.join("unborn");
    std::fs::create_dir(&nested).unwrap();
    std::fs::create_dir(&unborn).unwrap();
    run_git(&unborn, &["init"]).unwrap();
    run_git(&unborn, &["config", "user.name", "Test"]).unwrap();
    run_git(&unborn, &["config", "user.email", "test@example.invalid"]).unwrap();

    for (session, root) in [("nested", nested), ("unborn", unborn)] {
        let cwd = root.to_str().unwrap();
        let pending = "café pending.txt";
        f.store.begin_turn(session, cwd, "first").unwrap();
        std::fs::write(root.join("committed.txt"), "accepted\n").unwrap();
        std::fs::write(root.join(pending), "pending\n").unwrap();
        f.store.finish_turn(session, cwd, "first").unwrap();
        run_git(&root, &["add", "committed.txt"]).unwrap();
        run_git(&root, &["commit", "-m", "accept one file"]).unwrap();
        let status = f.store.status(session, cwd).unwrap();
        assert_eq!(status.files.len(), 1);
        assert_eq!(status.files[0].relative, pending);
        run_git(&root, &["add", pending]).unwrap();
        run_git(&root, &["commit", "-m", "accept remaining work"]).unwrap();
        assert!(f.store.status(session, cwd).unwrap().files.is_empty());
    }
}

#[test]
fn linked_worktrees_have_independent_recordings_and_indexes() {
    let f = Fixture::new();
    let linked = f.dir.join("linked");
    run_git(
        &f.repo,
        &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    )
    .unwrap();
    let cwd = linked.to_str().unwrap();
    let git_dir = run_git(&linked, &["rev-parse", "--absolute-git-dir"]).unwrap();
    let index_path = PathBuf::from(String::from_utf8(git_dir).unwrap().trim()).join("index");
    let index = std::fs::read(&index_path).unwrap();
    f.store.begin_turn("main", f.cwd(), "first").unwrap();
    f.store.begin_turn("linked", cwd, "second").unwrap();
    f.write("a.txt", "main change\n");
    std::fs::write(linked.join("delete.txt"), "linked change\n").unwrap();
    f.store.finish_turn("main", f.cwd(), "first").unwrap();
    f.store.finish_turn("linked", cwd, "second").unwrap();
    assert_eq!(
        f.store.status("main", f.cwd()).unwrap().files[0].relative,
        "a.txt"
    );
    let status = f.store.status("linked", cwd).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "delete.txt");
    assert!(status.files[0].undoable);
    assert_eq!(std::fs::read(&index_path).unwrap(), index);
    f.store.undo("linked", cwd, None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "main change\n"
    );
}

#[cfg(unix)]
#[test]
fn preserves_literal_paths_and_records_modes_and_symlinks_safely() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let f = Fixture::new();
    run_git(&f.repo, &["config", "core.fileMode", "true"]).unwrap();
    let path = " literal => name .txt ";
    f.write(path, "baseline\n");
    f.store.begin_turn("session", f.cwd(), "first").unwrap();
    f.write(path, "changed\n");
    std::fs::set_permissions(f.repo.join("a.txt"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(f.repo.join("delete.txt"), f.repo.join("renamed.txt")).unwrap();
    symlink("a.txt", f.repo.join("link.txt")).unwrap();
    f.store.finish_turn("session", f.cwd(), "first").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 5);
    let link = status
        .files
        .iter()
        .find(|file| file.relative == "link.txt")
        .unwrap();
    assert!(link.exact);
    assert!(!link.undoable);
    let diff = f.store.file_diff("session", f.cwd(), path).unwrap();
    assert_eq!(diff.original, "baseline\n");
    assert_eq!(diff.current, "changed\n");
    f.store.undo("session", f.cwd(), Some(path)).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join(path)).unwrap(),
        "baseline\n"
    );
    f.store.undo("session", f.cwd(), Some("a.txt")).unwrap();
    assert_eq!(file_mode(&f.repo.join("a.txt")).unwrap() & 0o111, 0);
    for path in ["../a.txt", "/a.txt", "a/../a.txt", "./a.txt", ".git/config"] {
        assert!(f.store.file_diff("session", f.cwd(), path).is_err());
    }
}

#[test]
fn checkpoints_scope_nested_workspaces_and_repositories_without_head() {
    let f = Fixture::new();
    f.write("nested/a.txt", "nested\n");
    let cwd = f.repo.join("nested");
    let cwd = cwd.to_str().unwrap();
    f.store.begin_turn("nested", cwd, "first").unwrap();
    f.write("nested/a.txt", "nested\nchanged\n");
    f.write("a.txt", "outside scope\n");
    f.store.finish_turn("nested", cwd, "first").unwrap();
    let status = f.store.status("nested", cwd).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "a.txt");
    assert_eq!(
        f.store.file_diff("nested", cwd, "a.txt").unwrap().current,
        "nested\nchanged\n"
    );
    f.store.undo("nested", cwd, None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "outside scope\n"
    );

    let unborn = f.dir.join("unborn");
    std::fs::create_dir(&unborn).unwrap();
    run_git(&unborn, &["init"]).unwrap();
    let cwd = unborn.to_str().unwrap();
    f.store.begin_turn("unborn", cwd, "first").unwrap();
    std::fs::write(unborn.join("new.txt"), "new\n").unwrap();
    f.store.finish_turn("unborn", cwd, "first").unwrap();
    assert_eq!(f.store.status("unborn", cwd).unwrap().files[0].additions, 1);
    f.store.undo("unborn", cwd, None).unwrap();
    assert!(!unborn.join("new.txt").exists());
}

#[test]
fn removing_ignore_rules_never_claims_preexisting_files_or_directories() {
    for warm in [false, true] {
        let f = Fixture::new();
        f.write("local.txt", "mine\n");
        f.write("private/nested/data", "mine\n");
        if warm {
            f.store.begin_turn("s", f.cwd(), "warm").unwrap();
            f.store.finish_turn("s", f.cwd(), "warm").unwrap();
        }
        let rules = "local.txt\nprivate/\n";
        f.write(".gitignore", rules);
        f.store.begin_turn("s", f.cwd(), "rules").unwrap();
        f.write(".gitignore", "");
        f.store.finish_turn("s", f.cwd(), "rules").unwrap();
        let status = f.store.status("s", f.cwd()).unwrap();
        assert_eq!(status.files.len(), 1);
        assert_eq!(status.files[0].relative, ".gitignore");
        f.store.undo("s", f.cwd(), None).unwrap();
        assert_eq!(
            std::fs::read_to_string(f.repo.join(".gitignore")).unwrap(),
            rules
        );
        for path in ["local.txt", "private/nested/data"] {
            assert_eq!(std::fs::read(f.repo.join(path)).unwrap(), b"mine\n");
        }
    }
}

#[test]
fn reuses_private_index_across_turns_for_add_modify_delete_undo_and_gitignore() {
    let f = Fixture::new();
    for i in 0..32 {
        f.write(&format!("bulk/file-{i}.txt"), &format!("baseline {i}\n"));
    }
    run_git(&f.repo, &["add", "."]).unwrap();
    run_git(&f.repo, &["commit", "-m", "bulk baseline"]).unwrap();

    // Keep a staged user change in the real Git index to assert zero pollution.
    f.write("staged.txt", "user staged work\n");
    run_git(&f.repo, &["add", "staged.txt"]).unwrap();
    let real_index = std::fs::read(f.repo.join(".git/index")).unwrap();
    let canonical_repo = std::fs::canonicalize(&f.repo).unwrap();
    let private_index = private_index_path(&f.store.root, &canonical_repo);

    // Turn 1: cold seed on begin_turn, warm reuse on finish_turn, covering add/modify/delete/undo.
    f.store.begin_turn("session", f.cwd(), "t1").unwrap();
    assert!(private_index.is_file());
    assert!(!index_lock_path(&private_index).exists());
    assert_eq!(f.store.snapshot_counts(f.cwd()), (1, 0));

    f.write("a.txt", "original\nmodified\n");
    f.write("added.txt", "brand new\n");
    std::fs::remove_file(f.repo.join("delete.txt")).unwrap();
    f.store.finish_turn("session", f.cwd(), "t1").unwrap();
    assert_eq!(f.store.snapshot_counts(f.cwd()), (1, 1));
    assert_eq!(
        std::fs::read(f.repo.join(".git/index")).unwrap(),
        real_index
    );

    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|file| (file.relative.as_str(), file.status.as_str()))
            .collect::<Vec<_>>(),
        [
            ("a.txt", "modified"),
            ("added.txt", "added"),
            ("delete.txt", "deleted"),
        ]
    );
    assert!(status.files.iter().all(|file| file.exact && file.undoable));

    f.store.undo("session", f.cwd(), None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "original\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.join("delete.txt")).unwrap(),
        "remove me\n"
    );
    assert!(!f.repo.join("added.txt").exists());
    assert_eq!(
        std::fs::read(f.repo.join(".git/index")).unwrap(),
        real_index
    );

    // Turn 2: newly ignored untracked file is pruned from the reused private index.
    f.write("scratch.log", "before ignore\n");
    f.store.begin_turn("session", f.cwd(), "t2").unwrap();
    assert_eq!(f.store.snapshot_counts(f.cwd()), (1, 2));
    f.write(".gitignore", "*.log\n");
    f.write("scratch.log", "edited after ignore\n");
    f.store.finish_turn("session", f.cwd(), "t2").unwrap();
    assert_eq!(f.store.snapshot_counts(f.cwd()), (1, 3));
    f.store.keep("session", f.cwd(), None).unwrap();

    // Turn 3 (reopened store): still reuses the persisted private index on disk and
    // skips ignored scratch.log edits.
    let reopened = Store::new(f.dir.join("checkpoints"));
    reopened.begin_turn("session", f.cwd(), "t3").unwrap();
    f.write("scratch.log", "ignored edit inside turn 3\n");
    f.write("a.txt", "original\nturn 3\n");
    reopened.finish_turn("session", f.cwd(), "t3").unwrap();
    assert_eq!(reopened.snapshot_counts(f.cwd()), (0, 2));
    let status = reopened.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect::<Vec<_>>(),
        ["a.txt"]
    );
    reopened.undo("session", f.cwd(), None).unwrap();
    assert_eq!(
        std::fs::read(f.repo.join(".git/index")).unwrap(),
        real_index
    );

    // Turn 4: a force-tracked file matching .gitignore in HEAD is still captured.
    f.write("tracked.log", "tracked v1\n");
    run_git(&f.repo, &["add", "-f", "tracked.log"]).unwrap();
    run_git(&f.repo, &["commit", "-m", "force track log"]).unwrap();
    let index_after_commit = std::fs::read(f.repo.join(".git/index")).unwrap();
    reopened.begin_turn("session", f.cwd(), "t4").unwrap();
    f.write("tracked.log", "tracked v2\n");
    reopened.finish_turn("session", f.cwd(), "t4").unwrap();
    let status = reopened.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect::<Vec<_>>(),
        ["tracked.log"]
    );
    reopened.undo("session", f.cwd(), None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join("tracked.log")).unwrap(),
        "tracked v1\n"
    );
    assert_eq!(
        std::fs::read(f.repo.join(".git/index")).unwrap(),
        index_after_commit
    );

    // Turn 5: corrupt private index + stale .lock self-heals cleanly without touching .git/index.
    std::fs::write(&private_index, b"corrupt-index-bytes").unwrap();
    std::fs::write(index_lock_path(&private_index), b"stale").unwrap();
    reopened.begin_turn("session", f.cwd(), "t5").unwrap();
    assert!(!index_lock_path(&private_index).exists());
    assert_eq!(reopened.snapshot_counts(f.cwd()).0, 1);
    f.write("a.txt", "original\nrebuilt\n");
    reopened.finish_turn("session", f.cwd(), "t5").unwrap();
    assert_eq!(reopened.snapshot_counts(f.cwd()), (1, 5));
    let status = reopened.status("session", f.cwd()).unwrap();
    assert_eq!(
        status
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect::<Vec<_>>(),
        ["a.txt"]
    );
    assert_eq!(
        std::fs::read(f.repo.join(".git/index")).unwrap(),
        index_after_commit
    );
}

#[test]
fn per_repo_locks_run_different_repos_in_parallel_and_serialize_same_repo() {
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;
    use std::time::Duration;

    let repo_a = Fixture::new();
    let repo_b = Fixture::new();
    let store = Store::new(repo_a.dir.join("shared-checkpoints"));
    let cwd_a = repo_a.cwd().to_owned();
    let cwd_b = repo_b.cwd().to_owned();
    let index_a_before = std::fs::read(repo_a.repo.join(".git/index")).unwrap();
    let index_b_before = std::fs::read(repo_b.repo.join(".git/index")).unwrap();

    // 1. Holding repo A's lock must not block repo B operations running via store.exclusive.
    let (a_locked_tx, a_locked_rx) = mpsc::channel();
    let (b_done_tx, b_done_rx) = mpsc::channel();
    let store_a = store.clone();
    let cwd_a_t1 = cwd_a.clone();
    let holder = std::thread::spawn(move || {
        store_a
            .exclusive(|s| {
                s.capture("sess_a", &cwd_a_t1, &[])?;
                s.begin_turn("sess_a", &cwd_a_t1, "t1")?;
                a_locked_tx.send(()).unwrap();
                b_done_rx
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(|e| format!("repo B was serialized behind repo A: {e}"))?;
                s.finish_turn("sess_a", &cwd_a_t1, "t1")
            })
            .unwrap();
    });

    a_locked_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    store
        .exclusive(|s| {
            s.begin_turn("sess_b", &cwd_b, "t1")?;
            std::fs::write(repo_b.repo.join("a.txt"), "original\nparallel b\n")
                .map_err(|e| e.to_string())?;
            s.finish_turn("sess_b", &cwd_b, "t1")?;
            let status = s.status("sess_b", &cwd_b)?;
            assert_eq!(status.files.len(), 1);
            assert_eq!(status.files[0].relative, "a.txt");
            s.undo("sess_b", &cwd_b, None)?;
            Ok(())
        })
        .unwrap();
    b_done_tx.send(()).unwrap();
    holder.join().unwrap();

    // 2. Same repository (including a nested subdirectory) must strictly serialize.
    repo_a.write("nested/sub.txt", "nested\n");
    let nested_cwd = repo_a.repo.join("nested").to_str().unwrap().to_owned();
    let active_in_a = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = mpsc::channel();
    let store_s1 = store.clone();
    let cwd_a_s1 = cwd_a.clone();
    let active_s1 = Arc::clone(&active_in_a);
    let first = std::thread::spawn(move || {
        store_s1
            .exclusive_for(&cwd_a_s1, |_| {
                active_s1.store(true, Ordering::SeqCst);
                entered_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(60));
                active_s1.store(false, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
    });

    entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let store_s2 = store.clone();
    let active_s2 = Arc::clone(&active_in_a);
    let second = std::thread::spawn(move || {
        store_s2
            .exclusive_for(&nested_cwd, |s| {
                assert!(
                    !active_s2.load(Ordering::SeqCst),
                    "same-repo nested workspace entered while root lock was held"
                );
                s.begin_turn("nested", &nested_cwd, "t2")?;
                s.finish_turn("nested", &nested_cwd, "t2")
            })
            .unwrap();
    });
    first.join().unwrap();
    second.join().unwrap();

    // 3. Concurrent full turn lifecycles across two repositories remain isolated and clean.
    let store_c1 = store.clone();
    let store_c2 = store.clone();
    let repo_a_path = repo_a.repo.clone();
    let repo_b_path = repo_b.repo.clone();
    let t_a = std::thread::spawn(move || {
        for round in 0..3 {
            let turn = format!("ra_{round}");
            store_c1
                .exclusive(|s| s.begin_turn("conc_a", &cwd_a, &turn))
                .unwrap();
            std::fs::write(repo_a_path.join("a.txt"), format!("original\na {round}\n")).unwrap();
            store_c1
                .exclusive(|s| s.finish_turn("conc_a", &cwd_a, &turn))
                .unwrap();
            let status = store_c1.exclusive(|s| s.status("conc_a", &cwd_a)).unwrap();
            assert_eq!(status.files.len(), 1);
            store_c1
                .exclusive(|s| s.undo("conc_a", &cwd_a, None))
                .unwrap();
        }
    });
    let t_b = std::thread::spawn(move || {
        for round in 0..3 {
            let turn = format!("rb_{round}");
            store_c2
                .exclusive(|s| s.begin_turn("conc_b", &cwd_b, &turn))
                .unwrap();
            std::fs::write(repo_b_path.join("new_b.txt"), format!("b {round}\n")).unwrap();
            store_c2
                .exclusive(|s| s.finish_turn("conc_b", &cwd_b, &turn))
                .unwrap();
            let status = store_c2.exclusive(|s| s.status("conc_b", &cwd_b)).unwrap();
            assert_eq!(status.files.len(), 1);
            store_c2
                .exclusive(|s| s.undo("conc_b", &cwd_b, None))
                .unwrap();
        }
    });
    t_a.join().unwrap();
    t_b.join().unwrap();

    assert_eq!(
        std::fs::read(repo_a.repo.join(".git/index")).unwrap(),
        index_a_before
    );
    assert_eq!(
        std::fs::read(repo_b.repo.join(".git/index")).unwrap(),
        index_b_before
    );
}

#[test]
fn recovers_safely_from_poisoned_checkpoint_lock_and_validates_state() {
    use std::sync::mpsc;
    use std::time::Duration;

    let f = Fixture::new();
    let real_index = std::fs::read(f.repo.join(".git/index")).unwrap();
    f.store.begin_turn("session", f.cwd(), "t1").unwrap();
    f.write("a.txt", "original\nturn 1\n");
    f.store.finish_turn("session", f.cwd(), "t1").unwrap();

    let canonical_repo = std::fs::canonicalize(&f.repo).unwrap();
    let private_index = private_index_path(&f.store.root, &canonical_repo);
    let private_lock = index_lock_path(&private_index);
    let review_tmp = f.store.session_dir("session").join("turn-review.json.tmp");
    let turn_tmp = f
        .store
        .session_dir("session")
        .join("turns")
        .join("partial.json.tmp");
    assert!(private_index.is_file());

    // Inject a panic while holding the repo lock with a second thread queued behind it,
    // leaving corrupt private index data and stale `.lock` / `.json.tmp` files.
    let (entered_tx, entered_rx) = mpsc::channel();
    let store_panic = f.store.clone();
    let cwd_panic = f.cwd().to_owned();
    let pi_panic = private_index.clone();
    let pl_panic = private_lock.clone();
    let rt_panic = review_tmp.clone();
    let tt_panic = turn_tmp.clone();
    let panicker = std::thread::spawn(move || {
        let _ = store_panic.exclusive_for(&cwd_panic, |_| -> Result<(), String> {
            entered_tx.send(()).unwrap();
            std::fs::write(&pi_panic, b"corrupt-on-crash").unwrap();
            std::fs::write(&pl_panic, b"stale-lock").unwrap();
            std::fs::write(&rt_panic, b"{partial-json").unwrap();
            std::fs::write(&tt_panic, b"{partial-turn").unwrap();
            std::thread::sleep(Duration::from_millis(40));
            panic!("injected checkpoint crash");
        });
    });

    entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let store_waiter = f.store.clone();
    let cwd_waiter = f.cwd().to_owned();
    let waiter = std::thread::spawn(move || {
        store_waiter
            .exclusive(|s| s.status("session", &cwd_waiter))
            .unwrap()
    });

    assert!(panicker.join().is_err());
    let status = waiter.join().unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "a.txt");
    assert_eq!(f.store.poison_recovery_count(f.cwd()), 1);
    assert!(!private_index.exists());
    assert!(!private_lock.exists());
    assert!(!review_tmp.exists());
    assert!(!turn_tmp.exists());

    // Subsequent turns rebuild the private index cleanly and complete/undo normally.
    f.store.keep("session", f.cwd(), None).unwrap();
    f.store.begin_turn("session", f.cwd(), "t2").unwrap();
    f.write("a.txt", "original\nturn 1\nturn 2\n");
    f.store.finish_turn("session", f.cwd(), "t2").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, "a.txt");
    assert!(status.files[0].undoable);
    f.store.undo("session", f.cwd(), None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "original\nturn 1\n"
    );
    assert_eq!(
        std::fs::read(f.repo.join(".git/index")).unwrap(),
        real_index
    );
}

#[test]
fn recovers_from_raw_mutex_poisoning_and_interrupted_begin_turn_state() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "t1").unwrap();
    f.write("a.txt", "original\nturn 1\n");
    f.store.finish_turn("session", f.cwd(), "t1").unwrap();

    // Simulate a crash right after begin_turn published an un-captured active turn.
    let dir = f.store.session_dir("session");
    let mut review = read_review(&dir).unwrap().unwrap();
    review.active = Some(RecordedTurn {
        id: "interrupted".into(),
        before: None,
        after: None,
        head: None,
        shared: false,
        owner: Some(TurnOwner::current()),
        error: None,
        dismissed: BTreeSet::new(),
        edited: BTreeSet::new(),
        skipped_paths: BTreeSet::new(),
        private: false,
    });
    write_review(&dir, &review).unwrap();

    // Poison both the outer repository table mutex and the inner repo lock state mutex.
    let repos = Arc::clone(&f.store.repos);
    let _ = std::thread::spawn(move || {
        let _guard = repos.lock().unwrap();
        panic!("poison repos mutex");
    })
    .join();

    let key = repo_lock_key_for_cwd(f.cwd());
    let repo_lock = f.store.repo_lock_for_key(key);
    let _ = std::thread::spawn(move || {
        let mut st = repo_lock.state.lock().unwrap_or_else(|e| e.into_inner());
        let interrupted_owner = Arc::new(std::thread::current().id());
        st.owner = Arc::downgrade(&interrupted_owner);
        panic!("poison repo state mutex");
    })
    .join();

    // Recovery settles the interrupted active turn without falling back to turn 1's card.
    let err = f.store.status("session", f.cwd()).unwrap_err();
    assert!(err.contains("Checkpoint interrupted"));
    assert_eq!(f.store.poison_recovery_count(f.cwd()), 1);
    assert!(!f.store.repos.is_poisoned());
    let lock = f.store.repo_lock_for_key(repo_lock_key_for_cwd(f.cwd()));
    assert!(!lock.state.is_poisoned());

    // Subsequent turns proceed cleanly.
    f.store.begin_turn("session", f.cwd(), "t2").unwrap();
    f.write("new_after_poison.txt", "recovered\n");
    f.store.finish_turn("session", f.cwd(), "t2").unwrap();
    let status = f.store.status("session", f.cwd()).unwrap();
    assert!(
        status
            .files
            .iter()
            .any(|file| file.relative == "new_after_poison.txt" && file.undoable)
    );
    f.store
        .undo("session", f.cwd(), Some("new_after_poison.txt"))
        .unwrap();
    assert!(!f.repo.join("new_after_poison.txt").exists());
    assert_eq!(f.store.poison_recovery_count(f.cwd()), 1);
}

#[test]
fn poisoned_bookkeeping_preserves_live_owner_and_retries_failed_cleanup() {
    let f = Fixture::new();
    f.store.begin_turn("session", f.cwd(), "one").unwrap();
    let guard = f.store.lock_cwd_best_effort(f.cwd(), None).unwrap();
    let lock = guard.lock.clone();
    let interrupted = lock.clone();
    assert!(std::thread::spawn(move || {
        let _state = interrupted.state.lock().unwrap();
        panic!("poison bookkeeping during a live turn");
    })
    .join()
    .is_err());

    let nested = lock.acquire().unwrap();
    assert!(Arc::ptr_eq(&guard.owner, &nested.owner));
    drop(nested);
    assert_eq!(f.store.poison_recovery_count(f.cwd()), 0);
    drop(guard);

    let index = private_index_path(&f.store.root, &std::fs::canonicalize(&f.repo).unwrap());
    let stale_lock = index_lock_path(&index);
    std::fs::create_dir(&stale_lock).unwrap();
    assert!(lock.acquire().is_err());
    assert!(index.exists());
    std::fs::remove_dir(&stale_lock).unwrap();
    drop(lock.acquire().unwrap());
    assert!(!index.exists());
    f.write("a.txt", "after recovery\n");
    f.store.finish_turn("session", f.cwd(), "one").unwrap();
    f.store.undo("session", f.cwd(), None).unwrap();
    assert_eq!(f.store.poison_recovery_count(f.cwd()), 1);
}

#[test]
fn exclusive_keeps_capture_and_turn_boundaries_atomic_for_same_repo() {
    use std::sync::mpsc;
    use std::time::Duration;

    let f = Fixture::new();
    let original_index = std::fs::read(f.repo.join(".git/index")).unwrap();
    f.store
        .begin_turn("session", f.cwd(), "interrupted")
        .unwrap();
    f.write("a.txt", "continued edit\n");

    for starting in [true, false] {
        let (start_tx, start_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let reader = f.store.clone();
        let cwd = f.cwd().to_owned();
        let waiter = std::thread::spawn(move || {
            start_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            ready_tx.send(()).unwrap();
            let result = reader.exclusive(|s| s.status("session", &cwd));
            done_tx.send(result).unwrap();
        });
        let escaped = f
            .store
            .exclusive(|s| {
                let paths = if starting {
                    vec!["a.txt".into()]
                } else {
                    vec![]
                };
                s.capture("session", f.cwd(), &paths)?;
                start_tx.send(()).unwrap();
                ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                // The first access must have retained the actual repository lock.
                let lock = s.repo_lock_for_key(repo_lock_key_for_cwd(f.cwd()));
                let owner = lock.state.lock().unwrap().owner.upgrade().unwrap();
                assert_eq!(*owner, std::thread::current().id());
                drop(owner);
                assert!(matches!(
                    done_rx.recv_timeout(Duration::from_millis(50)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ));
                if starting {
                    s.begin_turn("session", f.cwd(), "continued")?;
                } else {
                    s.finish_turn("session", f.cwd(), "continued")?;
                }
                Ok(s.clone())
            })
            .unwrap();
        let result = done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        waiter.join().unwrap();
        if starting {
            assert!(result.unwrap_err().contains("without a final"));
            f.write("new.txt", "after baseline\n");
        } else {
            assert_eq!(result.unwrap().files.len(), 2);
            let diff = escaped.file_diff("session", f.cwd(), "a.txt").unwrap();
            assert_eq!(diff.original, "original\n");
            assert_eq!(diff.current, "continued edit\n");
        }
    }
    f.store.undo("session", f.cwd(), None).unwrap();
    assert!(!f.repo.join("new.txt").exists());
    assert_eq!(
        std::fs::read(f.repo.join(".git/index")).unwrap(),
        original_index
    );
}

#[test]
fn private_snapshots_skip_secrets_and_growing_files_on_both_sides() {
    let f = Fixture::new();
    let objects = || run_git(&f.repo, &["count-objects", "-v"]).unwrap();
    let before = objects();
    f.write(".env", "secret");
    f.write("growing", "small");
    let large = f.repo.join("large");
    std::fs::File::create(&large)
        .unwrap()
        .set_len(1 << 30)
        .unwrap();
    f.store.begin_turn("s", f.cwd(), "one").unwrap();
    f.write(".env", "new secret");
    f.write("nested/.env.local", "local");
    f.write("id_ed25519", "private");
    f.write(".env.example", "public");
    f.write("large", "shrunk");
    std::fs::File::create(f.repo.join("growing"))
        .unwrap()
        .set_len(1 << 30)
        .unwrap();
    f.store.finish_turn("s", f.cwd(), "one").unwrap();
    let review = read_review(&f.store.session_dir("s")).unwrap().unwrap();
    let turn = completed_turn(&review).unwrap();
    let db = SnapshotDb::new(&f.store.root, &f.repo);
    for name in [
        ".env",
        "nested/.env.local",
        "id_ed25519",
        "large",
        "growing",
    ] {
        assert!(turn.skipped_paths.contains(name));
    }
    for oid in [&turn.before, &turn.after] {
        let tree = db
            .run(&["ls-tree", "-r", "--name-only", oid.as_deref().unwrap()])
            .unwrap();
        assert!(!String::from_utf8(tree)
            .unwrap()
            .lines()
            .any(|p| sensitive(Path::new(p)) || p == "large"));
    }
    let status = f.store.status("s", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].relative, ".env.example");
    f.store.undo("s", f.cwd(), None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join(".env")).unwrap(),
        "new secret"
    );
    assert_eq!(std::fs::read_to_string(large).unwrap(), "shrunk");
    assert_eq!(f.repo.join("growing").metadata().unwrap().len(), 1 << 30);
    assert_eq!(objects(), before);
    assert!(run_git(&f.repo, &["for-each-ref", "refs/monocode"])
        .unwrap()
        .is_empty());
}

#[test]
fn retention_evicts_only_older_private_turns() {
    let f = Fixture::new();
    for id in ["first", "second"] {
        f.store.begin_turn("s", f.cwd(), id).unwrap();
        f.write("a.txt", id);
        f.store.finish_turn("s", f.cwd(), id).unwrap();
    }
    let dir = f.store.session_dir("s");
    let review = read_review(&dir).unwrap().unwrap();
    f.store.retain_history("s", &review, 1).unwrap();
    assert!(!dir.join("turns/first.json").exists());
    assert!(dir.join("turns/second.json").exists());
    let refs = SnapshotDb::new(&f.store.root, &f.repo)
        .reference(&["for-each-ref", "refs/monocode/checkpoints/s/first"])
        .unwrap();
    assert!(refs.is_empty());
    assert_eq!(
        f.store.file_diff("s", f.cwd(), "a.txt").unwrap().original,
        "original\n"
    );
}

#[test]
fn reads_legacy_user_objects_after_private_store_initialization() {
    let f = Fixture::new();
    let oid = || {
        String::from_utf8(run_git(&f.repo, &["rev-parse", "HEAD"]).unwrap())
            .unwrap()
            .trim()
            .to_owned()
    };
    let before = oid();
    f.write("a.txt", "legacy\n");
    run_git(&f.repo, &["commit", "-am", "legacy"]).unwrap();
    let dir = f.store.session_dir("old");
    let cwd = std::fs::canonicalize(&f.repo).unwrap();
    write_json(&dir.join("turn-review.json"), &serde_json::json!({
        "cwd":cwd, "repo":cwd, "latest":{"id":"legacy","before":before,"after":oid(),"head":oid(),"shared":false}
    })).unwrap();
    f.store.begin_turn("new", f.cwd(), "start").unwrap();
    f.store.finish_turn("new", f.cwd(), "start").unwrap();
    let diff = f.store.file_diff("old", f.cwd(), "a.txt").unwrap();
    assert_eq!(diff.original, "original\n");
    assert_eq!(diff.current, "legacy\n");
}

#[test]
fn five_hundred_paths_use_one_hash_process() {
    let f = Fixture::new();
    f.store.begin_turn("s", f.cwd(), "many").unwrap();
    for i in 0..500 {
        f.write(&format!("file {i}"), "after\n");
    }
    f.store.finish_turn("s", f.cwd(), "many").unwrap();
    HASH_CALLS.with(|n| n.set(0));
    let status = f.store.status("s", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 500);
    assert!(status.files.iter().all(|f| f.undoable));
    assert_eq!(HASH_CALLS.with(|n| n.get()), 1);
}

#[test]
fn undo_failure_restores_modified_deleted_and_created_files() {
    let f = Fixture::new();
    f.store.begin_turn("s", f.cwd(), "one").unwrap();
    f.write("a.txt", "after");
    f.write("b", "created");
    std::fs::remove_file(f.repo.join("delete.txt")).unwrap();
    f.write("last", "last");
    f.store.finish_turn("s", f.cwd(), "one").unwrap();
    FAIL_UNDO_AT.with(|n| n.set(Some(3)));
    let result = f.store.undo("s", f.cwd(), None);
    FAIL_UNDO_AT.with(|n| n.set(None));
    assert!(result.unwrap_err().contains("Injected undo failure"));
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "after"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.join("b")).unwrap(),
        "created"
    );
    assert!(!f.repo.join("delete.txt").exists());
    assert_eq!(f.store.status("s", f.cwd()).unwrap().files.len(), 4);
    assert!(f.store.undo("s", f.cwd(), None).unwrap().files.is_empty());
}

#[cfg(unix)]
#[test]
fn quoted_newline_and_raw_byte_paths_round_trip_without_aliasing() {
    use std::os::unix::ffi::OsStrExt;
    let f = Fixture::new();
    let quoted = "\"quoted\nname\\";
    f.write(quoted, "before");
    // macOS filesystems can reject non-UTF-8 names. Exercise the raw codec
    // independently and the filesystem round trip wherever creation succeeds.
    let bytes = b"\xffraw";
    let raw = f.repo.join(std::ffi::OsStr::from_bytes(bytes));
    assert_ne!(path_key(bytes), path_key("�raw".as_bytes()));
    assert_ne!(path_key(bytes), path_key(path_key(bytes).as_bytes()));
    let supported = std::fs::write(&raw, "before").is_ok();
    f.store.begin_turn("s", f.cwd(), "one").unwrap();
    f.write(quoted, "after");
    if supported {
        std::fs::write(&raw, "after").unwrap();
    }
    f.store.finish_turn("s", f.cwd(), "one").unwrap();
    let status = f.store.status("s", f.cwd()).unwrap();
    assert_eq!(status.files.len(), 1 + usize::from(supported));
    assert!(status.files.iter().all(|f| f.undoable));
    f.store.undo("s", f.cwd(), None).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.join(quoted)).unwrap(),
        "before"
    );
    if supported {
        assert_eq!(std::fs::read_to_string(raw).unwrap(), "before");
    }
}

#[test]
fn grouped_session_review_reads_private_binary_and_deleted_blobs_in_order() {
    let f = Fixture::new();
    f.store.begin_turn("s", f.cwd(), "one").unwrap();
    f.write("binary", "\0raw");
    f.write("a.txt", "edited\n");
    std::fs::remove_file(f.repo.join("delete.txt")).unwrap();
    f.store.finish_turn("s", f.cwd(), "one").unwrap();
    let files = f
        .store
        .file_diffs("s", f.cwd(), &["delete.txt", "missing", "binary", "a.txt"])
        .unwrap();
    assert_eq!(files[0].as_ref().unwrap().original, "remove me\n");
    assert!(files[1].is_err());
    assert!(files[2].as_ref().unwrap().binary);
    assert_eq!(files[3].as_ref().unwrap().current, "edited\n");
}

#[test]
fn undo_failure_removes_only_newly_created_ancestors() {
    let f = Fixture::new();
    f.write("kept/nested/sub/file", "old");
    f.store.begin_turn("s", f.cwd(), "one").unwrap();
    std::fs::remove_dir_all(f.repo.join("kept/nested")).unwrap();
    f.store.finish_turn("s", f.cwd(), "one").unwrap();
    let review = read_review(&f.store.session_dir("s")).unwrap().unwrap();
    let turn = completed_turn(&review).unwrap();
    let db = SnapshotDb::new(&f.store.root, Path::new(&review.cwd));
    let edits = changes(&db, turn).unwrap();
    let error = restore_group(&db, turn, &edits, || {
        assert!(f.repo.join("kept/nested/sub/file").exists());
        Err("metadata unavailable".into())
    }).unwrap_err();
    assert_eq!(error, "metadata unavailable");
    assert!(f.repo.join("kept").is_dir());
    assert!(!f.repo.join("kept/nested").exists());
}

#[test]
fn undo_metadata_failure_rolls_back_all_installed_files() {
    let f = Fixture::new();
    f.store.begin_turn("s", f.cwd(), "one").unwrap();
    f.write("a.txt", "later");
    f.write("new", "keep me");
    f.store.finish_turn("s", f.cwd(), "one").unwrap();
    let review = read_review(&f.store.session_dir("s")).unwrap().unwrap();
    let turn = completed_turn(&review).unwrap();
    let db = SnapshotDb::new(&f.store.root, Path::new(&review.cwd));
    let edits = changes(&db, turn).unwrap();
    let error = restore_group(&db, turn, &edits, || {
        assert_eq!(
            std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
            "original\n"
        );
        assert!(!f.repo.join("new").exists());
        Err("metadata unavailable".into())
    })
    .unwrap_err();
    assert_eq!(error, "metadata unavailable");
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "later"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.join("new")).unwrap(),
        "keep me"
    );
    assert_eq!(f.store.status("s", f.cwd()).unwrap().files.len(), 2);
}

#[cfg(unix)]
#[test]
fn colon_checkout_reads_alternates_and_records_skip_metadata() {
    let f = Fixture::new();
    let path = f.dir.join("repo:copy");
    std::fs::rename(&f.repo, &path).unwrap();
    let cwd = path.to_str().unwrap();
    std::fs::write(path.join("private.pem"), "synthetic").unwrap();
    f.store.begin_turn("s", cwd, "one").unwrap();
    std::fs::write(path.join("a.txt"), "after\n").unwrap();
    f.store.finish_turn("s", cwd, "one").unwrap();
    let saved: serde_json::Value = serde_json::from_slice(
        &std::fs::read(f.store.session_dir("s").join("turns/one.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        saved["turn"]["skipped_paths"],
        serde_json::json!(["private.pem"])
    );
    assert_eq!(
        f.store.file_diff("s", cwd, "a.txt").unwrap().original,
        "original\n"
    );
}

#[test]
fn cancelled_checkpoint_does_not_publish_partial_results() {
    let f = Fixture::new();
    f.store.begin_turn("s", f.cwd(), "one").unwrap();
    f.write("a.txt", "keep this");
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let result =
        crate::process::with_git_cancel(cancel, || f.store.finish_turn("s", f.cwd(), "one"));
    assert!(result.unwrap_err().contains("cancelled"));
    assert!(f.store.status("s", f.cwd()).is_err());
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "keep this"
    );
}
