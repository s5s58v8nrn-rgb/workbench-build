use super::*;

#[test]
fn desktop_operator_access_restores_only_from_submitted_user_messages() {
    for (block, enabled) in [
        (
            json!({"role":"user", "text":"Start a session", "monocode":true}),
            true,
        ),
        (json!({"role":"user", "text":"/mono Start a session"}), true),
        (
            json!({"role":"user", "text":"/monocode Start a session"}),
            true,
        ),
        (
            json!({"role":"user", "text":"Start a session", "monocode":true, "draft":true}),
            false,
        ),
        (
            json!({"role":"user", "text":"Start a session", "monocode":true, "internal":true}),
            false,
        ),
        (
            json!({"role":"assistant", "text":"/mono Start a session", "monocode":true}),
            false,
        ),
        (json!({"role":"user", "text":"Start a session"}), false),
    ] {
        let store = Store::open_monocode(Path::new(":memory:")).unwrap();
        let (id, _) = saved(&store, json!([block]));
        assert_eq!(
            store.agent_settings(id).unwrap().unwrap().operator_enabled,
            enabled
        );
    }
}

#[test]
fn streaming_owner_uses_current_columns_for_every_provider_without_decoding_history() {
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    for kind in crate::provider::Kind::ALL {
        let provider = kind.id();
        let id = store.create(provider, "/synthetic").unwrap().id;
        let default = crate::accounts::DEFAULT;
        assert!(store.context_owner_matches(id, provider, default).unwrap());
        assert!(
            !store
                .context_owner_matches(id, "other-provider", default)
                .unwrap()
        );
        store
            .shared_patch(
                id,
                &[
                    ("provider_account_id", json!("switched")),
                    ("blocks_json", json!("invalid history")),
                ],
            )
            .unwrap();
        assert!(!store.context_owner_matches(id, provider, default).unwrap());
        assert!(
            store
                .context_owner_matches(id, provider, "switched")
                .unwrap()
        );
        assert!(
            store.load(id).is_err(),
            "the owner check must not repair or replace history"
        );
        store
            .shared_patch(
                id,
                &[
                    ("blocks_json", json!("[]")),
                    ("sidebar_hidden", json!(true)),
                ],
            )
            .unwrap();
        assert!(
            !store
                .context_owner_matches(id, provider, "switched")
                .unwrap()
        );
        store
            .shared_patch(
                id,
                &[
                    ("sidebar_hidden", json!(false)),
                    ("inbox_ask", json!("pending")),
                ],
            )
            .unwrap();
        assert!(
            !store
                .context_owner_matches(id, provider, "switched")
                .unwrap()
        );
    }
}

#[test]
fn blob_history_encodes_only_the_borrowed_block_slice() {
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let id = store.create("pi", "/synthetic").unwrap().id;
    let blocks = [
        json!({"id":"outside","role":"user","text":"omit"}),
        json!({"id":"u","role":"user","text":"继续"}),
        json!({"id":"a","role":"assistant","text":"ok","extra":{"n":1}}),
    ];
    for slice in [&blocks[1..], &blocks[..0]] {
        let encoded = encode(slice).unwrap();
        store.shared_store_blocks(id, slice).unwrap();
        assert_eq!(store.shared_blocks(id).unwrap().as_slice(), slice);
        assert_eq!(parse::<Vec<Value>>(&encoded).unwrap().as_slice(), slice);
    }
}

#[test]
fn queued_receipt_and_history_have_one_atomic_update_even_on_retry() {
    let mut store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let id = store.create("pi", "/synthetic").unwrap().id;
    let queue = json!([{"id":"q1","text":"/mcp"},{"id":"q2","text":"下一条","future":true}]);
    store
        .shared_patch(
            id,
            &[("queued_messages_json", Value::String(queue.to_string()))],
        )
        .unwrap();
    let mut t = store.load(id).unwrap();
    t.begin("user");
    t.append("/mcp");
    store.conn.execute_batch("CREATE TEMP TABLE updates(n INTEGER); CREATE TEMP TRIGGER count_writes AFTER UPDATE ON sessions BEGIN INSERT INTO updates VALUES(1); END;
        CREATE TEMP TRIGGER reject_write BEFORE UPDATE OF updated_at ON sessions BEGIN SELECT RAISE(ABORT,'simulate failure'); END;").unwrap();
    assert!(
        store
            .write_rows_with_message(id, 0, &t.rows, Some("q1"))
            .is_err()
    );
    assert!(store.shared_blocks(id).unwrap().is_empty());
    assert_eq!(store.follow_ups(id).unwrap().messages.len(), 2);
    store
        .conn
        .execute_batch("DROP TRIGGER reject_write")
        .unwrap();
    store
        .write_rows_with_message(id, 0, &t.rows, Some("q1"))
        .unwrap();
    assert_eq!(
        store
            .conn
            .query_row("SELECT count(*) FROM updates", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(store.load(id).unwrap().rows, t.rows);
    assert!(store.shared_delivered(id, "q1").unwrap());
    let remaining = store.follow_ups(id).unwrap();
    assert_eq!(remaining.messages.len(), 1);
    assert_eq!(remaining.messages[0].text, "下一条");
}

#[test]
fn saved_turn_metrics_reload_with_the_same_revision() {
    // Without exact float parsing these reload one ULP away, and the next
    // save reports the conversation as changed in another window.
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let id = store.create("codex", "/project").unwrap().id;
    let blocks = [95.12525746447635, 99.55200675204587, 98.15813953488373]
        .map(|percent| {
            json!({"id":percent.to_string(),"role":"assistant","text":"Done",
            "turnMetrics":{"cacheHitPercent":percent}})
        })
        .to_vec();
    store.shared_store_blocks(id, &blocks).unwrap();
    assert!(HistoryRevision::of(&blocks).matches(&store.shared_blocks(id).unwrap()));
}

#[test]
fn streamed_indexed_mono_load_preserves_projection_and_revision_guards() {
    let mut store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let legacy = include_str!("../../../../../src-tauri/src/mono_transcript.rs");
    let schema = legacy
        .split("CREATE TABLE IF NOT EXISTS mono_transcripts (")
        .nth(1)
        .unwrap()
        .split("\",")
        .next()
        .unwrap();
    store
        .conn
        .execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS mono_transcripts ({schema}"
        ))
        .unwrap();
    let blocks = (0..1_000)
        .map(|i| {
            json!({
                "id":format!("block-{i}"), "role":if i % 2 == 0 { "user" } else { "assistant" },
                "text":format!("Saved message {i}: 🙂 café 漢字"),
                "future":{"preserved":true,"ordinal":i},
            })
        })
        .collect::<Vec<_>>();
    for blocks in [Vec::new(), blocks] {
        let id = store.create("codex", "/project").unwrap().id;
        let original = store.persisted_session_id(id).unwrap();
        store
            .conn
            .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original])
            .unwrap();
        store.shared_store_blocks(id, &blocks).unwrap();
        let mut loaded = store.load(id).unwrap();
        assert_eq!(loaded.rows, blocks::project(&blocks).unwrap());
        assert_eq!(
            store.shared.as_ref().unwrap().snapshots.borrow()[&id],
            HistoryRevision::of(&blocks)
        );
        let from = loaded.begin("user");
        loaded.append("Continue the same conversation");
        store.write_rows(id, from, &loaded.rows[from..]).unwrap();
        assert_eq!(&store.shared_blocks(id).unwrap()[..blocks.len()], &blocks);
        store.conn.execute("UPDATE mono_blocks SET block_json=json_set(block_json,'$.future.external',true) WHERE session_id=?1 AND seq=1", [&original]).unwrap();
        let error = store
            .write_rows(id, from, &loaded.rows[from..])
            .unwrap_err();
        assert!(error.contains("changed in another window"), "{error}");
    }
}

fn indexed_mono(store: &mut Store, turns: usize) -> (i64, String, Vec<Value>) {
    let legacy = include_str!("../../../../../src-tauri/src/mono_transcript.rs");
    let schema = legacy
        .split("CREATE TABLE IF NOT EXISTS mono_transcripts (")
        .nth(1)
        .unwrap()
        .split("\",")
        .next()
        .unwrap();
    store
        .conn
        .execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS mono_transcripts ({schema}"
        ))
        .unwrap();
    let blocks = (0..turns)
        .flat_map(|turn| {
            [
                json!({"id":format!("prompt-{turn}"),"role":"user","text":format!("Question {turn}"),
                       "sentAt":turn,"startedAt":turn,"durationMs":5,
                       "turnModel":{"harness":"codex","id":"codex:model","name":"Model"}}),
                json!({"id":format!("answer-{turn}"),"role":"assistant","text":format!("Answer {turn}")}),
            ]
        })
        .collect::<Vec<_>>();
    let id = store.create("codex", "/project").unwrap().id;
    let original = store.persisted_session_id(id).unwrap();
    store
        .conn
        .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original])
        .unwrap();
    store.shared_store_blocks(id, &blocks).unwrap();
    // As a newly opened store would: no window or revision chosen yet.
    store.shared.as_ref().unwrap().windows.borrow_mut().clear();
    store
        .shared
        .as_ref()
        .unwrap()
        .snapshots
        .borrow_mut()
        .clear();
    (id, original, blocks)
}

#[test]
fn blockwise_search_keeps_absolute_rows_across_old_pages_and_chunked_text() {
    use std::sync::{Arc, atomic::AtomicBool};
    for indexed in [false, true] {
        let mut store = Store::open_monocode(Path::new(":memory:")).unwrap();
        let (id, _, mut blocks) = indexed_mono(&mut store, 40);
        if indexed {
            // Seed the whole fixture before choosing the ten-turn read window.
            store
                .shared
                .as_ref()
                .unwrap()
                .windows
                .borrow_mut()
                .insert(id, 0);
        } else {
            store
                .conn
                .execute_batch("DELETE FROM mono_transcripts")
                .unwrap();
        }
        blocks[1]["text"] = json!(format!("{}很早的命中", "🙂".repeat(3000)));
        blocks[2]["attachments"] = json!([{"name":"测试"}]);
        blocks[79]["text"] = json!("末段命中");
        store.shared_store_blocks(id, &blocks).unwrap();
        store.shared.as_ref().unwrap().windows.borrow_mut().clear();
        let full = blocks::project(&blocks).unwrap();
        if indexed {
            assert!(store.load(id).unwrap().rows.len() < full.len());
        }
        let last = full.iter().position(|r| r.text == "末段命中").unwrap();
        assert!(last > 79);
        let (hits, truncated) = store
            .search_sessions("命中", Arc::new(AtomicBool::new(false)))
            .unwrap();
        assert!(!truncated);
        let positions: Vec<_> = hits
            .into_iter()
            .filter_map(|hit| match hit.target {
                crate::search::Target::Message { session, row } if session == id => Some(row),
                _ => None,
            })
            .collect();
        assert_eq!(positions, [1, last]);
        assert!(
            store
                .search_sessions("命中", Arc::new(AtomicBool::new(true)))
                .unwrap()
                .0
                .is_empty()
        );
        if indexed {
            let mut visited = 0;
            store
                .visit_indexed_blocks(
                    &store.persisted_session_id(id).unwrap(),
                    0,
                    i64::MAX,
                    |_| {
                        visited += 1;
                        Ok(false)
                    },
                )
                .unwrap();
            assert_eq!(visited, 1);
        }
    }
}

#[test]
fn desktop_habit_reports_are_dated_by_their_run() {
    let rows = blocks::project(&[
        json!({"id":"habit","role":"assistant","text":"Report","monoHabit":{"at":1792224228054u64,"id":"h"}}),
        json!({"id":"sent","role":"assistant","text":"Reply","sentAt":5,"monoHabit":{"at":9}}),
    ])
    .unwrap();
    assert_eq!(rows[0].sent_at, Some(1792224228054));
    assert_eq!(rows[1].sent_at, Some(5), "an explicit send time wins");
}

#[test]
fn a_long_indexed_mono_opens_on_its_newest_turns_and_pages_older_ones() {
    let mut store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, _, blocks) = indexed_mono(&mut store, 25);

    let window = store.load(id).unwrap();
    assert_eq!(window.rows, blocks::project(&blocks[30..]).unwrap());
    assert_eq!(window.rows[0].text, "Question 15");
    let turns = store.agent_settings(id).unwrap().unwrap().turns;
    assert!(turns.contains_key(&1), "receipts count from the window");
    assert_eq!(turns[&1].started_at, Some(15));

    let before = store.history_before(id).unwrap().unwrap();
    let page = store.load_before(id, before, false).unwrap();
    assert_eq!(page.rows, blocks::project(&blocks[10..30]).unwrap());
    assert_eq!(page.turns[&1].started_at, Some(5));
    let last = store.load_before(id, page.before.unwrap(), false).unwrap();
    assert_eq!(last.rows, blocks::project(&blocks[..10]).unwrap());
    assert_eq!(last.before, None);
    let all = store.load_before(id, before, true).unwrap();
    assert_eq!(all.rows, blocks::project(&blocks[..30]).unwrap());
    assert_eq!(all.before, None);

    // The window stays put once rows are numbered from it.
    let mut grown = Transcript {
        rows: window.rows.clone(),
    };
    let from = grown.begin("user");
    grown.append("Continue");
    store.write_rows(id, from, &grown.rows[from..]).unwrap();
    assert_eq!(store.load(id).unwrap().rows, grown.rows);
    assert_eq!(store.history_before(id).unwrap(), Some(before));
}

#[test]
fn window_saves_never_rewrite_or_drop_turns_before_it() {
    let mut store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, original, blocks) = indexed_mono(&mut store, 25);
    let older = |store: &Store| {
        let mut query = store
            .conn
            .prepare("SELECT seq,block_json FROM mono_blocks WHERE session_id=?1 AND block_id GLOB '*-[0-9]' ORDER BY seq")
            .unwrap();
        query
            .query_map([&original], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let before = older(&store);
    assert_eq!(before.len(), 20, "turns 0-9 sit before the window");

    // Rewriting the window's first message re-sequences the window only.
    let mut window = store.load(id).unwrap();
    window.rows[0].text = "Edited question".into();
    store.write_rows(id, 0, &window.rows[..1]).unwrap();
    let mut inserted = store.shared_blocks(id).unwrap();
    inserted.insert(
        1,
        json!({"id":"inserted","role":"assistant","text":"Inserted"}),
    );
    store.shared_store_blocks(id, &inserted).unwrap();

    assert_eq!(older(&store), before);
    assert_eq!(store.shared_all_blocks(id).unwrap()[..30], blocks[..30]);
    assert_eq!(store.shared_blocks(id).unwrap(), inserted);
    assert_eq!(
        store.shared_blocks(id).unwrap()[0]["text"],
        "Edited question"
    );
    let turns: i64 = store
        .conn
        .query_row(
            "SELECT count(*) FROM mono_turns WHERE session_id=?1",
            [&original],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(turns, 25);
    // A store opened after the insertion still sees all 25 turns in order.
    store.shared.as_ref().unwrap().windows.borrow_mut().clear();
    let page = store
        .load_before(id, store.history_before(id).unwrap().unwrap(), true)
        .unwrap();
    assert_eq!(page.rows, blocks::project(&blocks[..30]).unwrap());
}

#[test]
fn repeated_sidebar_reads_reuse_registered_ids_and_reflect_external_changes() {
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let id = store.create("pi", "/synthetic").unwrap().id;
    let ids = &store.shared.as_ref().unwrap().ids;
    let original = ids.borrow()[&id].as_ptr();
    for title in ["第一轮", "已重开"] {
        store.shared_patch(id, &[("title", json!(title))]).unwrap();
        let sessions = store.shared_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, title);
        assert_eq!(ids.borrow()[&id].as_ptr(), original);
    }
    store
        .shared_patch(id, &[("sidebar_hidden", json!(true))])
        .unwrap();
    assert!(store.shared_sessions().unwrap().is_empty());
}

#[test]
fn desktop_sidebar_recovers_only_hidden_launches_of_listed_callers_without_history_reads() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("monocode.db");
    let store = Store::open_monocode(&path).unwrap();
    store.conn.execute_batch("CREATE TABLE orchestration_workers(session_id TEXT PRIMARY KEY, lead_id TEXT NOT NULL)").unwrap();
    for (id, cwd, hidden, user) in [
        ("listed-caller", "/project", false, true),
        ("app-listed-caller-review-task", "/project", true, true),
        ("app-listed-caller-other-project", "/other", true, true),
        ("mono-conversation", "/project", true, true),
        ("app-mono-conversation-task", "/project", true, true),
        ("blank-caller", "/project", false, false),
        ("app-blank-caller-task", "/project", true, true),
        ("worker", "/project", false, true),
        ("app-worker-task", "/project", true, true),
        ("inbox", "/project", false, true),
    ] {
        store.conn.execute("INSERT INTO sessions(id,cwd,harness,model,runtime_mode,title,blocks_json,created_at,updated_at,has_user_message,sidebar_hidden) VALUES(?1,?2,'codex','codex:model','supervised',?1,'not JSON',1,2,?3,?4)", params![id,cwd,user,hidden]).unwrap();
    }
    store
        .conn
        .execute(
            "INSERT INTO orchestration_workers VALUES('worker','listed-caller')",
            [],
        )
        .unwrap();
    store
        .conn
        .execute("UPDATE sessions SET inbox_ask='ask' WHERE id='inbox'", [])
        .unwrap();
    let schema_version: i64 = store
        .conn
        .query_row("PRAGMA schema_version", [], |r| r.get(0))
        .unwrap();
    drop(store);
    let original = std::fs::read(&path).unwrap();
    let store = Store::read_monocode(&path).unwrap();
    let sessions = store.sessions().unwrap();
    let ids: HashSet<_> = sessions
        .iter()
        .map(|s| store.persisted_session_id(s.id).unwrap())
        .collect();
    assert_eq!(
        ids,
        HashSet::from([
            "listed-caller".into(),
            "app-listed-caller-review-task".into(),
            "blank-caller".into()
        ])
    );
    let metadata = store.session_sidebar_metadata(&["/project".into()]);
    let child = store
        .resolve_existing_session_id("app-listed-caller-review-task")
        .unwrap();
    let parent = store.resolve_existing_session_id("listed-caller").unwrap();
    assert!(metadata.sidebar_hidden.contains(&child));
    assert_eq!(metadata.started_by[&child], parent);
    assert_eq!(
        store
            .conn
            .query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        schema_version
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(!path.with_file_name("monocode.db.gpui.json").exists());
    // Streaming usage of a hidden launch settles by its columns and the caller
    // rule above. Every history here is undecodable, so no flush may read one.
    let default = crate::accounts::DEFAULT;
    assert!(
        store
            .context_owner_matches(child, "codex", default)
            .unwrap()
    );
    assert!(
        store
            .context_owner_matches(parent, "codex", default)
            .unwrap()
    );
    assert!(!store.context_owner_matches(child, "pi", default).unwrap());
    assert!(
        !store
            .context_owner_matches(child, "codex", "other")
            .unwrap()
    );
    for unlisted in [
        "app-listed-caller-other-project",
        "app-mono-conversation-task",
        "app-worker-task",
        "worker",
        "inbox",
    ] {
        let id = store.resolve_existing_session_id(unlisted).unwrap();
        assert!(
            !store.context_owner_matches(id, "codex", default).unwrap(),
            "{unlisted}"
        );
    }
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(!path.with_file_name("monocode.db.gpui.json").exists());
}

#[test]
fn desktop_workspace_snapshot_restores_existing_ids_and_keeps_native_override() {
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let session = store.create("codex", "/project").unwrap();
    let original = store.persisted_session_id(session.id).unwrap();
    let source = json!({"projectCwd":"/project","activeTabId":"saved-tab","tabs":[
        {"id":"saved-tab","focusedId":original,"layout":{"type":"leaf","id":original}},
        {"id":"stale-tab","layout":{"type":"leaf","id":"999999"}}
    ]});
    store
        .conn
        .execute(
            "INSERT INTO workspace_snapshot VALUES(1,?1,1)",
            [source.to_string()],
        )
        .unwrap();
    assert_eq!(
        store.resolve_existing_session_id(&original),
        Some(session.id)
    );
    assert_eq!(store.resolve_existing_session_id("999999"), None);
    let workspace: Value = parse(&store.ui_state().unwrap().unwrap()).unwrap();
    assert_eq!(workspace["tabs"], json!([session.id]));
    assert_eq!(workspace["active"], session.id);
    assert_eq!(workspace["desktop_workspace_snapshot"], source);
    store
        .save_ui_state(r#"{"project":"/native","tabs":[]}"#)
        .unwrap();
    let workspace: Value = parse(&store.ui_state().unwrap().unwrap()).unwrap();
    assert_eq!(workspace["project"], "/native");
    assert_eq!(workspace["tabs"], json!([]));
    assert_eq!(workspace["desktop_workspace_snapshot"], source);
}

#[test]
fn search_connections_share_the_same_read_only_preference_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_monocode(&directory.path().join("monocode.db")).unwrap();
    let reader = store.search_reader().unwrap().unwrap();
    assert!(std::ptr::eq(
        store.desktop_preferences().unwrap(),
        reader.desktop_preferences().unwrap()
    ));
    assert!(reader.create("codex", "/project").is_err());
}

#[test]
fn original_desktop_schema_opens_without_schema_or_history_migration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let source = include_str!("../../../../../src-tauri/src/session_store.rs");
    let schema = source
        .split("const MIGRATION_V1: &str = r#\"")
        .nth(1)
        .unwrap()
        .split("\"#;")
        .next()
        .unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(schema).unwrap();
    conn.execute("INSERT INTO sessions VALUES('old-string-id','/project','codex','codex:old','{}','supervised','Old title','thread','[{\"id\":\"u\",\"role\":\"user\",\"text\":\"Old history\"}]',1,2)",[]).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA schema_version", [], |r| r.get(0))
        .unwrap();
    let original = std::fs::read(&path).unwrap();
    let store = Store::open_monocode(&path).unwrap();
    let session = store.sessions().unwrap().pop().unwrap();
    assert_eq!(
        store.persisted_session_id(session.id).unwrap(),
        "old-string-id"
    );
    assert_eq!(store.load(session.id).unwrap().rows[0].text, "Old history");
    assert_eq!(
        conn.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        version
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(!path.with_file_name("monocode.db.gpui.json").exists());
}

#[test]
fn indexed_mono_history_stays_in_its_desktop_tables_with_block_ids_intact() {
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, source) = saved(&store, json!([]));
    let legacy = include_str!("../../../../../src-tauri/src/mono_transcript.rs");
    let schema = legacy
        .split("CREATE TABLE IF NOT EXISTS mono_transcripts (")
        .nth(1)
        .unwrap()
        .split("\",")
        .next()
        .unwrap();
    store
        .conn
        .execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS mono_transcripts ({schema}"
        ))
        .unwrap();
    store
        .conn
        .execute("INSERT INTO mono_transcripts VALUES(?1)", [&source])
        .unwrap();
    let blocks = vec![
        json!({"id":"mono-prompt","role":"user","text":"Mono history","future":"keep"}),
        json!({"id":"mono-answer","role":"assistant","text":"Original answer"}),
        json!({"id":"mono-draft","role":"user","text":"Draft","draft":true}),
    ];
    let tx = store.conn.unchecked_transaction().unwrap();
    store.shared_store_blocks(id, &blocks).unwrap();
    tx.commit().unwrap();
    let first_raw: String = store
        .conn
        .query_row(
            "SELECT block_json FROM mono_blocks WHERE block_id='mono-prompt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let t = store.load(id).unwrap();
    assert_eq!(t.rows[0].text, "Mono history");
    let mut state = store.follow_ups(id).unwrap();
    state.draft = None;
    state.revision += 1;
    store.save_follow_ups(id, &state).unwrap();
    let mut t = store.load(id).unwrap();
    let from = t.begin("user");
    t.append("Continue");
    let mut store = store;
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT blocks_json FROM sessions WHERE id=?1",
                [&source],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "[]"
    );
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT block_json FROM mono_blocks WHERE block_id='mono-prompt'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        first_raw
    );
    assert_eq!(store.shared_blocks(id).unwrap()[0], blocks[0]);
    assert_eq!(
        store.shared_blocks(id).unwrap().last().unwrap()["text"],
        "Continue"
    );
}

#[test]
fn desktop_open_uses_existing_records_and_does_not_rewrite_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open_monocode(&path).unwrap();
    let row = store.create("codex", "/project").unwrap();
    let id = store.persisted_session_id(row.id).unwrap();
    assert!(id.parse::<i64>().is_err());
    assert_eq!(store.sessions().unwrap().len(), 1);
    drop(store);
    let original = std::fs::read(&path).unwrap();
    let store = Store::open_monocode(&path).unwrap();
    assert_eq!(store.sessions().unwrap()[0].id, row.id);
    assert_eq!(store.persisted_session_id(row.id).unwrap(), id);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(!has_table(&store.conn, "native_sessions").unwrap());
}

fn saved(store: &Store, blocks: Value) -> (i64, String) {
    let original = "existing-session-uuid";
    store.conn.execute("INSERT INTO sessions(id,cwd,harness,model,model_settings,runtime_mode,title,provider_session_id,
        blocks_json,created_at,updated_at,has_user_message,provider_account_id)
        VALUES(?1,'/project','codex','codex:model-one','{\"reasoningEffort\":\"high\",\"futureSetting\":\"keep\"}',
        'auto-accept-edits','Original title','provider-thread',?2,100,200,1,'account-original')",
        params![original,blocks.to_string()]).unwrap();
    let session = store
        .sessions()
        .unwrap()
        .into_iter()
        .find(|s| store.persisted_session_id(s.id).unwrap() == original)
        .unwrap();
    (session.id, original.into())
}

#[test]
fn desktop_model_and_effort_decode_and_round_trip_without_rewriting_the_title() {
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, source) = saved(&store, json!([]));
    store.conn.execute(
        "UPDATE sessions SET model='codex:gpt-6.1-sol',model_settings=?2,title='codex · Fix sidebar' WHERE id=?1",
        params![source, r#"{"reasoningEffort":"xhigh","serviceTier":"default"}"#],
    ).unwrap();
    let mut settings = store.agent_settings(id).unwrap().unwrap();
    assert_eq!(settings.model.as_deref(), Some("gpt-6.1-sol"));
    assert_eq!(settings.effort.as_deref(), Some("xhigh"));
    settings.effort = Some("high".into());
    store.save_agent_settings(id, &settings).unwrap();
    let saved = store.agent_settings(id).unwrap().unwrap();
    assert_eq!(saved.model, settings.model);
    assert_eq!(saved.effort, settings.effort);
    let (model, title, controls): (String, String, String) = store
        .conn
        .query_row(
            "SELECT model,title,model_settings FROM sessions WHERE id=?1",
            [&source],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(model, "codex:gpt-6.1-sol");
    assert_eq!(title, "codex · Fix sidebar");
    let controls: Value = parse(&controls).unwrap();
    assert_eq!(controls["reasoningEffort"], "high");
    assert_eq!(controls["serviceTier"], "default");
}

#[test]
fn cleared_controls_stay_cleared_and_unknown_ones_go_with_their_model() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, json!([{"id":"u","role":"user","text":"Hi"}]));
    let set = |store: &Store, harness: &str, model: &str, controls: Value| {
        store
            .conn
            .execute(
                "UPDATE sessions SET harness=?2,model=?3,model_settings=?4 WHERE id=?1",
                params![source, harness, model, controls.to_string()],
            )
            .unwrap();
    };
    // What a restart makes of it, and the desktop's own column.
    let reopened = || -> (Settings, Value) {
        let store = Store::open_monocode(&path).unwrap();
        let raw: String = store
            .conn
            .query_row(
                "SELECT model_settings FROM sessions WHERE id=?1",
                [&source],
                |r| r.get(0),
            )
            .unwrap();
        (
            store.agent_settings(id).unwrap().unwrap(),
            parse(&raw).unwrap(),
        )
    };
    set(
        &store,
        "codex",
        "codex:gpt-6-sol",
        json!({"reasoningEffort":"high","serviceTier":"priority","thinking":"true","future":"kept"}),
    );
    let mut settings = store.agent_settings(id).unwrap().unwrap();
    assert_eq!(settings.service_tier.as_deref(), Some("priority"));
    // "Standard" in the composer's menu.
    settings.service_tier = None;
    settings.model_settings.remove("serviceTier");
    settings.revision += 1;
    store.configure_agent(id, "codex", &settings).unwrap();
    let (saved, raw) = reopened();
    assert_eq!(saved.service_tier, None);
    let request = crate::remote::protocol::wire_model_settings("codex", &saved);
    assert!(!request.contains_key("serviceTier"), "{request:?}");
    // Untouched ones, and one that only the desktop knows, are still there.
    assert_eq!(saved.thinking, Some(true));
    assert_eq!(
        raw,
        json!({"reasoningEffort":"high","thinking":"true","future":"kept","fast":"false"})
    );
    settings.thinking = None;
    settings.model_settings.remove("thinking");
    settings.revision += 1;
    store.configure_agent(id, "codex", &settings).unwrap();
    assert_eq!(reopened().0.thinking, None);

    // Another model: the composer starts over with an effort of its own.
    let mut picked = settings.clone();
    picked.model = Some("gpt-6-luna".into());
    picked.effort = Some("low".into());
    picked.model_settings.clear();
    picked.revision += 1;
    store.configure_agent(id, "codex", &picked).unwrap();
    let (saved, raw) = reopened();
    assert_eq!(saved.model.as_deref(), Some("gpt-6-luna"));
    assert_eq!(raw, json!({"reasoningEffort":"low","fast":"false"}));

    // A long context belongs to the model it was chosen for.
    set(
        &store,
        "claude",
        "claude:opus",
        json!({"effort":"high","context":"1m"}),
    );
    let mut settings = store.agent_settings(id).unwrap().unwrap();
    settings.model_settings.clear();
    settings.revision = picked.revision + 1;
    store.configure_agent(id, "claude", &settings).unwrap();
    assert!(!reopened().0.model_settings.contains_key("context"));

    // So does everything when the provider changes, even before a save.
    set(
        &store,
        "codex",
        "codex:gpt-6-sol",
        json!({"reasoningEffort":"high","serviceTier":"priority","future":"codex"}),
    );
    store.change_provider(id, "codex").unwrap();
    assert_eq!(reopened().1["serviceTier"], "priority");
    store.change_provider(id, "claude").unwrap();
    let (saved, raw) = reopened();
    assert_eq!(saved.service_tier, None);
    assert_eq!(raw, json!({}));
}

#[test]
fn writes_are_visible_in_desktop_tables_and_preserve_rich_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let original = json!([
        {"id":"prompt","role":"user","text":"Original 🙂","startedAt":100,
            "attachments":[{"id":"a","path":"/image.png","mimeType":"image/png","kind":"image","size":50}],
            "turnModel":{"harness":"codex","id":"codex:model-one","name":"Model"},
            "futureMetadata":{"keep":[1,2,3]}},
        {"id":"hidden","role":"user","text":"Internal","internal":true,"unknown":"preserve"},
        {"id":"image","role":"image","text":"","image":{"path":"/generated.png","future":"keep"}},
        {"id":"tool","role":"tool","text":"Read file","tool":{"callId":"call","kind":"read","title":"Read file",
            "status":"completed","detail":"🙂".repeat(30000),"preview":{"path":"/source.rs"},"futureToolField":[1,2]}},
        {"id":"reply","role":"assistant","text":"Original reply","artifactCards":[{"id":"document","future":true}]}
    ]);
    let (id, source) = saved(&store, original.clone());
    let mut t = store.load(id).unwrap();
    let from = t.rows.len();
    t.begin("user");
    t.append("New turn");
    t.begin("assistant");
    t.append("New reply");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    let raw: String = store
        .conn
        .query_row(
            "SELECT blocks_json FROM sessions WHERE id=?1",
            [&source],
            |r| r.get(0),
        )
        .unwrap();
    let blocks: Vec<Value> = parse(&raw).unwrap();
    assert_eq!(&blocks[..5], original.as_array().unwrap());
    assert_eq!(blocks[5]["role"], "user");
    assert_eq!(blocks[6]["text"], "New reply");
    t.append(" continued");
    store
        .write_rows(id, t.rows.len() - 1, &t.rows[t.rows.len() - 1..])
        .unwrap();
    let blocks = store.shared_blocks(id).unwrap();
    assert_eq!(blocks[6]["text"], "New reply continued");
    assert_eq!(&blocks[..5], original.as_array().unwrap());
    store.title(id, "Renamed").unwrap();
    store.set_pinned(&[id], true).unwrap();
    store.set_archived(id, true).unwrap();
    let mut settings = store.agent_settings(id).unwrap().unwrap();
    assert_eq!(settings.account.id, "account-original");
    assert_eq!(settings.model.as_deref(), Some("model-one"));
    settings.effort = Some("low".into());
    store.save_agent_settings(id, &settings).unwrap();
    let (title,pinned,archived,controls,provider,model):(String,bool,bool,String,String,String)=store.conn.query_row(
        "SELECT title,pinned,archived,model_settings,provider_session_id,model FROM sessions WHERE id=?1",[&source],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).unwrap();
    assert_eq!(title, "Renamed");
    assert!(pinned && archived);
    assert_eq!(provider, "provider-thread");
    assert_eq!(model, "codex:model-one");
    let controls: Value = parse(&controls).unwrap();
    assert_eq!(controls["futureSetting"], "keep");
    assert_eq!(controls["reasoningEffort"], "low");
    drop(store);
    let store = Store::open_monocode(&path).unwrap();
    assert_eq!(store.persisted_session_id(id).unwrap(), source);
    assert_eq!(
        store
            .load(id)
            .unwrap()
            .rows
            .iter()
            .filter(|r| r.first && r.role == "user")
            .count(),
        2
    );
}

#[test]
fn concurrent_desktop_changes_are_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, json!([{"id":"u","role":"user","text":"Original"}]));
    let t = store.load(id).unwrap();
    let other = Connection::open(&path).unwrap();
    let changed = json!([{"id":"u","role":"user","text":"Edited in desktop","futureField":42}]);
    other
        .execute(
            "UPDATE sessions SET blocks_json=?2 WHERE id=?1",
            params![source, changed.to_string()],
        )
        .unwrap();
    let error = store.write_rows(id, 0, &t.rows).unwrap_err();
    assert!(error.contains("changed in another window"));
    assert_eq!(
        store.shared_blocks(id).unwrap(),
        changed.as_array().unwrap().clone()
    );
    assert!(store.save_follow_ups(id, &Default::default()).is_err());
}

#[test]
fn configuring_the_same_provider_preserves_its_resume_id() {
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, _) = saved(&store, json!([]));
    let settings = store.agent_settings(id).unwrap().unwrap();
    store.configure_agent(id, "codex", &settings).unwrap();
    assert_eq!(
        store.sessions().unwrap()[0].provider_id.as_deref(),
        Some("provider-thread")
    );
    store
        .reset_provider_id_if(id, Some("another-thread"))
        .unwrap();
    assert_eq!(
        store.sessions().unwrap()[0].provider_id.as_deref(),
        Some("provider-thread")
    );
    store.change_provider(id, "claude").unwrap();
    assert_eq!(store.sessions().unwrap()[0].provider, "claude");
    assert!(store.sessions().unwrap()[0].provider_id.is_none());
}

#[test]
fn concurrent_queue_changes_are_preserved_and_transaction_is_rolled_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, json!([]));
    let mut state = store.follow_ups(id).unwrap();
    state.revision += 1;
    let other = Connection::open(&path).unwrap();
    let queued = json!([{"id":"desktop-message","text":"Keep this","future":true}]).to_string();
    other
        .execute(
            "UPDATE sessions SET queued_messages_json=?2 WHERE id=?1",
            params![source, queued],
        )
        .unwrap();
    assert!(
        store
            .save_follow_ups(id, &state)
            .unwrap_err()
            .contains("queue changed")
    );
    let raw: String = other
        .query_row(
            "SELECT queued_messages_json FROM sessions WHERE id=?1",
            [&source],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(raw, queued);
    // The failed save releases its transaction and permits a fresh load/save.
    let mut fresh = store.follow_ups(id).unwrap();
    fresh.revision += 1;
    store.save_follow_ups(id, &fresh).unwrap();
    assert_eq!(store.follow_ups(id).unwrap().messages[0].text, "Keep this");
}

#[test]
fn drafts_queues_and_receipts_keep_desktop_metadata_and_do_not_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(
        &store,
        json!([
            {"id":"u","role":"user","text":"Sent"},
            {"id":"draft","role":"user","text":"Unsent","draft":true,"futureDraft":"keep"}
        ]),
    );
    let queued = json!([{"id":"queued","text":"Next","attachments":[{"id":"image","path":"/image.png","future":"keep"}],"futureQueue":true}]);
    store
        .conn
        .execute(
            "UPDATE sessions SET queued_messages_json=?2,is_draft=1 WHERE id=?1",
            params![source, queued.to_string()],
        )
        .unwrap();
    let mut t = store.load(id).unwrap();
    let mut state = store.follow_ups(id).unwrap();
    assert!(state.paused);
    assert_eq!(state.messages.len(), 1);
    assert_eq!(state.draft.as_ref().unwrap().text, "Unsent");
    state.messages[0].text = "Edited queued text".into();
    state.revision += 1;
    store.save_follow_ups(id, &state).unwrap();
    let raw: String = store
        .conn
        .query_row(
            "SELECT queued_messages_json FROM sessions WHERE id=?1",
            [&source],
            |r| r.get(0),
        )
        .unwrap();
    let queue: Value = parse(&raw).unwrap();
    assert_eq!(queue[0]["futureQueue"], true);
    assert_eq!(queue[0]["attachments"], queued[0]["attachments"]);
    assert_eq!(store.shared_blocks(id).unwrap()[1]["futureDraft"], "keep");
    let from = t.begin("user");
    t.append("Edited queued text");
    store
        .write_rows_with_message(id, from, &t.rows[from..], Some("queued"))
        .unwrap();
    drop(store);
    let store = Store::open_monocode(&path).unwrap();
    assert!(store.follow_ups(id).unwrap().messages.is_empty());
    let raw: String = store
        .conn
        .query_row(
            "SELECT queued_messages_json FROM sessions WHERE id=?1",
            [&source],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(raw, "[]");
    assert_eq!(
        store
            .setting(&format!("mono-delivered:{id}:queued"))
            .unwrap(),
        Some("1".into())
    );
}

#[test]
fn notes_reminders_search_and_read_only_connections_use_the_same_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(
        &store,
        json!([{"id":"u","role":"user","text":"A searchable message"}]),
    );
    store.conn.execute("INSERT INTO notes(id,slug,title,body,tags_json,source_session_id,source_cwd,created_at,updated_at,artifact_kind)
        VALUES('existing-note','stable-slug','Note','Body','[\"tag\"]',?1,'/project',1,2,'document')",[&source]).unwrap();
    let mut note = store.notes().unwrap().pop().unwrap();
    assert_eq!(note.source_session, id);
    note.body = "Edited note".into();
    store.save_note(&note).unwrap();
    let (slug, body, kind): (String, String, String) = store
        .conn
        .query_row(
            "SELECT slug,body,artifact_kind FROM notes WHERE id='existing-note'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (slug.as_str(), body.as_str(), kind.as_str()),
        ("stable-slug", "Edited note", "document")
    );
    store.set_reminders(&[id], 1000).unwrap();
    let source_reminder: String = store
        .conn
        .query_row("SELECT session_id FROM session_reminders", [], |r| r.get(0))
        .unwrap();
    assert_eq!(source_reminder, source);
    assert_eq!(store.take_due_reminders(2000).unwrap().len(), 1);
    assert!(store.take_due_reminders(2000).unwrap().is_empty());
    let reader = store.search_reader().unwrap().unwrap();
    let (hits, _) = reader
        .search_sessions(
            "searchable",
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
    assert!(!hits.is_empty());
    assert!(reader.title(id, "Must not write").is_err());
    store.delete(id).unwrap();
    assert_eq!(
        store
            .conn
            .query_row("SELECT count(*) FROM sessions WHERE id=?1", [source], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert!(store.reminders().unwrap().is_empty());
}

#[test]
fn history_revision_is_fixed_size_and_covers_original_rich_metadata() {
    assert_eq!(std::mem::size_of::<HistoryRevision>(), 32);
    let blocks = vec![
        json!({"id":"u","role":"user","text":"same", "future":{"attachment":"x".repeat(1_000_000)}}),
    ];
    let revision = HistoryRevision::of(&blocks);
    assert!(revision.matches(&blocks));
    let mut changed = blocks.clone();
    changed[0]["future"]["attachment"] = json!("another source attachment");
    assert!(!revision.matches(&changed));
    assert!(!revision.matches(&[]));
}

#[test]
fn history_revision_ignores_object_key_order_and_source_whitespace() {
    let first: Vec<Value> =
        parse(r#"[{"id":"u","text":"same","future":{"a":1,"b":true}}]"#).unwrap();
    let second: Vec<Value> =
        parse(r#"[ { "future": {"b": true, "a": 1}, "text": "same", "id": "u" } ]"#).unwrap();
    assert_eq!(first, second);
    assert_eq!(HistoryRevision::of(&first), HistoryRevision::of(&second));
    let arrays = vec![json!(["a", "bc"])];
    assert_ne!(
        HistoryRevision::of(&arrays),
        HistoryRevision::of(&[json!(["ab", "c"])])
    );
}

#[test]
fn equivalent_desktop_json_can_be_saved_without_losing_rich_source_fields() {
    let mut store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, original) = saved(
        &store,
        json!([{"id":"u","role":"user","text":"Original","future":{"x":42}}]),
    );
    let history = store.load(id).unwrap();
    store
        .conn
        .execute(
            "UPDATE sessions SET blocks_json=?2 WHERE id=?1",
            params![
                original,
                r#"[ { "future": {"x": 42}, "text": "Original", "role": "user", "id": "u" } ]"#
            ],
        )
        .unwrap();
    store.write_rows(id, 0, &history.rows).unwrap();
    assert_eq!(
        store.shared_blocks(id).unwrap()[0]["future"],
        json!({"x":42})
    );
    assert_eq!(store.shared.as_ref().unwrap().snapshots.borrow().len(), 1);
}

#[test]
fn history_revision_keeps_numeric_types_and_normalizes_float_zero() {
    let negative = vec![json!(-0.0)];
    let positive = vec![json!(0.0)];
    assert_eq!(negative, positive);
    assert_eq!(
        HistoryRevision::of(&negative),
        HistoryRevision::of(&positive)
    );
    assert_ne!(
        HistoryRevision::of(&positive),
        HistoryRevision::of(&[json!(0)])
    );
}

#[test]
fn existing_side_questions_import_their_exact_source_bound_without_writes() {
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let thread = json!({
        "id":"saved-side", "sourceEndBlockId":"answer", "createdAt":30, "updatedAt":40,
        "status":"error", "harness":"claude", "model":"claude:claude-opus-4-6",
        "modelSettings":{"reasoningEffort":"high","futureSetting":"preserved"},
        "providerThreadId":"original-provider-side-id", "error":"Saved failure", "futureField":42,
        "messages":[
            {"id":"side-question","role":"user","text":"Why that choice?","createdAt":31},
            {"id":"side-answer","role":"assistant","text":"Fallback answer","createdAt":32,
                "blocks":[{"id":"rich-side-answer","role":"assistant","text":"Rich side answer"}]}
        ]
    });
    let original = json!([
        {"id":"question","role":"user","text":"Main question","btwThreads":[thread.clone(),
            {"id":"missing-bound","sourceEndBlockId":"absent","messages":[]},
            {"id":"future-bound","sourceEndBlockId":"later-answer","messages":[]}]},
        {"id":"private","role":"reasoning","text":"Private main reasoning"},
        {"id":"hidden","role":"assistant","text":"Internal instruction","internal":true},
        {"id":"answer","role":"assistant","text":"Original main answer"},
        {"id":"later-question","role":"user","text":"Later question"},
        {"id":"later-answer","role":"assistant","text":"Later answer"}
    ]);
    let (session, source) = saved(&store, original.clone());
    let schema: i64 = store
        .conn
        .query_row("PRAGMA schema_version", [], |row| row.get(0))
        .unwrap();
    let imported = store.desktop_side_threads(session).unwrap();
    assert_eq!(imported.len(), 1);
    let imported = &imported[0];
    assert_eq!(imported.id, "saved-side");
    assert_eq!(imported.provider, "claude");
    assert_eq!(imported.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(imported.model_settings["futureSetting"], "preserved");
    assert_eq!(imported.status, "error");
    assert_eq!(imported.error.as_deref(), Some("Saved failure"));
    assert_eq!(imported.original, thread);
    assert_eq!(imported.rows[0].sent_at, Some(31));
    assert_eq!(
        imported
            .rows
            .iter()
            .map(|row| row.text.as_str())
            .collect::<String>(),
        "Why that choice?Rich side answer"
    );
    assert!(imported.snapshot.contains("Original main answer"));
    assert!(!imported.snapshot.contains("Later answer"));
    assert!(!imported.snapshot.contains("Private main reasoning"));
    assert!(!imported.snapshot.contains("Internal instruction"));
    let after: String = store
        .conn
        .query_row(
            "SELECT blocks_json FROM sessions WHERE id=?1",
            [&source],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(parse::<Value>(&after).unwrap(), original);
    assert_eq!(
        store
            .conn
            .query_row("PRAGMA schema_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        schema
    );
    assert!(store.setting(&format!("btw:{session}")).unwrap().is_none());
}

#[test]
fn desktop_turn_receipts_restore_exact_model_timing_metrics_and_projected_offsets() {
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let source = json!([
        {"id":"hidden","role":"system","text":"","future":true},
        {"id":"first","role":"user","text":"Saved prompt","sentAt":90,"startedAt":100,
         "durationMs":9500,"providerTurnId":"provider-turn",
         "turnModel":{"harness":"claude","id":"claude:old-model","name":"Saved Model","future":true},
         "turnMetrics":{"inputTokens":100,"outputTokens":20,"cacheReadTokens":40,"cacheHitPercent":40,"future":1},
         "noteCard":{"id":"note-one","title":"Saved context"}},
        {"id":"answer","role":"assistant","text":"Saved answer"},
        {"id":"second","role":"user","text":"Completion","internal":true,"startedAt":20000,"durationMs":0,
         "turnModel":{"harness":"codex","id":"codex:actual-model","name":"Actual Model"}},
        {"id":"reply","role":"assistant","text":"Done"},
        {"id":"legacy","role":"user","text":"Unknown old model"},
        {"id":"legacy-answer","role":"assistant","text":"Old answer"}
    ]);
    let (id, original) = saved(&store, source.clone());
    let raw: String = store
        .conn
        .query_row(
            "SELECT blocks_json FROM sessions WHERE id=?1",
            [&original],
            |row| row.get(0),
        )
        .unwrap();
    let history = store.load(id).unwrap();
    let settings = store.agent_settings(id).unwrap().unwrap();
    let first = history
        .rows
        .iter()
        .rposition(|row| row.role == "user" && row.text == "Saved prompt")
        .unwrap()
        + 1;
    let second = history
        .rows
        .iter()
        .position(|row| row.role == "mono-system")
        .unwrap()
        + 1;
    assert!(
        second > 3,
        "hidden note metadata contributes to row offsets"
    );
    let receipt = &settings.turns[&first];
    assert_eq!(receipt.provider, "claude");
    assert_eq!(receipt.model, "Saved Model");
    assert_eq!(receipt.model_id.as_deref(), Some("claude:old-model"));
    assert_eq!(receipt.provider_turn_id.as_deref(), Some("provider-turn"));
    assert_eq!(receipt.started_at, Some(100));
    assert_eq!(receipt.duration_ms, 9500);
    assert_eq!(receipt.completed_at, Some(9600));
    assert_eq!(receipt.metrics.unwrap().cache_hit_percent, Some(40.));
    assert_eq!(receipt.metrics.unwrap().cache_write_tokens, 0);
    assert_eq!(
        history.rows[first - 1].sent_at,
        Some(90),
        "send and start times remain distinct"
    );
    assert!(
        settings.turns[&second].has_duration(),
        "measured zero is present"
    );
    assert_eq!(settings.turns[&second].completed_at, Some(20000));
    assert_eq!(
        settings.turns.len(),
        2,
        "legacy model/time are not fabricated from the current picker"
    );
    assert_eq!(
        store.shared_blocks(id).unwrap(),
        source.as_array().unwrap().clone()
    );
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT blocks_json FROM sessions WHERE id=?1",
                [&original],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        raw,
        "reading metadata never rewrites source JSON"
    );
}

#[test]
fn fresh_native_turn_receipts_persist_source_fields_without_changing_saved_provenance() {
    let mut store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let session = store.create("codex", "/project").unwrap();
    let mut transcript = Transcript::default();
    let prompt = transcript.begin("user");
    transcript.rows[prompt].sent_at = Some(100);
    transcript.append("New request");
    let turn = transcript.begin("assistant");
    transcript.append("Answer");
    store.write_rows(session.id, 0, &transcript.rows).unwrap();
    let mut settings = store.agent_settings(session.id).unwrap().unwrap();
    settings.turns.insert(
        turn,
        crate::agent::TurnInfo {
            provider: "codex".into(),
            model: "Chosen Model".into(),
            started_at: Some(100),
            ..Default::default()
        },
    );
    store.save_agent_settings(session.id, &settings).unwrap();
    let initial = store.shared_blocks(session.id).unwrap();
    assert_eq!(initial[0]["startedAt"], 100);
    assert!(
        initial[0]["durationMs"].is_null(),
        "a live turn has no invented duration"
    );
    let receipt = settings.turns.get_mut(&turn).unwrap();
    receipt.model_id = Some("actual-model".into());
    receipt.provider_turn_id = Some("provider-turn".into());
    receipt.duration_ms = 5000;
    receipt.duration_known = true;
    receipt.completed_at = Some(5100);
    receipt.metrics = Some(crate::agent::TurnMetrics {
        input_tokens: 25,
        output_tokens: 10,
        ..Default::default()
    });
    store.save_agent_settings(session.id, &settings).unwrap();
    let source = store.shared_blocks(session.id).unwrap();
    assert_eq!(
        source[0]["turnModel"],
        json!({"harness":"codex","id":"codex:actual-model","name":"Chosen Model"})
    );
    assert_eq!(source[0]["providerTurnId"], "provider-turn");
    assert_eq!(source[0]["durationMs"], 5000);
    assert_eq!(source[0]["turnMetrics"]["outputTokens"], 10);
    let restored = store.agent_settings(session.id).unwrap().unwrap();
    assert_eq!(restored.turns[&turn].completed_at, Some(5100));
    assert_eq!(store.load(session.id).unwrap().rows, transcript.rows);
    settings.model = Some("new-picker-value".into());
    settings.turns.get_mut(&turn).unwrap().model = "Wrong later picker".into();
    store.save_agent_settings(session.id, &settings).unwrap();
    assert_eq!(
        store.shared_blocks(session.id).unwrap(),
        source,
        "existing source turn provenance is immutable"
    );
    assert_eq!(
        store.agent_settings(session.id).unwrap().unwrap().turns[&turn].model,
        "Chosen Model"
    );
}

#[test]
fn indexed_mono_turn_receipts_restore_and_save_in_the_original_block_table() {
    let mut store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, original) = saved(&store, json!([]));
    let legacy = include_str!("../../../../../src-tauri/src/mono_transcript.rs");
    let schema = legacy
        .split("CREATE TABLE IF NOT EXISTS mono_transcripts (")
        .nth(1)
        .unwrap()
        .split("\",")
        .next()
        .unwrap();
    store
        .conn
        .execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS mono_transcripts ({schema}"
        ))
        .unwrap();
    store
        .conn
        .execute("INSERT INTO mono_transcripts VALUES(?1)", [&original])
        .unwrap();
    let source = vec![
        json!({"id":"mono-prompt","role":"user","text":"Saved Mono","startedAt":100,"durationMs":7000,
          "turnModel":{"harness":"codex","id":"codex:model","name":"Saved Model"},"future":{"keep":true}}),
        json!({"id":"mono-answer","role":"assistant","text":"Done"}),
    ];
    store.shared_store_blocks(id, &source).unwrap();
    let mut transcript = store.load(id).unwrap();
    assert_eq!(
        store.agent_settings(id).unwrap().unwrap().turns[&1].model,
        "Saved Model"
    );
    let start = transcript.begin("mono-system");
    transcript.rows[start].sent_at = Some(9000);
    transcript.append("Follow up");
    let turn = transcript.begin("assistant");
    transcript.append("New report");
    store
        .write_rows(id, start, &transcript.rows[start..])
        .unwrap();
    let mut settings = store.agent_settings(id).unwrap().unwrap();
    settings.turns.insert(
        turn,
        crate::agent::TurnInfo {
            provider: "claude".into(),
            model: "New Model".into(),
            model_id: Some("new-model".into()),
            started_at: Some(9000),
            duration_ms: 2000,
            duration_known: true,
            ..Default::default()
        },
    );
    store.save_agent_settings(id, &settings).unwrap();
    assert_eq!(store.shared_blocks(id).unwrap()[0], source[0]);
    assert_eq!(store.shared_blocks(id).unwrap()[2]["durationMs"], 2000);
    assert_eq!(
        store.agent_settings(id).unwrap().unwrap().turns[&turn].completed_at,
        Some(11000)
    );
    assert_eq!(store.load(id).unwrap().rows, transcript.rows);
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT blocks_json FROM sessions WHERE id=?1",
                [&original],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        "[]"
    );
}

#[test]
fn fresh_receipt_preserves_the_matching_desktop_model_id_spelling() {
    let mut store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, original) = saved(&store, json!([]));
    store
        .conn
        .execute(
            "UPDATE sessions SET harness='claude',model='claude:sonnet-4.6' WHERE id=?1",
            [&original],
        )
        .unwrap();
    let mut transcript = Transcript::default();
    transcript.begin("user");
    transcript.append("New request");
    let turn = transcript.begin("assistant");
    store.write_rows(id, 0, &transcript.rows).unwrap();
    let mut settings = store.agent_settings(id).unwrap().unwrap();
    settings.turns.insert(
        turn,
        crate::agent::TurnInfo {
            provider: "claude".into(),
            model: "Sonnet 4.6".into(),
            model_id: Some("claude-sonnet-4-6".into()),
            started_at: transcript.rows[0].sent_at,
            ..Default::default()
        },
    );
    store.save_agent_settings(id, &settings).unwrap();
    assert_eq!(
        store.shared_blocks(id).unwrap()[0]["turnModel"]["id"],
        "claude:sonnet-4.6"
    );
}
#[test]
fn desktop_steers_restore_the_original_turn_without_needing_model_metadata() {
    let turns = project_turns(&[
        json!({"id":"first","role":"user","text":"what","startedAt":100}),
        json!({"id":"progress","role":"assistant","text":"Opening thought"}),
        json!({"id":"steer","role":"user","text":"is","sentAt":110}),
        json!({"id":"answer","role":"assistant","text":"Final answer"}),
        json!({"id":"next","role":"user","text":"Next turn","startedAt":200}),
    ])
    .unwrap();
    assert_eq!(turns[&1].joined_turn, None);
    assert_eq!(turns[&3].joined_turn, Some(1));
    assert_eq!(turns[&5].joined_turn, None);
}
#[test]
fn a_steer_with_an_earlier_turns_start_still_joins_the_running_turn() {
    // Saved by a receipt keyed to the wrong row: the steer carried a start
    // from before it was sent, and reopening split it from its turn.
    let turns = project_turns(&[
        json!({"id":"old","role":"user","text":"merge it","sentAt":500,"startedAt":500}),
        json!({"id":"done","role":"assistant","text":"Merged"}),
        json!({"id":"first","role":"user","text":"windows fails","sentAt":1_000_000,"startedAt":1_000_000}),
        json!({"id":"work","role":"assistant","text":"Checking"}),
        json!({"id":"steer","role":"user","text":"is it the pr","sentAt":1_017_000,"startedAt":500}),
        json!({"id":"answer","role":"assistant","text":"Shared test code"}),
    ])
    .unwrap();
    assert_eq!(turns[&5].joined_turn, Some(3));
    assert_eq!(turns[&5].started_at, None);
}

/// The remembered end must describe exactly what the database holds.
fn assert_tail_matches(store: &Store, id: i64) {
    let shared = store.shared.as_ref().unwrap();
    let blocks = store.shared_blocks(id).unwrap();
    assert_eq!(
        shared.snapshots.borrow()[&id],
        HistoryRevision::of(&blocks),
        "a later full save would report a change in another window"
    );
    assert!(shared.tails.borrow().contains_key(&id));
    let (raw, user, draft): (String, bool, bool) = store
        .conn
        .query_row(
            "SELECT blocks_json,has_user_message,is_draft FROM sessions WHERE id=?1",
            [store.persisted_session_id(id).unwrap()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(raw, encode(&blocks).unwrap());
    assert_eq!(user, blocks.iter().any(|b| b["role"] == "user"));
    assert_eq!(
        draft,
        blocks
            .iter()
            .any(|b| b["role"] == "user" && b["draft"] == true)
    );
}

#[test]
fn streamed_tail_saves_equal_full_saves_across_long_multibyte_turns() {
    let mut spliced = Store::open_monocode(Path::new(":memory:")).unwrap();
    let mut full = Store::open_monocode(Path::new(":memory:")).unwrap();
    let history = json!(
        (0..40)
            .map(|i| json!({
                "id":format!("old-{i}"),"role":if i % 2 == 0 { "user" } else { "assistant" },
                "text":format!("历史 {i} 🙂 \"引号\"\n"),"future":{"kept":i},
            }))
            .chain([json!({"id":"queued","role":"user","text":"草稿","draft":true})])
            .collect::<Vec<_>>()
    );
    let (id, _) = saved(&spliced, history.clone());
    assert_eq!(saved(&full, history).0, id);
    let mut t = spliced.load(id).unwrap();
    full.load(id).unwrap();
    let mut save = |t: &Transcript, from: usize| {
        spliced.write_rows(id, from, &t.rows[from..]).unwrap();
        full.shared_forget_tail(id);
        full.write_rows(id, from, &t.rows[from..]).unwrap();
        assert_tail_matches(&spliced, id);
        assert_eq!(spliced.load(id).unwrap().rows, full.load(id).unwrap().rows);
        let plain = |store: &Store| {
            let mut blocks = store.shared_blocks(id).unwrap();
            for block in &mut blocks {
                if block["id"].as_str().unwrap().starts_with("gpui-") {
                    block["id"] = json!("gpui");
                }
            }
            blocks
        };
        assert_eq!(plain(&spliced), plain(&full));
    };
    let from = t.begin("user");
    t.append("新问题");
    save(&t, from);
    // An early tool settles only after many later blocks.
    let slow = t.begin("tool");
    let mut call = crate::tool::ToolCall::new("slow", "Bash");
    t.rows[slow].text = encode(&call).unwrap();
    save(&t, slow);
    for step in 0..90 {
        let from = t.begin(if step % 3 == 0 {
            "reasoning"
        } else {
            "assistant"
        });
        t.append(&format!("第 {step} 步"));
        save(&t, from);
        let at = t.append("，继续🙂");
        save(&t, at);
    }
    call.output = "完成".into();
    call.state = crate::tool::ToolState::Completed;
    t.rows[slow].text = encode(&call).unwrap();
    save(&t, slow);
    let from = t.begin("assistant");
    t.append("最后");
    save(&t, from);
}

#[test]
fn a_streamed_tail_is_never_spliced_onto_a_history_changed_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, json!([{"id":"u","role":"user","text":"Original"}]));
    let mut t = store.load(id).unwrap();
    let from = t.begin("assistant");
    t.append("One");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    t.append(" two");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    assert_tail_matches(&store, id);

    // Same length, so only the commit itself reveals the change.
    let other = Connection::open(&path).unwrap();
    other
        .execute(
            "UPDATE sessions SET blocks_json=replace(blocks_json,'Original','Modified') WHERE id=?1",
            [&source],
        )
        .unwrap();
    let changed = store.shared_blocks(id).unwrap();
    t.append(" three");
    let error = store.write_rows(id, from, &t.rows[from..]).unwrap_err();
    assert!(error.contains("changed in another window"), "{error}");
    assert_eq!(store.shared_blocks(id).unwrap(), changed);

    // Another connection's unrelated commit costs one full save, nothing else.
    let t2 = store.load(id).unwrap();
    store.write_rows(id, from, &t2.rows[from..]).unwrap();
    other
        .execute("UPDATE sessions SET title='Renamed' WHERE id=?1", [&source])
        .unwrap();
    store.write_rows(id, from, &t2.rows[from..]).unwrap();
    assert_tail_matches(&store, id);

    // This store's own rewrite of the history forgets the tail.
    store.shared_store_blocks(id, &changed[..1]).unwrap();
    assert!(store.shared.as_ref().unwrap().tails.borrow().is_empty());
}

#[test]
fn a_missing_cover_index_is_restored_without_touching_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open_monocode(&path).unwrap();
    let (id, _) = saved(&store, json!([{"id":"u","role":"user","text":"Kept"}]));
    let definition = |store: &Store| -> String {
        store
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name='sessions_cwd_cover_idx'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    let columns = |sql: String| {
        sql.split_once('(')
            .unwrap()
            .1
            .split_whitespace()
            .collect::<String>()
    };
    let fresh = columns(definition(&store));
    let before = store.sessions().unwrap();
    store
        .conn
        .execute_batch("DROP INDEX sessions_cwd_cover_idx")
        .unwrap();
    drop(store);
    let store = Store::open_monocode(&path).unwrap();
    assert_eq!(columns(definition(&store)), fresh);
    let after = store.sessions().unwrap();
    assert_eq!(after.len(), before.len());
    assert_eq!(after[0].id, id);
    assert_eq!(after[0].title, before[0].title);
    assert_eq!(store.load(id).unwrap().rows[0].text, "Kept");
}

#[test]
fn repeated_context_readings_do_not_rewrite_the_history_record() {
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let id = store.create("codex", "/project").unwrap().id;
    let usage = Usage {
        used: 10,
        window: Some(100),
    };
    store.save_context_usage(id, &usage).unwrap();
    let changes = store.conn.total_changes();
    store.save_context_usage(id, &usage).unwrap();
    assert_eq!(store.conn.total_changes(), changes);
    let unknown = Usage {
        used: 11,
        window: None,
    };
    store.save_context_usage(id, &unknown).unwrap();
    let saved = store.context_usage(id).unwrap().unwrap();
    assert_eq!((saved.used, saved.window), (11, None));
}

#[test]
fn preferences_save_without_decoding_the_history() {
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, _) = saved(&store, json!([]));
    let mut settings = store.agent_settings(id).unwrap().unwrap();
    store
        .shared_patch(id, &[("blocks_json", json!("undecodable"))])
        .unwrap();
    settings.effort = Some("low".into());
    store.shared_save_agent_preferences(id, &settings).unwrap();
    let saved = store.shared_agent_columns(id).unwrap().unwrap();
    assert_eq!(saved.effort.as_deref(), Some("low"));
    assert_eq!(saved.model_settings["futureSetting"], "keep");
}

#[test]
fn receipts_and_drafts_are_found_only_where_the_history_records_them() {
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, _) = saved(
        &store,
        json!([
            {"id":"u","role":"user","text":"mentions req-2 only","appRequestId":"req-1"},
            {"id":"q","role":"user","text":"Later","draft":true},
            {"id":"odd","role":"user","text":"Quoted","appRequestId":"req \"3\""},
        ]),
    );
    assert!(store.shared_delivered(id, "req-1").unwrap());
    assert!(!store.shared_delivered(id, "req-2").unwrap());
    assert!(store.shared_delivered(id, "req \"3\"").unwrap());
    assert!(!store.shared_delivered(id, "req-4").unwrap());
    assert_eq!(store.follow_ups(id).unwrap().draft.unwrap().text, "Later");
    // Neither question decodes a history that cannot hold the answer.
    store
        .shared_patch(id, &[("blocks_json", json!("undecodable"))])
        .unwrap();
    assert!(!store.shared_delivered(id, "req-1").unwrap());
    assert!(store.follow_ups(id).unwrap().draft.is_none());
}

#[test]
fn tail_cache_evicts_least_recently_used_session_and_keeps_active_hits() {
    let mut store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let mut ids = Vec::new();
    let mut transcripts = Vec::new();
    for ix in 0..10 {
        let session = store.create("codex", "/project").unwrap();
        let mut t = Transcript::default();
        t.begin("user");
        t.append(&format!("Prompt {ix}"));
        t.begin("assistant");
        t.append("Start");
        store.write_rows(session.id, 0, &t.rows).unwrap();
        ids.push(session.id);
        transcripts.push(t);
    }
    // At capacity (8): sessions 0..2 were evicted as 8 and 9 arrived, leaving 2..10.
    {
        let tails = store.shared.as_ref().unwrap().tails.borrow();
        assert_eq!(tails.len(), 8);
        assert!(!tails.contains_key(&ids[0]));
        assert!(!tails.contains_key(&ids[1]));
        for &id in &ids[2..] {
            assert!(tails.contains_key(&id));
        }
    }
    // Touch session 2 so it becomes most recently used; session 3 is now LRU.
    let from = transcripts[2].append(" active");
    store
        .write_rows(ids[2], from, &transcripts[2].rows[from..])
        .unwrap();
    assert_tail_matches(&store, ids[2]);
    // Adding session 0 back evicts only LRU session 3, not active session 2 or others.
    let from = transcripts[0].append(" resumed");
    store
        .write_rows(ids[0], from, &transcripts[0].rows[from..])
        .unwrap();
    assert_tail_matches(&store, ids[0]);
    {
        let tails = store.shared.as_ref().unwrap().tails.borrow();
        assert_eq!(tails.len(), 8);
        assert!(tails.contains_key(&ids[0]));
        assert!(tails.contains_key(&ids[2]));
        assert!(!tails.contains_key(&ids[3]));
        for &id in &ids[4..] {
            assert!(tails.contains_key(&id));
        }
    }
    // Active session 2 still hits the tail cache on subsequent streaming.
    let from = transcripts[2].append(" still cached");
    store
        .write_rows(ids[2], from, &transcripts[2].rows[from..])
        .unwrap();
    assert_tail_matches(&store, ids[2]);
    assert_eq!(store.load(ids[2]).unwrap().rows, transcripts[2].rows);
}

#[test]
fn single_session_lookup_reads_one_row_among_many_and_matches_visibility_rules() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open_monocode(&path).unwrap();
    store
        .conn
        .execute_batch(
            "CREATE TABLE orchestration_workers(session_id TEXT PRIMARY KEY, lead_id TEXT);",
        )
        .unwrap();
    drop(store);
    let store = Store::open_monocode(&path).unwrap();
    let mut target_original = String::new();
    {
        let tx = store.conn.unchecked_transaction().unwrap();
        for ix in 0..1000 {
            let original = format!("session-{ix:04}");
            tx.execute(
                "INSERT INTO sessions(id,cwd,harness,model,model_settings,runtime_mode,title,blocks_json,created_at,updated_at,has_user_message,sidebar_hidden)
                 VALUES(?1,'/project','codex','codex:default','{}','supervised',?2,'[]',1,?3,1,0)",
                params![original, format!("Session {ix}"), ix as i64 + 1],
            )
            .unwrap();
            if ix == 500 {
                target_original = original;
            }
        }
        for (id, cwd, has_user, hidden) in [
            ("listed-parent", "/project", true, false),
            ("app-listed-parent-child-ok", "/project", true, true),
            ("app-listed-parent-child-other", "/other", true, true),
            ("hidden-parent", "/project", true, true),
            ("app-hidden-parent-child", "/project", true, true),
            ("worker-sess", "/project", true, false),
            ("inbox-sess", "/project", false, false),
        ] {
            tx.execute(
                "INSERT INTO sessions(id,cwd,harness,model,model_settings,runtime_mode,title,blocks_json,created_at,updated_at,has_user_message,sidebar_hidden)
                 VALUES(?1,?2,'codex','codex:default','{}','supervised',?1,'[]',1,2000,?3,?4)",
                params![id, cwd, has_user, hidden],
            )
            .unwrap();
        }
        tx.execute(
            "INSERT INTO orchestration_workers VALUES('worker-sess','listed-parent')",
            [],
        )
        .unwrap();
        tx.execute(
            "UPDATE sessions SET inbox_ask='ask' WHERE id='inbox-sess'",
            [],
        )
        .unwrap();
        // Corrupt all other 999 bulk rows so any full-table scan fails on title decode.
        tx.execute(
            "UPDATE sessions SET title=X'DEADBEEF' WHERE id LIKE 'session-%' AND id<>?1",
            [&target_original],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    drop(store);
    let store = Store::open_monocode(&path).unwrap();
    let target_id = store.resolve_existing_session_id(&target_original).unwrap();
    assert!(store.sessions().is_err());

    let found = store.session(target_id).unwrap().unwrap();
    assert_eq!(found.id, target_id);
    assert_eq!(found.title, "Session 500");
    assert_eq!(found.provider, "codex");

    let child_ok = store
        .resolve_existing_session_id("app-listed-parent-child-ok")
        .unwrap();
    assert!(store.session(child_ok).unwrap().is_some());
    for hidden_or_excluded in [
        "app-listed-parent-child-other",
        "hidden-parent",
        "app-hidden-parent-child",
        "worker-sess",
        "inbox-sess",
    ] {
        let id = store
            .resolve_existing_session_id(hidden_or_excluded)
            .unwrap();
        assert!(
            store.session(id).unwrap().is_none(),
            "{hidden_or_excluded} must not be returned by session()"
        );
    }
    assert!(store.session(999_999).unwrap().is_none());
}

#[test]
fn shared_poison_recovery_rolls_back_both_connections_and_reloads_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let session = store.create("codex", "/project").unwrap();
    let mut t = Transcript::default();
    t.begin("user");
    t.append("Committed prompt");
    t.begin("assistant");
    t.append("Committed reply");
    store.write_rows(session.id, 0, &t.rows).unwrap();
    store.save_setting("workspace", "committed").unwrap();
    assert!(
        store
            .shared
            .as_ref()
            .unwrap()
            .tails
            .borrow()
            .contains_key(&session.id)
    );

    // Simulate a panic leaving open transactions on both primary and sidecar connections
    // plus stale in-memory sidecar state.
    store.conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    store
        .conn
        .execute(
            "UPDATE sessions SET title='Uncommitted' WHERE id=?1",
            [store.persisted_session_id(session.id).unwrap()],
        )
        .unwrap();
    {
        let shared = store.shared.as_ref().unwrap();
        let extras_db = shared.extras_db.as_ref().unwrap();
        extras_db.execute_batch("BEGIN IMMEDIATE").unwrap();
        extras_db
            .execute(
                "UPDATE settings SET value='uncommitted' WHERE key='workspace'",
                [],
            )
            .unwrap();
        shared
            .extras
            .borrow_mut()
            .insert("workspace".into(), "stale-in-memory".into());
        assert!(!store.conn.is_autocommit());
        assert!(!extras_db.is_autocommit());
    }

    // Refuses recovery if an internal cache borrow is still held.
    {
        let _held = store.shared.as_ref().unwrap().tails.borrow();
        assert!(
            store
                .shared
                .as_ref()
                .unwrap()
                .recover_after_poison()
                .is_err()
        );
    }

    store.recover_after_poison().unwrap();
    assert!(store.conn.is_autocommit());
    assert!(
        store
            .shared
            .as_ref()
            .unwrap()
            .extras_db
            .as_ref()
            .unwrap()
            .is_autocommit()
    );
    assert!(store.shared.as_ref().unwrap().tails.borrow().is_empty());
    assert_eq!(
        store.setting("workspace").unwrap().as_deref(),
        Some("committed")
    );
    assert_ne!(
        store.session(session.id).unwrap().unwrap().title,
        "Uncommitted"
    );
    // Subsequent writes work cleanly on both primary and sidecar databases.
    store.save_setting("workspace", "after-recovery").unwrap();
    let from = t.append(" continued");
    store.write_rows(session.id, from, &t.rows[from..]).unwrap();
    assert_eq!(
        store.setting("workspace").unwrap().as_deref(),
        Some("after-recovery")
    );
    assert_eq!(store.load(session.id).unwrap().rows, t.rows);
}

#[test]
fn poison_recovery_preserves_history_and_queue_conflict_checks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let id = store.create("codex", "/project").unwrap().id;
    let mut t = Transcript::default();
    t.begin("user");
    t.append("Original");
    store.write_rows(id, 0, &t.rows).unwrap();
    let queue = store.follow_ups(id).unwrap();
    let other = Connection::open(&path).unwrap();
    other
        .execute(
            r#"UPDATE sessions SET blocks_json=replace(blocks_json,'Original','External'),
         queued_messages_json='[{"id":"new","text":"pending"}]' WHERE id=?1"#,
            [store.persisted_session_id(id).unwrap()],
        )
        .unwrap();
    store.recover_after_poison().unwrap();
    assert!(
        store
            .write_rows(id, 0, &t.rows)
            .unwrap_err()
            .contains("another window")
    );
    assert!(
        store
            .save_follow_ups(id, &queue)
            .unwrap_err()
            .contains("queue changed")
    );
    assert_eq!(store.load(id).unwrap().rows[0].text, "External");
    assert_eq!(store.follow_ups(id).unwrap().messages[0].id, "new");
}

#[test]
fn coalesced_body_and_context_write_updates_session_row_once() {
    let mut store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let session = store.create("codex", "/project").unwrap();
    let id = session.id;
    let mut t = Transcript::default();
    t.begin("user");
    t.append("Start");
    let tool_row = t.begin("tool");
    let mut call = crate::tool::ToolCall::new("t1", "Bash");
    // Supply native presentation so reload need not synthesize desktop metadata.
    call.display = Some(json!({"title": "fixture"}));
    t.rows[tool_row].text = encode(&call).unwrap();
    let reply_row = t.begin("assistant");
    t.append("Hello");
    store.write_rows(id, 0, &t.rows).unwrap();
    assert_tail_matches(&store, id);

    store
        .conn
        .execute_batch(
            "CREATE TEMP TABLE updates(n INTEGER);
             CREATE TEMP TRIGGER count_writes AFTER UPDATE ON sessions
             BEGIN INSERT INTO updates VALUES(1); END;",
        )
        .unwrap();
    let count_updates = |store: &Store| -> i64 {
        store
            .conn
            .query_row("SELECT count(*) FROM updates", [], |r| r.get(0))
            .unwrap()
    };

    // Tail fast-path: body + context usage commit in one sessions UPDATE.
    let from = t.append(" world");
    assert_eq!(from, reply_row);
    let usage1 = Usage {
        used: 42,
        window: Some(128_000),
    };
    store
        .write_row_patches(id, &[(from, &t.rows[from..])], None, Some(&usage1))
        .unwrap();
    assert_eq!(count_updates(&store), 1);
    assert_tail_matches(&store, id);
    let saved_usage = store.context_usage(id).unwrap().unwrap();
    assert_eq!((saved_usage.used, saved_usage.window), (42, Some(128_000)));
    assert_eq!(store.load(id).unwrap().rows, t.rows);

    // Full-save fallback: body + context usage still commit in one sessions UPDATE.
    store.shared_forget_tail(id);
    let from = t.append(" again");
    let usage2 = Usage {
        used: 99,
        window: None,
    };
    store
        .write_row_patches(id, &[(from, &t.rows[from..])], None, Some(&usage2))
        .unwrap();
    assert_eq!(count_updates(&store), 2);
    assert_tail_matches(&store, id);
    let saved_usage = store.context_usage(id).unwrap().unwrap();
    assert_eq!((saved_usage.used, saved_usage.window), (99, None));
    assert_eq!(store.load(id).unwrap().rows, t.rows);

    // Disjoint early tool + tail + context usage commit in one sessions UPDATE.
    call.state = crate::tool::ToolState::Completed;
    call.output = "ok".into();
    t.rows[tool_row].text = encode(&call).unwrap();
    let tail_from = t.append(" finished");
    let usage3 = Usage {
        used: 120,
        window: Some(128_000),
    };
    store
        .write_row_patches(
            id,
            &[
                (tool_row, &t.rows[tool_row..tool_row + 1]),
                (tail_from, &t.rows[tail_from..]),
            ],
            None,
            Some(&usage3),
        )
        .unwrap();
    assert_eq!(count_updates(&store), 3);
    let saved_usage = store.context_usage(id).unwrap().unwrap();
    assert_eq!((saved_usage.used, saved_usage.window), (120, Some(128_000)));
    assert_eq!(store.load(id).unwrap().rows, t.rows);

    // Empty patches with unchanged context reading do not rewrite the row.
    store
        .write_row_patches(id, &[], None, Some(&usage3))
        .unwrap();
    assert_eq!(count_updates(&store), 3);
}

fn streaming_history(text: &str) -> Value {
    json!(
        (0..64)
            .map(|i| json!({
                "id":format!("old-{i}"),"role":if i % 2 == 0 { "user" } else { "assistant" },
                "text":format!("{i} {text}"),"future":{"kept":i},
            }))
            .collect::<Vec<_>>()
    )
}
fn raw_history(path: &Path, source: &str) -> String {
    // What the desktop app reads: its own column, through its own connection.
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT blocks_json FROM sessions WHERE id=?1",
            [source],
            |r| r.get(0),
        )
        .unwrap()
}
fn journal_rows(store: &Store, table: &str) -> i64 {
    let conn = store.shared.as_ref().unwrap().extras_db.as_ref().unwrap();
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

#[test]
fn streaming_a_long_history_writes_only_new_blocks_and_survives_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, streaming_history(&"历史🙂".repeat(5_000)));
    let mut t = store.load(id).unwrap();
    let from = t.begin("user");
    t.append("Question");
    t.begin("assistant");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    let before = raw_history(&path, &source);
    assert!(before.len() > 2_000_000);
    let size = |name: &str| std::fs::metadata(dir.path().join(name)).unwrap().len();
    store
        .conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    let side = size("monocode.db.gpui.sqlite3-wal");
    for step in 0..15u64 {
        let at = t.append(&format!("第 {step} 段🙂 "));
        let usage = Usage {
            used: step,
            window: Some(100),
        };
        store
            .append_stream_journal(id, &[(at, &t.rows[at..])], Some(&usage))
            .unwrap();
    }
    assert_eq!(size("monocode.db-wal"), 0, "the history was rewritten");
    let written = size("monocode.db.gpui.sqlite3-wal") - side;
    assert!(written < 400_000, "15 small saves wrote {written} bytes");
    assert_eq!(raw_history(&path, &source), before);
    assert_eq!(journal_rows(&store, "session_stream_journal"), 1);

    // Every reader of this app already includes the journal.
    let reader = Store::read_monocode(&path).unwrap();
    assert_eq!(reader.load(id).unwrap().rows, t.rows);
    assert_eq!(reader.context_usage(id).unwrap().unwrap().used, 14);
    assert!(reader.session(id).unwrap().unwrap().updated_at > 200);
    assert_eq!(
        reader.sessions().unwrap()[0].updated_at,
        reader.session(id).unwrap().unwrap().updated_at
    );
    drop(reader);

    // A crash: nothing folds the journal. The next launch still has it, and
    // its next save puts everything where the desktop app reads it.
    drop(store);
    let mut store = Store::open_monocode(&path).unwrap();
    assert_eq!(store.load(id).unwrap().rows, t.rows);
    let from = t.begin("user");
    t.append("After the crash");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    assert_eq!(journal_rows(&store, "session_stream_heads"), 0);
    assert_eq!(journal_rows(&store, "session_stream_journal"), 0);
    let blocks: Vec<Value> = parse(&raw_history(&path, &source)).unwrap();
    assert_eq!(blocks::project(&blocks).unwrap(), t.rows);
    assert_eq!(blocks[65]["role"], "assistant");
    assert_eq!(blocks[0]["future"]["kept"], 0);
    assert_eq!(store.context_usage(id).unwrap().unwrap().used, 14);
    assert_tail_matches(&store, id);
}

#[test]
fn journaled_turns_equal_full_saves_and_settle_into_the_desktop_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut streamed = Store::open_monocode(&path).unwrap();
    let mut full = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, source) = saved(&streamed, streaming_history("旧"));
    assert_eq!(saved(&full, streaming_history("旧")).0, id);
    let mut t = streamed.load(id).unwrap();
    full.load(id).unwrap();
    let plain = |store: &Store| {
        let mut blocks = store.shared_blocks(id).unwrap();
        for block in &mut blocks {
            if block["id"].as_str().unwrap().starts_with("gpui-") {
                block["id"] = json!("gpui");
            }
        }
        blocks
    };
    let from = t.begin("user");
    t.append("新问题");
    let slow = t.begin("tool");
    let mut call = crate::tool::ToolCall::new("slow", "Bash");
    call.display = Some(json!({"title":"slow"}));
    t.rows[slow].text = encode(&call).unwrap();
    for store in [&mut streamed, &mut full] {
        store.write_rows(id, from, &t.rows[from..]).unwrap();
    }
    let mut journaled = false;
    // Long enough to fold a full journal in the middle of the turn.
    for step in 0..JOURNAL_STEPS {
        let begun = t.begin(if step % 3 == 0 {
            "reasoning"
        } else {
            "assistant"
        });
        t.append(&format!("第 {step} 步 \"引号\""));
        if step % 50 == 49 {
            call.output = format!("输出 {step}");
            t.rows[slow].text = encode(&call).unwrap();
            let patches: [(usize, &[Row]); 2] =
                [(slow, &t.rows[slow..=slow]), (begun, &t.rows[begun..])];
            streamed.append_stream_journal(id, &patches, None).unwrap();
            full.write_row_patches(id, &patches, None, None).unwrap();
        } else {
            let patches: [(usize, &[Row]); 1] = [(begun, &t.rows[begun..])];
            streamed.append_stream_journal(id, &patches, None).unwrap();
            full.write_row_patches(id, &patches, None, None).unwrap();
        }
        journaled |= journal_rows(&streamed, "session_stream_heads") == 1;
        if step % 25 == 0 {
            assert_eq!(plain(&streamed), plain(&full));
        }
    }
    assert!(journaled);
    let rows = full.load(id).unwrap().rows;
    assert_eq!(streamed.load(id).unwrap().rows, rows);
    let revision = streamed.shared.as_ref().unwrap().snapshots.borrow()[&id];
    streamed.settle_stream_journal(id).unwrap();
    assert!(!streamed.settle_stream_journal(id).unwrap());
    assert_eq!(journal_rows(&streamed, "session_stream_heads"), 0);
    assert_eq!(journal_rows(&streamed, "session_stream_journal"), 0);
    assert_eq!(journal_rows(&streamed, "session_stream_conflicts"), 0);
    let blocks: Vec<Value> = parse(&raw_history(&path, &source)).unwrap();
    assert_eq!(blocks::project(&blocks).unwrap(), rows);
    assert_eq!(HistoryRevision::of(&blocks), revision);
    // The same view keeps saving without reopening the conversation.
    let at = t.begin("assistant");
    t.append("最后");
    streamed
        .append_stream_journal(id, &[(at, &t.rows[at..])], None)
        .unwrap();
}
const JOURNAL_STEPS: usize = 320;

#[test]
fn a_journal_never_changes_a_history_edited_elsewhere_and_is_kept_aside() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, json!([{"id":"u","role":"user","text":"Original"}]));
    let mut t = store.load(id).unwrap();
    let from = t.begin("assistant");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    t.append("Streamed before the crash");
    store
        .append_stream_journal(id, &[(from, &t.rows[from..])], None)
        .unwrap();
    assert_eq!(journal_rows(&store, "session_stream_heads"), 1);
    drop(store);

    // The desktop app continues the conversation from what it can see.
    let changed = json!([
        {"id":"u","role":"user","text":"Original"},
        {"id":"d","role":"assistant","text":"Desktop reply"}
    ]);
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE sessions SET blocks_json=?2,updated_at=?3 WHERE id=?1",
            params![source, changed.to_string(), i64::MAX],
        )
        .unwrap();
    let mut store = Store::open_monocode(&path).unwrap();
    let mut t = store.load(id).unwrap();
    assert_eq!(t.rows[1].text, "Desktop reply");
    assert!(!store.settle_stream_journal(id).unwrap());
    assert_eq!(journal_rows(&store, "session_stream_journal"), 1);
    let from = t.begin("user");
    t.append("Next");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    assert_eq!(store.load(id).unwrap().rows, t.rows);
    assert_eq!(journal_rows(&store, "session_stream_heads"), 0);
    let kept: String = store
        .shared
        .as_ref()
        .unwrap()
        .extras_db
        .as_ref()
        .unwrap()
        .query_row(
            "SELECT patch_json FROM session_stream_conflicts WHERE session_id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(kept.contains("Streamed before the crash"));
    store.delete(id).unwrap();
    assert_eq!(journal_rows(&store, "session_stream_conflicts"), 0);
}

#[test]
fn journal_cards_and_failed_folds_survive_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, _) = saved(&store, json!([{"id":"u","role":"user","text":"Original"}]));
    let mut t = store.load(id).unwrap();
    let at = t.begin("assistant");
    store.write_rows(id, at, &t.rows[at..]).unwrap();
    let revision = store.mono_work_revision(id).unwrap();
    t.append("Saved tail");
    store
        .append_stream_journal(id, &[(at, &t.rows[at..])], None)
        .unwrap();
    assert_ne!(store.mono_work_revision(id).unwrap(), revision);
    let side = Connection::open(dir.path().join("monocode.db.gpui.sqlite3")).unwrap();
    assert_eq!(side.execute("UPDATE session_stream_journal SET patch_json=json_set(patch_json,'$.artifactCards',json(?1)) WHERE session_id=?2",
        params![r#"[{"id":"stream-note","title":"In flight","kind":"document"}]"#,id]).unwrap(), 1);
    let pending = store.shared_blocks(id).unwrap();
    side.execute(
        "UPDATE session_stream_heads SET tip_hash=?1 WHERE session_id=?2",
        params![HistoryRevision::of(&pending).hex(), id],
    )
    .unwrap();
    drop(store);
    let mut store = Store::open_monocode(&path).unwrap();
    let before = store.load(id).unwrap().rows;
    assert_eq!(&before[..t.rows.len()], &t.rows[..]);
    assert_eq!(before.len(), t.rows.len() + 1);
    assert_eq!(before.last().unwrap().role, "mono-document");
    assert!(before.last().unwrap().text.contains("stream-note"));
    assert_eq!(store.mono_work(id).unwrap().unwrap().0[0].id, "stream-note");
    let page = store.app_conversation(id, &json!({}), true, false).unwrap();
    assert_eq!(page["turns"][0]["assistant"]["text"], "Saved tail");
    store.conn.execute_batch("CREATE TRIGGER fail_fold BEFORE UPDATE OF blocks_json ON sessions BEGIN SELECT RAISE(ABORT,'disk full'); END;").unwrap();
    assert!(store.settle_stream_journal(id).is_err());
    drop(store);
    let mut store = Store::open_monocode(&path).unwrap();
    assert_eq!(store.load(id).unwrap().rows, before);
    assert_eq!(store.mono_work(id).unwrap().unwrap().0[0].id, "stream-note");
    store.conn.execute_batch("DROP TRIGGER fail_fold").unwrap();
    assert!(store.settle_stream_journal(id).unwrap());
    assert_eq!(store.load(id).unwrap().rows, before);
    assert_eq!(store.mono_work(id).unwrap().unwrap().0[0].id, "stream-note");
}

#[test]
fn a_journal_folded_just_before_a_crash_is_not_applied_twice() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, _) = saved(&store, json!([{"id":"u","role":"user","text":"Original"}]));
    let mut t = store.load(id).unwrap();
    let from = t.begin("assistant");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    t.append("Once");
    store
        .append_stream_journal(id, &[(from, &t.rows[from..])], None)
        .unwrap();
    // The history is committed, but the journal's removal never happens.
    let sidecar = Connection::open(dir.path().join("monocode.db.gpui.sqlite3")).unwrap();
    sidecar
        .execute_batch(
            "CREATE TRIGGER keep BEFORE DELETE ON session_stream_heads
             BEGIN SELECT RAISE(ABORT,'crashed'); END;",
        )
        .unwrap();
    let next = t.begin("user");
    t.append("Folded");
    store.write_rows(id, next, &t.rows[next..]).unwrap();
    assert_eq!(journal_rows(&store, "session_stream_heads"), 1);
    drop(store);
    sidecar.execute_batch("DROP TRIGGER keep").unwrap();
    let mut store = Store::open_monocode(&path).unwrap();
    assert_eq!(store.load(id).unwrap().rows, t.rows);
    let next = t.begin("assistant");
    t.append("Later");
    store
        .append_stream_journal(id, &[(next, &t.rows[next..])], None)
        .unwrap();
    assert_eq!(store.load(id).unwrap().rows, t.rows);
    assert_eq!(journal_rows(&store, "session_stream_heads"), 0);
    assert_eq!(journal_rows(&store, "session_stream_conflicts"), 0);
}

#[test]
fn two_windows_cannot_overwrite_each_others_journaled_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut first = Store::open_monocode(&path).unwrap();
    let (id, _) = saved(&first, json!([{"id":"u","role":"user","text":"Original"}]));
    let mut t = first.load(id).unwrap();
    let from = t.begin("assistant");
    first.write_rows(id, from, &t.rows[from..]).unwrap();
    let mut second = Store::open_monocode(&path).unwrap();
    let mut stale = second.load(id).unwrap();
    // A first save makes the second window remember the history's end.
    second.write_rows(id, from, &stale.rows[from..]).unwrap();
    first.load(id).unwrap();
    first.write_rows(id, from, &t.rows[from..]).unwrap();
    second.load(id).unwrap();
    t.append("From the first window");
    first
        .append_stream_journal(id, &[(from, &t.rows[from..])], None)
        .unwrap();
    assert_eq!(journal_rows(&first, "session_stream_heads"), 1);
    stale.append("Stale");
    for journal in [false, true] {
        let patches: [(usize, &[Row]); 1] = [(from, &stale.rows[from..])];
        let error = if journal {
            second.append_stream_journal(id, &patches, None)
        } else {
            second.write_row_patches(id, &patches, None, None)
        }
        .unwrap_err();
        assert!(error.contains("changed in another window"), "{error}");
    }
    assert_eq!(first.load(id).unwrap().rows, t.rows);

    // Reopened there, the second window continues from the streamed text. The
    // first one then refuses to overwrite it.
    let mut seen = second.load(id).unwrap();
    assert_eq!(seen.rows, t.rows);
    let next = seen.begin("user");
    seen.append("From the second window");
    second.write_rows(id, next, &seen.rows[next..]).unwrap();
    t.append(" and more");
    let error = first
        .append_stream_journal(id, &[(from, &t.rows[from..])], None)
        .unwrap_err();
    assert!(error.contains("changed in another window"), "{error}");
    assert_eq!(first.load(id).unwrap().rows, seen.rows);
}

#[test]
fn a_journal_that_cannot_be_written_falls_back_to_the_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, json!([{"id":"u","role":"user","text":"Original"}]));
    let mut t = store.load(id).unwrap();
    let from = t.begin("assistant");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    let read_only = |store: &Store, on: bool| {
        let conn = store.shared.as_ref().unwrap().extras_db.as_ref().unwrap();
        conn.execute_batch(if on {
            "PRAGMA query_only=ON"
        } else {
            "PRAGMA query_only=OFF"
        })
        .unwrap();
    };
    read_only(&store, true);
    t.append("Kept");
    store
        .append_stream_journal(id, &[(from, &t.rows[from..])], None)
        .unwrap();
    assert!(raw_history(&path, &source).contains("Kept"));
    read_only(&store, false);
    t.append(" twice");
    store
        .append_stream_journal(id, &[(from, &t.rows[from..])], None)
        .unwrap();
    assert!(!raw_history(&path, &source).contains("Kept twice"));
    assert_eq!(store.load(id).unwrap().rows, t.rows);

    // A published visual is read from the history by SQL while the turn runs.
    let at = t.begin("visual");
    t.append(r#"{"id":"v","title":"Chart"}"#);
    store
        .append_stream_journal(id, &[(at, &t.rows[at..])], None)
        .unwrap();
    assert!(raw_history(&path, &source).contains("Kept twice"));
    assert!(raw_history(&path, &source).contains("Chart"));
}

/// A power cut cannot be staged here. Losing a WAL's last commits is what it
/// does to a file that did not wait for the disk.
#[test]
fn a_turn_leaves_the_journal_only_for_a_history_that_waits_for_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let sync = |conn: &Connection| -> i64 {
        conn.query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap()
    };
    let mode = |conn: &Connection| -> String {
        conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap()
    };
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, streaming_history("正文"));
    let mut t = store.load(id).unwrap();
    // One ordinary save, then journaled ones, as a streaming turn makes them.
    for text in ["First", "Second", "Last words"] {
        let from = t.begin("assistant");
        t.append(text);
        store
            .append_stream_journal(id, &[(from, &t.rows[from..])], None)
            .unwrap();
    }
    assert!(journal_rows(&store, "session_stream_journal") > 0);
    drop(store);
    // A database that exists already, as every later launch finds it.
    let mut store = Store::open_monocode(&path).unwrap();
    assert_eq!(mode(&store.conn), "wal");
    assert_eq!(sync(&store.conn), 2);
    assert!(store.settle_stream_journal(id).unwrap());
    // Its only other copy is gone now.
    assert_eq!(journal_rows(&store, "session_stream_journal"), 0);
    assert!(raw_history(&path, &source).contains("Last words"));
}

#[test]
fn pooled_readers_never_wait_for_the_writer_and_see_its_commits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let sync = |conn: &Connection| -> i64 {
        conn.query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap()
    };
    // Neither file may lose a commit that the other has already relied on.
    assert_eq!(sync(&store.conn), 2, "the history is on disk");
    let sidecar = store.shared.as_ref().unwrap().extras_db.as_ref().unwrap();
    assert_eq!(sync(sidecar), 2, "receipts stay FULL");
    let (id, _) = saved(&store, json!([{"id":"u","role":"user","text":"Original"}]));
    store.save_setting("workspace", "first").unwrap();
    let pool = store.read_pool().unwrap();
    assert!(std::sync::Arc::ptr_eq(&pool, &store.read_pool().unwrap()));
    pool.read(|reader| {
        assert_eq!(reader.load(id)?.rows[0].text, "Original");
        assert_eq!(reader.setting("workspace")?.as_deref(), Some("first"));
        assert!(reader.title(id, "refused").is_err());
        Ok(())
    })
    .unwrap();

    // The writer is in the middle of a transaction on both databases.
    store.conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    store
        .conn
        .execute("UPDATE sessions SET title='Uncommitted'", [])
        .unwrap();
    let started = std::time::Instant::now();
    let worker = pool.clone();
    let title = std::thread::spawn(move || {
        worker.read(|reader| Ok(reader.session(id)?.map(|session| session.title)))
    })
    .join()
    .unwrap()
    .unwrap();
    assert_eq!(title.as_deref(), Some("Original title"));
    assert!(started.elapsed() < std::time::Duration::from_secs(4));
    store.conn.execute_batch("ROLLBACK").unwrap();

    // The same idle connection follows new sessions, settings and rows.
    let fresh = store.create("codex", "/project").unwrap().id;
    let mut t = Transcript::default();
    t.begin("user");
    t.append("Fresh");
    store.write_rows(fresh, 0, &t.rows).unwrap();
    store.save_setting("workspace", "second").unwrap();
    store
        .save_setting(&format!("started-by:{fresh}"), &id.to_string())
        .unwrap();
    pool.read(|reader| {
        assert_eq!(reader.load(fresh)?.rows, t.rows);
        assert_eq!(reader.session(fresh)?.map(|s| s.id), Some(fresh));
        assert_eq!(reader.setting("workspace")?.as_deref(), Some("second"));
        assert_eq!(reader.started_links()?[&fresh], id);
        assert!(reader.shared.as_ref().unwrap().extras.borrow().is_empty());
        Ok(())
    })
    .unwrap();
    pool.trim();
    assert!(pool.read(|reader| reader.load(id)).is_ok());
    assert!(
        Store::open_monocode(Path::new(":memory:"))
            .unwrap()
            .read_pool()
            .is_none()
    );
}

#[test]
fn a_pooled_reader_numbers_a_long_monos_rows_like_its_writer() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open_monocode(&dir.path().join("monocode.db")).unwrap();
    let (id, _, _) = indexed_mono(&mut store, 25);
    let mut view = store.load(id).unwrap();
    // Newer turns would move a window that is chosen only now.
    for turn in 0..5 {
        let from = view.begin("user");
        view.append(&format!("New question {turn}"));
        store.write_rows(id, from, &view.rows[from..]).unwrap();
    }
    let pool = store.read_pool().unwrap();
    let (rows, token) = pool
        .read(|reader| Ok((reader.load(id)?.rows, reader.history_token(id))))
        .unwrap();
    assert_eq!(rows, view.rows);
    assert_eq!(token, store.history_token(id));
}

#[test]
fn a_save_prepared_by_a_reader_is_stored_only_onto_the_history_it_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, streaming_history("旧"));
    let unrelated = store.create("codex", "/project").unwrap().id;
    let pool = store.read_pool().unwrap();
    let mut t = store.load(id).unwrap();
    // An early row, which no remembered tail covers.
    t.rows[1].text = "Edited early".into();
    let patches: [(usize, &[Row]); 1] = [(1, &t.rows[1..2])];
    let prepare = |store: &Store| {
        let ticket = store.history_ticket(id, &patches, None).unwrap().unwrap();
        pool.read(|reader| reader.prepare_history(&ticket, &patches, None))
    };
    let usage = Usage {
        used: 7,
        window: Some(9),
    };

    // Saves of other conversations in this app do not matter.
    let prepared = prepare(&store).unwrap();
    let mut other = Transcript::default();
    other.begin("user");
    other.append("Elsewhere");
    store.write_rows(unrelated, 0, &other.rows).unwrap();
    assert!(store.commit_history(prepared, Some(&usage)).unwrap());
    assert_eq!(store.load(id).unwrap().rows, t.rows);
    assert_eq!(store.context_usage(id).unwrap(), Some(usage));
    assert_eq!(store.shared_blocks(id).unwrap()[1]["future"]["kept"], 1);

    // This store saved the conversation itself in between.
    store.shared_forget_tail(id);
    let prepared = prepare(&store).unwrap();
    let from = t.rows.len();
    let mut longer = Transcript {
        rows: t.rows.clone(),
    };
    longer.begin("user");
    longer.append("In between");
    store.write_rows(id, from, &longer.rows[from..]).unwrap();
    assert!(!store.commit_history(prepared, None).unwrap());
    assert_eq!(store.load(id).unwrap().rows, longer.rows);

    // So did another window: storing and preparing are both refused.
    store.shared_forget_tail(id);
    let prepared = prepare(&store).unwrap();
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE sessions SET blocks_json=replace(blocks_json,'In between','Other text') WHERE id=?1",
            [&source],
        )
        .unwrap();
    assert!(!store.commit_history(prepared, None).unwrap());
    assert!(
        prepare(&store)
            .err()
            .unwrap()
            .contains("changed in another window")
    );
    assert!(store.write_row_patches(id, &patches, None, None).is_err());
    assert!(
        store
            .load(id)
            .unwrap()
            .rows
            .iter()
            .any(|row| row.text == "Other text")
    );
}

#[test]
fn loading_for_someone_else_never_moves_a_running_turns_revision() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, json!([{"id":"u","role":"user","text":"Original"}]));
    let mut t = store.load(id).unwrap();
    store.pin_history(id);
    let from = t.begin("assistant");
    t.append("One");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE sessions SET blocks_json=replace(blocks_json,'Original','External') WHERE id=?1",
            [&source],
        )
        .unwrap();
    // A phone opens the same conversation through the same store.
    assert_eq!(store.load(id).unwrap().rows[0].text, "External");
    t.append(" two");
    let error = store.write_rows(id, from, &t.rows[from..]).unwrap_err();
    assert!(error.contains("changed in another window"), "{error}");
    store.unpin_history(id);

    // Without a running turn, loading is how a view accepts the change.
    let t = store.load(id).unwrap();
    store.write_rows(id, from, &t.rows[from..]).unwrap();
}

#[test]
fn a_running_turns_receipt_is_saved_without_decoding_earlier_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, streaming_history("旧"));
    let mut t = store.load(id).unwrap();
    let from = t.begin("user");
    t.append("Question");
    let turn = t.begin("assistant");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    let info = crate::agent::TurnInfo {
        provider: "codex".into(),
        model: "Model".into(),
        duration_ms: 50,
        duration_known: true,
        ..Default::default()
    };
    // Same length, on this connection: only decoding would notice.
    let swap = |store: &Store, from: &str, to: &str| {
        let changed = store
            .conn
            .execute(
                "UPDATE sessions SET blocks_json=?2||substr(blocks_json,length(?2)+1)
                 WHERE id=?1 AND substr(blocks_json,1,length(?3))=?3",
                params![source, to, from],
            )
            .unwrap();
        assert_eq!(changed, 1);
    };
    swap(&store, "[{", "!!");
    assert!(store.load(id).is_err());
    store.save_turn_receipt(id, turn, info.clone()).unwrap();
    swap(&store, "!!", "[{");
    let blocks = store.shared_blocks(id).unwrap();
    assert_eq!(blocks[64]["durationMs"], 50);
    assert_eq!(blocks[64]["turnModel"]["name"], "Model");
    assert_eq!(blocks.len(), 66);
    assert_tail_matches(&store, id);

    // An earlier turn is outside the tail, and still saved.
    store.save_turn_receipt(id, 1, info).unwrap();
    let saved = store.agent_settings(id).unwrap().unwrap();
    assert_eq!(saved.turns[&1].duration_ms, 50);
    assert_eq!(saved.turns[&turn].duration_ms, 50);
    assert_eq!(store.shared_blocks(id).unwrap()[0]["durationMs"], 50);
    assert_eq!(store.load(id).unwrap().rows, t.rows);
}

#[test]
fn a_history_decoded_block_by_block_equals_one_decoded_whole() {
    let mut blocks = streaming_history("历史 \"引号\" \\ \n🙂");
    let list = blocks.as_array_mut().unwrap();
    list[0]["sentAt"] = json!(1_000);
    list[0]["startedAt"] = json!(1_000);
    list[0]["durationMs"] = json!(7);
    list[0]["turnModel"] = json!({"harness":"codex","name":"GPT","id":"gpt"});
    list[2]["sentAt"] = json!(1_005);
    list.push(json!({
        "id":"tool","role":"tool","text":"Run",
        "tool":{"kind":"bash","nativeInput":"{\"command\":\"echo \\u4f60\"}","detail":"out\n\u{1b}[0m",
            "ratio":1.5e300,"zero":-0.0,"big":u64::MAX},
    }));
    // Pretty-printed, as another program may have saved it.
    let raw = serde_json::to_string_pretty(&blocks).unwrap();
    let whole: Vec<Value> = parse(&raw).unwrap();
    let mut seen = Vec::new();
    visit_history(&raw, |block| {
        seen.push(block);
        Ok(true)
    })
    .unwrap();
    assert_eq!(seen, whole);

    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, source) = saved(&store, blocks);
    store
        .conn
        .execute(
            "UPDATE sessions SET blocks_json=?2 WHERE id=?1",
            params![source, raw],
        )
        .unwrap();
    assert_eq!(
        store.load(id).unwrap().rows,
        blocks::project(&whole).unwrap()
    );
    assert_eq!(
        store.shared.as_ref().unwrap().snapshots.borrow()[&id],
        HistoryRevision::of(&whole)
    );
    let turns = store.agent_settings(id).unwrap().unwrap().turns;
    assert_eq!(turns[&1].duration_ms, 7);
    assert_eq!(turns[&1].model, "GPT");
    assert_eq!(turns[&3].joined_turn, Some(1));
}

#[test]
fn a_block_by_block_read_stops_when_told_and_rejects_damaged_histories() {
    let mut seen = 0;
    // Nothing after the block it stops at is read.
    visit_history(r#"[{"id":1},{"id":2},{"id":3},oops"#, |_| {
        seen += 1;
        Ok(seen < 2)
    })
    .unwrap();
    assert_eq!(seen, 2);
    assert_eq!(
        visit_history("[1,2]", |_| Err("enough".into())).unwrap_err(),
        "enough"
    );
    visit_history(" [ ] ", |_| panic!("there is no block")).unwrap();
    for damaged in ["", "{}", "null", "[{}", "[{},]", "[{}] []", "[{\"a\":}]"] {
        assert!(parse::<Vec<Value>>(damaged).is_err());
        assert!(visit_history(damaged, |_| Ok(true)).is_err(), "{damaged}");
    }

    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, source) = saved(&store, json!([{"id":"a","role":"user","text":"kept"}]));
    store.load(id).unwrap();
    let revision = store.shared.as_ref().unwrap().snapshots.borrow()[&id];
    store
        .conn
        .execute(
            "UPDATE sessions SET blocks_json=?2 WHERE id=?1",
            params![source, r#"[{"id":"a","role":"user","text":"kept"}"#],
        )
        .unwrap();
    assert!(store.load(id).is_err());
    // A failed read never becomes the version later saves are compared with.
    assert_eq!(
        store.shared.as_ref().unwrap().snapshots.borrow()[&id],
        revision
    );
}

/// The rows a search finds in the saved history of its only conversation.
fn found(store: &Store, query: &str) -> Vec<usize> {
    store
        .search_sessions(query, Default::default())
        .unwrap()
        .0
        .into_iter()
        .filter_map(|hit| match hit.target {
            crate::search::Target::Message { row, .. } => Some(row),
            _ => None,
        })
        .collect()
}

#[test]
fn skipping_histories_by_their_text_never_loses_a_search_result() {
    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, source) = saved(&store, json!([]));
    let summary = store.session(id).unwrap().unwrap();
    let tool = |tool: Value| json!({"id":"t","role":"tool","text":"Run something","tool":tool});
    let samples = [
        json!({"id":"a","role":"user","text":"修复 搜索 bug，第一行\n第二行 \"引号\" C:\\new 🙂"}),
        json!({"id":"a","role":"assistant","text":"ΟΔΟΣ Straße İstanbul \u{212a}elvin É 1e3"}),
        json!({"id":"a","role":"plan","text":"Step one"}),
        json!({"id":"a","role":"tasks","text":"Plan","taskList":{"items":[{"text":"写测试","status":"completed"}]}}),
        tool(
            json!({"kind":"bash","nativeInput":"{\"command\":[\"cargo\",\"test\",\"--workspace\"]}"}),
        ),
        tool(json!({"kind":"bash","nativeInput":"{\"command\":\"cat src/he\\\"llo\\\".rs\"}"})),
        tool(json!({"kind":"bash","nativeInput":"{\"command\":\"bash -lc 'ma\\\\\\nke build'\"}"})),
        tool(
            json!({"kind":"bash","nativeInput":"{\"command\":\"echo \\u4f60\\u597d \\u0061bc\"}"}),
        ),
        tool(
            json!({"kind":"search","rawInput":{"pattern":"needle","limit":1e3},"detail":"a.rs:1"}),
        ),
        tool(json!({"kind":"read","preview":{"path":"/p/q.rs","startLine":12}})),
        tool(json!({"kind":"edit","preview":{"lines":[{"kind":"add","text":"let x = 1;"}]}})),
        tool(json!({"kind":"other","title":"spawn","rawOutput":{"ok":true,"list":[1,2]}})),
        tool(json!({"kind":"other","nativeName":"contextCompaction","status":"running"})),
        tool(
            json!({"kind":"other","nativeName":"mcp__monocode_app__app","nativeInput":"{\"action\":\"memory.add\"}"}),
        ),
        json!({"id":"a","role":"tool","text":"Agent","agentRun":{"nativeBrief":"Review code"},"tool":{"kind":"agent"}}),
    ];
    let queries = [
        "修复",
        "搜索 BUG",
        "第二行",
        "\"引号\"",
        "c:\\new",
        "🙂",
        "没有的字",
        "οδος",
        "ΟΔΟΣ",
        "strasse",
        "straße",
        "istanbul",
        "kelvin",
        "é",
        "1e3",
        "1000",
        "1000.0",
        "step",
        "写测试",
        "1 of",
        "complete",
        "tasks",
        "cargo test",
        "cargo-test",
        "hello",
        "he\"llo",
        "read",
        "make",
        "build",
        "你好",
        "abc",
        "needle",
        "find",
        "startline",
        "12",
        "q.rs",
        "/p/",
        "+ let",
        "let x",
        "[1,2]",
        "spawn",
        "compacting",
        "context…",
        "remembered",
        "that",
        "agent",
        "review code",
        "subagent",
        "missing",
        "run",
        "workspace",
        "true",
        "command",
    ];
    for block in &samples {
        store
            .conn
            .execute(
                "UPDATE sessions SET blocks_json=?2 WHERE id=?1",
                params![source, json!([block]).to_string()],
            )
            .unwrap();
        let rows = blocks::project(std::slice::from_ref(block)).unwrap();
        for query in queries {
            let whole = crate::search::messages(
                &summary,
                &rows,
                query,
                &std::sync::atomic::AtomicBool::new(false),
            );
            let whole: Vec<_> = whole
                .into_iter()
                .filter_map(|hit| match hit.target {
                    crate::search::Target::Message { row, .. } => Some(row),
                    _ => None,
                })
                .collect();
            assert_eq!(found(&store, query), whole, "{query} in {block}");
        }
    }
}

#[test]
fn a_search_that_almost_matches_everywhere_stays_cheap_and_can_be_cancelled() {
    use std::sync::{atomic::AtomicBool, Arc};
    let running = AtomicBool::new(false);
    let near = "a".repeat(2 << 20);
    // The pasted query of the report. It used to take billions of steps.
    let query = format!("{}b", "a".repeat(4095));
    let required = Required::by(&query);
    assert_eq!(required.0, ["a".repeat(32)]);
    // Many words are no way around that either.
    let many: String = (0..1_000).map(|i| format!("x{i}y ")).collect();
    assert_eq!(Required::by(&many).0.len(), Required::WORDS);
    assert_eq!(Required::by("same same SAME").0, ["same"]);
    // Cut between letters, never inside one.
    assert_eq!(Required::by(&"写".repeat(40)).0, ["写".repeat(10)]);

    // The worst case for what is left: every start fails at its last letter.
    let worst = format!("{}b", "a".repeat(31));
    let steps = |raw: &str| {
        let mut left = Required::BUDGET;
        let found = Required::mentions(raw.as_bytes(), worst.as_bytes(), &mut left, &running);
        (found, Required::BUDGET - left)
    };
    let (found_near, spent) = steps(&near);
    assert_eq!(found_near, Some(false));
    assert!(spent <= near.len() * Required::WORD_BYTES, "{spent}");
    // Over the budget it gives up, which is not the same as no match.
    assert_eq!(steps(&near.repeat(4)).0, None);
    assert!(Required::by(&worst).met_by(&near.repeat(4), &running));
    let cancelled = AtomicBool::new(true);
    let mut left = Required::BUDGET;
    assert_eq!(
        Required::mentions(near.as_bytes(), worst.as_bytes(), &mut left, &cancelled),
        None
    );
    assert_eq!(left, Required::BUDGET, "nothing was compared");

    let store = Store::open_monocode(Path::new(":memory:")).unwrap();
    let (id, _) = saved(
        &store,
        json!([
            {"id":"u","role":"user","text":"Encode it"},
            {"id":"a","role":"assistant","text":near.repeat(4)},
            {"id":"b","role":"assistant","text":format!("Here: {worst}")},
            {"id":"c","role":"assistant","text":format!("Here: {query}")},
        ]),
    );
    assert!(store.session(id).unwrap().is_some());
    // Search targets are absolute transcript rows. The preceding 8 MiB
    // ASCII message occupies many rows even though it is a single block.
    let first = 1 + (near.len() * 4).div_ceil(crate::transcript::ROW_BYTES);
    let rows = store.load(id).unwrap().rows;
    assert!(rows[first].first && rows[first + 1].first);
    assert_eq!(rows[first].text, format!("Here: {worst}"));
    let last: String = rows[first + 1..]
        .iter()
        .map(|row| row.text.as_str())
        .collect();
    assert_eq!(last, format!("Here: {query}"));
    assert_eq!(found(&store, &worst), [first, first + 1]);
    assert_eq!(found(&store, &query), [first + 1]);
    assert!(found(&store, &format!("{}c", "a".repeat(31))).is_empty());
    let (hits, truncated) = store
        .search_sessions(&query, Arc::new(AtomicBool::new(true)))
        .unwrap();
    assert!(hits.is_empty() && !truncated);
}

#[test]
fn a_search_reads_only_histories_that_can_match_and_sees_a_running_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, streaming_history("正文"));
    let mut t = store.load(id).unwrap();
    let from = t.begin("user");
    t.append("Question");
    t.begin("assistant");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    let at = t.append("only in the journal: 尾部独有");
    store
        .append_stream_journal(id, &[(at, &t.rows[at..])], None)
        .unwrap();
    assert!(!raw_history(&path, &source).contains("尾部独有"));
    assert_eq!(found(&store, "尾部独有"), [from + 1]);
    let reader = store.search_reader().unwrap().unwrap();
    assert_eq!(found(&reader, "尾部独有"), [from + 1]);
    drop(reader);
    assert!(store.settle_stream_journal(id).unwrap());
    assert_eq!(found(&store, "尾部独有"), [from + 1]);

    // Decoding this text would fail, and the search with it.
    store
        .conn
        .execute(
            "UPDATE sessions SET blocks_json='[{\"text\":\"broken' WHERE id=?1",
            [&source],
        )
        .unwrap();
    assert!(found(&store, "unrelated 词语").is_empty());
    assert!(store.search_sessions("broken", Default::default()).is_err());
}

fn queued(id: &str, text: &str) -> crate::follow_up::Message {
    crate::follow_up::Message {
        id: id.into(),
        text: text.into(),
        ..Default::default()
    }
}
/// The queue the desktop app and older versions read.
fn raw_queue(path: &Path, source: &str) -> Vec<Value> {
    let raw: String = Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT queued_messages_json FROM sessions WHERE id=?1",
            [source],
            |r| r.get(0),
        )
        .unwrap();
    parse(&raw).unwrap()
}
fn queued_ids(store: &Store, id: i64) -> Vec<String> {
    let state = store.follow_ups(id).unwrap();
    state.messages.into_iter().map(|m| m.id).collect()
}

#[test]
fn queue_changes_never_rewrite_a_long_history_and_join_its_next_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, streaming_history(&"历史".repeat(5_000)));
    // As the desktop app left it, with a field this version does not know.
    store
        .shared_patch(
            id,
            &[(
                "queued_messages_json",
                json!(r#"[{"id":"desktop","text":"First","futureQueue":true}]"#),
            )],
        )
        .unwrap();
    let mut t = store.load(id).unwrap();
    let mut state = store.follow_ups(id).unwrap();
    store
        .conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    let before = raw_history(&path, &source);
    for i in 0..10 {
        // Queue, reorder, withdraw, pause.
        state.messages.push(queued(&format!("q{i}"), "排队 🙂"));
        state.messages.rotate_left(1);
        if i % 3 == 2 {
            state.messages.retain(|m| m.id != format!("q{i}"));
        }
        state.paused = i % 2 == 0;
        state.revision += 1;
        store.save_follow_ups(id, &state).unwrap();
    }
    let wal = std::fs::metadata(dir.path().join("monocode.db-wal")).unwrap();
    assert_eq!(wal.len(), 0, "the desktop database was written");
    assert_eq!(raw_history(&path, &source), before);
    assert_eq!(raw_queue(&path, &source).len(), 1);

    // It is durable, and a reader sees it too.
    let mut expected: Vec<_> = state.messages.iter().map(|m| m.id.clone()).collect();
    assert_eq!(expected.len(), 8);
    drop(store);
    let reader = Store::read_monocode(&path).unwrap();
    assert_eq!(queued_ids(&reader, id), expected);
    drop(reader);
    store = Store::open_monocode(&path).unwrap();
    let reopened = store.follow_ups(id).unwrap();
    assert_eq!(reopened.revision, state.revision);
    assert_eq!(queued_ids(&store, id), expected);

    // Sending one saves the history, so the desktop's copy catches up.
    store.load(id).unwrap();
    let sent = expected.pop().unwrap();
    assert_ne!(sent, "desktop");
    let from = t.begin("user");
    t.append("排队 🙂");
    store
        .write_rows_with_message(id, from, &t.rows[from..], Some(sent.as_str()))
        .unwrap();
    let raw = raw_queue(&path, &source);
    let ids: Vec<_> = raw.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, expected);
    assert!(
        raw.iter()
            .any(|m| m["id"] == "desktop" && m["futureQueue"] == true)
    );
    assert_eq!(queued_ids(&store, id), expected);

    // So does an ordinary save, and an explicit export of an idle one.
    for export in [false, true] {
        let mut state = store.follow_ups(id).unwrap();
        state.messages.pop();
        state.revision += 1;
        store.save_follow_ups(id, &state).unwrap();
        assert_eq!(
            raw_queue(&path, &source).len(),
            state.messages.len() + 1,
            "{export}"
        );
        if export {
            assert!(store.export_follow_ups(id).unwrap());
            assert!(!store.export_follow_ups(id).unwrap());
        } else {
            let from = t.begin("assistant");
            t.append("Answer");
            store.write_rows(id, from, &t.rows[from..]).unwrap();
        }
        assert_eq!(raw_queue(&path, &source).len(), state.messages.len());
        assert_eq!(queued_ids(&store, id).len(), state.messages.len());
    }
    store.delete(id).unwrap();
    assert_eq!(journal_rows(&store, "session_follow_up"), 0);
}

#[test]
fn a_queue_its_draft_and_their_revision_are_saved_together_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(
        &store,
        json!([
            {"id":"u","role":"user","text":"Sent"},
            {"id":"old","role":"user","text":"Old draft","draft":true,"futureDraft":1},
        ]),
    );
    let mut state = store.follow_ups(id).unwrap();
    assert_eq!(state.draft.as_ref().unwrap().id, "old");
    state.revision += 1;
    store.save_follow_ups(id, &state).unwrap();
    let before = raw_history(&path, &source);

    let conn = store.shared.as_ref().unwrap().extras_db.as_ref().unwrap();
    conn.execute_batch(
        "CREATE TEMP TRIGGER reject BEFORE UPDATE ON session_follow_up
         BEGIN SELECT RAISE(ABORT,'sidecar failure'); END;",
    )
    .unwrap();
    let mut next = state.clone();
    next.revision += 1;
    next.messages.push(queued("q", "Next"));
    next.draft = Some(queued("new", "New draft"));
    next.draft.as_mut().unwrap().at = 1;
    assert!(
        store
            .save_follow_ups(id, &next)
            .unwrap_err()
            .contains("sidecar failure")
    );
    // Neither copy changed, and the same view can try again.
    assert_eq!(raw_history(&path, &source), before);
    assert!(raw_queue(&path, &source).is_empty());
    conn.execute_batch("DROP TRIGGER reject").unwrap();
    let kept = store.follow_ups(id).unwrap();
    assert_eq!(kept.revision, state.revision);
    assert_eq!(kept.draft.unwrap().id, "old");

    // The desktop's copy fails after the commit: nothing is lost or undone.
    store
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER reject BEFORE UPDATE ON sessions
             BEGIN SELECT RAISE(ABORT,'desktop failure'); END;",
        )
        .unwrap();
    store.save_follow_ups(id, &next).unwrap();
    assert_eq!(raw_history(&path, &source), before);
    let recovered = store.follow_ups(id).unwrap();
    assert_eq!(recovered.revision, next.revision);
    assert_eq!(recovered.messages[0].text, "Next");
    assert_eq!(recovered.draft.unwrap().text, "New draft");
    assert!(store.edit_queue_empty(id).is_err());
    store.conn.execute_batch("DROP TRIGGER reject").unwrap();

    // The next save brings it along.
    next.revision += 1;
    store.save_follow_ups(id, &next).unwrap();
    assert_eq!(raw_queue(&path, &source)[0]["id"], "q");
    let blocks: Vec<Value> = parse(&raw_history(&path, &source)).unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[1]["text"], "New draft");
    // An older save that finishes late changes nothing.
    store.save_follow_ups(id, &state).unwrap();
    assert_eq!(store.follow_ups(id).unwrap().revision, next.revision);
}

#[test]
fn queues_changed_by_two_programs_keep_what_each_added_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, streaming_history(&"历史".repeat(5_000)));
    let set = |queue: Value| {
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE sessions SET queued_messages_json=?2 WHERE id=?1",
                params![source, queue.to_string()],
            )
            .unwrap();
    };
    set(json!([{"id":"a","text":"a"},{"id":"b","text":"b"},{"id":"c","text":"c"}]));
    let mut state = store.follow_ups(id).unwrap();
    state.messages.retain(|m| m.id != "b");
    state.messages[0].text = "a, edited here".into();
    state.messages.push(queued("here", "added here"));
    state.revision += 1;
    store.save_follow_ups(id, &state).unwrap();
    // The desktop app still shows the first queue.
    set(json!([
        {"id":"a","text":"a"},{"id":"b","text":"b"},{"id":"there","text":"added there"},
    ]));
    state.revision += 1;
    assert!(
        store
            .save_follow_ups(id, &state)
            .unwrap_err()
            .contains("queue changed")
    );
    let mut merged = store.follow_ups(id).unwrap();
    let texts: Vec<_> = merged.messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["a, edited here", "added there", "added here"]);
    merged.revision += 1;
    store.save_follow_ups(id, &merged).unwrap();
    assert_eq!(queued_ids(&store, id), ["a", "there", "here"]);

    // Two windows of this version guard each other the same way.
    let other = Store::open_monocode(&path).unwrap();
    let mut theirs = other.follow_ups(id).unwrap();
    theirs.messages.pop();
    theirs.revision += 1;
    other.save_follow_ups(id, &theirs).unwrap();
    merged.revision += 1;
    assert!(store.save_follow_ups(id, &merged).is_err());
    assert_eq!(queued_ids(&store, id), ["a", "there"]);
}

/// What 1.0.26 and the desktop app do to a queue: they know only their column.
fn set_raw_queue(path: &Path, source: &str, queue: Value) {
    let changed = Connection::open(path)
        .unwrap()
        .execute(
            "UPDATE sessions SET queued_messages_json=?2 WHERE id=?1",
            params![source, queue.to_string()],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

#[test]
fn a_message_withdrawn_by_an_older_version_never_comes_back() {
    let long = streaming_history(&"历史".repeat(5_000));
    // Every way the desktop's copy can catch up with ours.
    for (how, history) in [
        ("at once", json!([{"id":"u","role":"user","text":"Hi"}])),
        ("at exit", long.clone()),
        ("with the history", long.clone()),
        ("with a settled turn", long),
    ] {
        for replacement in [json!([]), json!([{"id":"r","text":"Instead"}])] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("monocode.db");
            let mut store = Store::open_monocode(&path).unwrap();
            let (id, source) = saved(&store, history.clone());
            let mut t = store.load(id).unwrap();
            let from = t.begin("assistant");
            t.append("Working");
            store.write_rows(id, from, &t.rows[from..]).unwrap();
            if how == "with a settled turn" {
                let at = t.append(" on it");
                store
                    .append_stream_journal(id, &[(at, &t.rows[at..])], None)
                    .unwrap();
                assert!(journal_rows(&store, "session_stream_heads") > 0);
            }
            let mut state = store.follow_ups(id).unwrap();
            state.messages.push(queued("q", "Withdrawn later"));
            state.revision += 1;
            store.save_follow_ups(id, &state).unwrap();
            match how {
                "at once" => {}
                "at exit" => assert!(store.export_follow_ups(id).unwrap()),
                "with the history" => {
                    let from = t.begin("assistant");
                    t.append("Done");
                    store.write_rows(id, from, &t.rows[from..]).unwrap();
                }
                _ => assert!(store.settle_stream_journal(id).unwrap()),
            }
            assert_eq!(raw_queue(&path, &source).len(), 1, "{how}");
            drop(store);
            set_raw_queue(&path, &source, replacement.clone());

            let store = Store::open_monocode(&path).unwrap();
            let expected: Vec<_> = replacement
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(queued_ids(&store, id), expected, "{how}");
            // Nor does the next save bring it back.
            let mut state = store.follow_ups(id).unwrap();
            state.revision += 1;
            store.save_follow_ups(id, &state).unwrap();
            store.export_follow_ups(id).unwrap();
            assert_eq!(raw_queue(&path, &source).len(), expected.len(), "{how}");
        }
    }
}

#[test]
fn a_crash_between_the_two_copies_of_a_queue_is_made_up_for_by_the_next_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, json!([{"id":"u","role":"user","text":"Hi"}]));
    let mut state = store.follow_ups(id).unwrap();
    state.messages.push(queued("q", "Withdrawn later"));
    state.revision += 1;
    // The desktop's copy is committed; noting that is not.
    let conn = store.shared.as_ref().unwrap().extras_db.as_ref().unwrap();
    conn.execute_batch(
        "CREATE TEMP TRIGGER crash BEFORE UPDATE OF shared_json ON session_follow_up
         BEGIN SELECT RAISE(ABORT,'gone'); END;",
    )
    .unwrap();
    store.save_follow_ups(id, &state).unwrap();
    assert_eq!(raw_queue(&path, &source).len(), 1);
    let base = |store: &Store| store.shared_queue_record(id).unwrap().unwrap().shared;
    assert_eq!(base(&store), "[]");
    drop(store);

    // A reader repairs nothing, a load by the app does.
    let reader = Store::read_monocode(&path).unwrap();
    assert_eq!(queued_ids(&reader, id), ["q"]);
    assert_eq!(base(&reader), "[]");
    let store = Store::open_monocode(&path).unwrap();
    assert_eq!(queued_ids(&store, id), ["q"]);
    assert_ne!(base(&store), "[]");
    drop(store);
    set_raw_queue(&path, &source, json!([]));
    let store = Store::open_monocode(&path).unwrap();
    assert!(queued_ids(&store, id).is_empty());
}

#[test]
fn a_draft_the_history_refused_is_written_at_exit_or_reported() {
    for text in ["旧".to_owned(), "历史".repeat(5_000)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("monocode.db");
        let mut store = Store::open_monocode(&path).unwrap();
        let (id, source) = saved(&store, streaming_history(&text));
        let t = store.load(id).unwrap();
        let mut state = store.follow_ups(id).unwrap();
        // The disk is full for the history, not for the smaller sidecar.
        store
            .conn
            .execute_batch(
                "CREATE TEMP TRIGGER no_space BEFORE UPDATE OF blocks_json ON sessions
                 BEGIN SELECT RAISE(ABORT,'disk is full'); END;",
            )
            .unwrap();
        state.messages.push(queued("q", "Next"));
        state.draft = Some(queued("d", "Unsent"));
        state.draft.as_mut().unwrap().at = t.rows.len();
        state.revision += 1;
        store.save_follow_ups(id, &state).unwrap();
        let behind = |store: &Store| store.shared_queue_record(id).unwrap().unwrap().draft_behind;
        assert!(behind(&store));

        // Still full: the caller is told, and only the draft stays behind.
        for _ in 0..2 {
            let error = store.export_follow_ups(id).unwrap_err();
            assert!(error.contains("disk is full"), "{error}");
        }
        assert!(behind(&store));
        assert_eq!(raw_queue(&path, &source).len(), 1);
        assert!(!raw_history(&path, &source).contains("Unsent"));
        assert_eq!(store.follow_ups(id).unwrap().draft.unwrap().text, "Unsent");

        // Space again, and no further edit before quitting.
        store.conn.execute_batch("DROP TRIGGER no_space").unwrap();
        assert!(!store.settle_stream_journal(id).unwrap());
        assert!(store.export_follow_ups(id).unwrap());
        assert!(!behind(&store));
        assert!(!store.export_follow_ups(id).unwrap());
        // An older version reads its own columns only.
        let blocks: Vec<Value> = parse(&raw_history(&path, &source)).unwrap();
        assert_eq!(blocks.len(), 65);
        assert_eq!(blocks[64]["text"], "Unsent");
        assert_eq!(blocks[64]["draft"], true);
        assert_eq!(blocks[0]["future"]["kept"], 0);
        let listed: bool = store
            .conn
            .query_row("SELECT is_draft FROM sessions", [], |r| r.get(0))
            .unwrap();
        assert!(listed);

        // This view goes on without a conflict with its own export.
        state.draft.as_mut().unwrap().text = "Unsent, edited".into();
        state.revision += 1;
        store.save_follow_ups(id, &state).unwrap();
        assert!(raw_history(&path, &source).contains("Unsent, edited"));
    }
}

#[test]
fn an_exported_draft_never_lands_on_a_history_changed_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, json!([{"id":"u","role":"user","text":"Hi"}]));
    store.load(id).unwrap();
    let mut state = store.follow_ups(id).unwrap();
    store
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER no_space BEFORE UPDATE ON sessions
             BEGIN SELECT RAISE(ABORT,'disk is full'); END;",
        )
        .unwrap();
    state.draft = Some(queued("d", "Unsent"));
    state.revision += 1;
    store.save_follow_ups(id, &state).unwrap();
    store.conn.execute_batch("DROP TRIGGER no_space").unwrap();
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE sessions SET blocks_json=replace(blocks_json,'Hi','Edited elsewhere')",
            [],
        )
        .unwrap();
    let error = store.export_follow_ups(id).unwrap_err();
    assert!(error.contains("another window"), "{error}");
    assert!(!raw_history(&path, &source).contains("Unsent"));
    assert_eq!(store.follow_ups(id).unwrap().draft.unwrap().text, "Unsent");
    // Once the change has been seen, the draft joins it.
    store.load(id).unwrap();
    assert!(store.export_follow_ups(id).unwrap());
    let raw = raw_history(&path, &source);
    assert!(raw.contains("Unsent") && raw.contains("Edited elsewhere"));
}

#[test]
fn a_draft_saved_after_another_windows_two_saves_is_refused_not_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let a = Store::open_monocode(&path).unwrap();
    let (id, _) = saved(&a, streaming_history(&"历史".repeat(5_000)));
    let mut state = a.follow_ups(id).unwrap();
    for _ in 0..10 {
        state.revision += 1;
        a.save_follow_ups(id, &state).unwrap();
    }
    let b = Store::open_monocode(&path).unwrap();
    b.load(id).unwrap();
    let mut mine = b.follow_ups(id).unwrap();
    assert_eq!(mine.revision, 10);
    for text in ["one", "two"] {
        state.messages.push(queued(text, text));
        state.revision += 1;
        a.save_follow_ups(id, &state).unwrap();
    }
    mine.revision += 1;
    mine.draft = Some(queued("draft", "Only here"));
    // Not even once its own count has caught up with the other window's.
    for _ in 0..3 {
        let error = b.save_follow_ups(id, &mine).unwrap_err();
        assert!(error.contains("another window"), "{error}");
        mine.revision += 1;
    }
    assert_eq!(queued_ids(&a, id), ["one", "two"]);
    assert_eq!(a.follow_ups(id).unwrap().revision, 12);
    // Reopened, the same draft is saved beside the other window's queue.
    let mut fresh = b.follow_ups(id).unwrap();
    assert!(fresh.draft.is_none());
    fresh.draft = mine.draft;
    fresh.revision += 1;
    b.save_follow_ups(id, &fresh).unwrap();
    let all = b.follow_ups(id).unwrap();
    assert_eq!(all.draft.unwrap().text, "Only here");
    assert_eq!(all.messages.len(), 2);

    // A window that only paused, and so left the queue as it was, counts too.
    a.load(id).unwrap();
    let mut theirs = a.follow_ups(id).unwrap();
    fresh.revision += 1;
    fresh.paused = !fresh.paused;
    b.save_follow_ups(id, &fresh).unwrap();
    theirs.revision += 2;
    assert!(a.save_follow_ups(id, &theirs).is_err());

    // One window's own saves can still finish in any order.
    let older = fresh.clone();
    for _ in 0..2 {
        fresh.revision += 1;
    }
    fresh.messages.pop();
    b.save_follow_ups(id, &fresh).unwrap();
    b.save_follow_ups(id, &older).unwrap();
    assert_eq!(queued_ids(&b, id), ["one"]);
    assert_eq!(b.follow_ups(id).unwrap().revision, fresh.revision);
}

#[test]
fn a_finished_save_never_marks_another_windows_newer_draft_as_exported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let a = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&a, json!([{"id":"u","role":"user","text":"Hi"}]));
    let mut first = a.follow_ups(id).unwrap();
    first.revision += 1;
    first.draft = Some(queued("x", "Draft X"));
    first.draft.as_mut().unwrap().at = 1;
    // Window A has committed both copies and is about to note it.
    let conn = a.shared.as_ref().unwrap().extras_db.as_ref().unwrap();
    conn.execute_batch(
        "CREATE TEMP TRIGGER pause BEFORE UPDATE OF draft_behind ON session_follow_up
         BEGIN SELECT RAISE(ABORT,'paused'); END;",
    )
    .unwrap();
    a.save_follow_ups(id, &first).unwrap();
    conn.execute_batch("DROP TRIGGER pause").unwrap();
    assert!(raw_history(&path, &source).contains("Draft X"));
    let row = |store: &Store| -> (String, String) {
        let conn = store.shared.as_ref().unwrap().extras_db.as_ref().unwrap();
        conn.query_row(
            "SELECT state_json,queue_json FROM session_follow_up WHERE session_id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };
    let (state, queue) = row(&a);

    // Window B writes a newer draft, and dies before the desktop's copy.
    let b = Store::open_monocode(&path).unwrap();
    b.load(id).unwrap();
    let mut second = b.follow_ups(id).unwrap();
    second.revision += 1;
    second.draft.as_mut().unwrap().text = "Draft Y".into();
    b.conn
        .execute_batch(
            "CREATE TEMP TRIGGER die BEFORE UPDATE ON sessions
             BEGIN SELECT RAISE(ABORT,'killed'); END;",
        )
        .unwrap();
    b.save_follow_ups(id, &second).unwrap();
    assert!(b.shared_queue_record(id).unwrap().unwrap().draft_behind);
    assert_eq!(row(&b).1, queue, "both saved the same queue");

    // Window A goes on.
    a.shared_follow_ups_exported(id, first.revision, (state.as_str(), queue.as_str()), &queue)
        .unwrap();
    drop((a, b));
    let store = Store::open_monocode(&path).unwrap();
    assert!(store.shared_queue_record(id).unwrap().unwrap().draft_behind);
    assert_eq!(store.follow_ups(id).unwrap().draft.unwrap().text, "Draft Y");
    assert!(raw_history(&path, &source).contains("Draft X"));
}

#[test]
fn deleting_a_conversation_leaves_none_of_its_settings_or_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, json!([{"id":"u","role":"user","text":"Hi"}]));
    // A handle that starts with the same digits belongs to someone else.
    let other = id * 10;
    let keys = |id: i64| {
        [
            format!("btw:{id}"),
            format!("mono-context:{id}"),
            format!("agent:{id}"),
            format!("started-by:{id}"),
            format!("mono-app-receipt:{id}:abc"),
            format!("operator-app-receipt:{id}:abc"),
            format!("visual-discovery:{id}:codex:default"),
        ]
    };
    for key in keys(id).iter().chain(&keys(other)) {
        store.save_setting(key, "1").unwrap();
    }
    store.save_setting("workspace", "tabs").unwrap();

    // A deletion that fails keeps everything, now and at the next start.
    store
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER reject BEFORE DELETE ON sessions
             BEGIN SELECT RAISE(ABORT,'busy'); END;",
        )
        .unwrap();
    assert!(store.delete(id).is_err());
    assert!(store.shared_pending_cleanup(i64::MAX).unwrap().is_empty());
    for key in keys(id) {
        assert!(store.setting(&key).unwrap().is_some(), "{key}");
    }
    store.conn.execute_batch("DROP TRIGGER reject").unwrap();

    // A crash right after the deletion itself is made up for.
    store.shared_queue_cleanup(id, &source).unwrap();
    store
        .conn
        .execute("DELETE FROM sessions WHERE id=?1", [&source])
        .unwrap();
    drop(store);
    let store = Store::open_monocode(&path).unwrap();
    assert!(store.setting(&format!("btw:{id}")).unwrap().is_some());
    store.sweep_thread_dirs().unwrap();
    for key in keys(id) {
        assert!(store.setting(&key).unwrap().is_none(), "{key}");
    }
    for key in keys(other) {
        assert!(store.setting(&key).unwrap().is_some(), "{key}");
    }
    assert_eq!(store.setting("workspace").unwrap().unwrap(), "tabs");
    assert_eq!(journal_rows(&store, "session_cleanup"), 0);
}

#[test]
fn a_conversation_is_deleted_only_once_its_remains_are_noted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, source) = saved(&store, json!([{"id":"u","role":"user","text":"Hi"}]));
    let mut state = store.follow_ups(id).unwrap();
    state.messages.push(queued("q", "Next"));
    state.revision += 1;
    store.save_follow_ups(id, &state).unwrap();
    store.save_setting(&format!("btw:{id}"), "1").unwrap();
    // Another window keeps writing to the sidecar; the history is free.
    let sidecar = dir.path().join("monocode.db.gpui.sqlite3");
    let other = Connection::open(&sidecar).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let conn = store.shared.as_ref().unwrap().extras_db.as_ref().unwrap();
    conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    let error = store.delete(id).unwrap_err();
    assert!(error.contains("Try again"), "{error}");
    assert!(error.contains("locked"), "{error}");
    assert_eq!(store.load(id).unwrap().rows[0].text, "Hi");
    assert_eq!(queued_ids(&store, id), ["q"]);
    assert!(raw_history(&path, &source).contains("Hi"));
    other.execute_batch("ROLLBACK").unwrap();

    // The note is written, and then the rest of the sidecar cannot be.
    let conn = store.shared.as_ref().unwrap().extras_db.as_ref().unwrap();
    conn.execute_batch(
        "CREATE TEMP TRIGGER no_space BEFORE DELETE ON session_follow_up
         BEGIN SELECT RAISE(ABORT,'disk is full'); END;",
    )
    .unwrap();
    store.delete(id).unwrap();
    assert!(store.session(id).unwrap().is_none());
    assert_eq!(journal_rows(&store, "session_follow_up"), 1);
    assert_eq!(journal_rows(&store, "session_cleanup"), 1);
    drop(store);
    let store = Store::open_monocode(&path).unwrap();
    store.sweep_thread_dirs().unwrap();
    assert_eq!(journal_rows(&store, "session_follow_up"), 0);
    assert_eq!(journal_rows(&store, "session_cleanup"), 0);
    assert!(store.setting(&format!("btw:{id}")).unwrap().is_none());
}

#[test]
fn new_databases_return_unused_pages_a_few_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let pragma = |conn: &Connection, name: &str| -> i64 {
        conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
            .unwrap()
    };
    let side = |store: &Store| -> i64 {
        let conn = store.shared.as_ref().unwrap().extras_db.as_ref().unwrap();
        pragma(conn, "auto_vacuum")
    };
    assert_eq!(pragma(&store.conn, "auto_vacuum"), 2);
    assert_eq!(side(&store), 2);
    let (id, _) = saved(&store, streaming_history(&"历史".repeat(5_000)));
    let kept = store.create("codex", "/project").unwrap().id;
    store.delete(id).unwrap();
    let free = pragma(&store.conn, "freelist_count");
    let pages = pragma(&store.conn, "page_count");
    assert!(free > 100, "{free}");
    assert_eq!(store.incremental_vacuum(0).unwrap(), 0);
    assert_eq!(store.incremental_vacuum(10).unwrap(), 10);
    assert_eq!(pragma(&store.conn, "freelist_count"), free - 10);
    assert!(pragma(&store.conn, "page_count") <= pages - 10);
    assert!(store.incremental_vacuum(u32::MAX).unwrap() as i64 >= free - 10);
    assert_eq!(pragma(&store.conn, "freelist_count"), 0);
    assert!(store.session(kept).unwrap().is_some());
    let intact: String = store
        .conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(intact, "ok");
}

#[test]
fn an_existing_database_is_neither_converted_nor_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch(include_str!("../shared_schema.sql"))
        .unwrap();
    let mut store = Store::open_monocode(&path).unwrap();
    let (id, _) = saved(&store, streaming_history("正文"));
    store.delete(id).unwrap();
    let mode: i64 = store
        .conn
        .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, 0);
    assert_eq!(store.incremental_vacuum(1_000).unwrap(), 0);
}

#[test]
fn a_long_history_is_copied_out_in_pieces_and_reads_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monocode.db");
    let mut store = Store::open_monocode(&path).unwrap();
    let source = "existing-session-uuid";
    let copied = |store: &Store| super::tail::long_history(&store.conn, source);
    assert!(copied(&store).is_none(), "no such conversation");
    // Characters of three bytes, so that pieces end inside some of them.
    let blocks = streaming_history(&"历史".repeat(4_000));
    let (id, _) = saved(&store, blocks);
    let raw = raw_history(&path, source);
    assert!(raw.len() > 1024 * 1024 && raw.len() % (64 * 1024) != 0);
    assert_eq!(copied(&store).as_deref(), Some(raw.as_str()));
    assert!(store.conn.is_autocommit(), "the snapshot is let go");

    // Also inside a save, which sees what it has written itself.
    let tx = store.conn.unchecked_transaction().unwrap();
    tx.execute(
        "UPDATE sessions SET blocks_json=replace(blocks_json,'63 历','63 新历') WHERE id=?1",
        [source],
    )
    .unwrap();
    assert!(copied(&store).unwrap().contains("63 新历"));
    assert!(!store.conn.is_autocommit());
    tx.rollback().unwrap();

    // Loading decodes that text, and a turn streamed since still continues it.
    let mut t = store.load(id).unwrap();
    let stored = t
        .rows
        .iter()
        .map(|row| row.text.as_str())
        .collect::<String>();
    assert_eq!(stored.matches("历史").count(), 64 * 4_000);
    let from = t.begin("user");
    t.append("接着说");
    t.begin("assistant");
    store.write_rows(id, from, &t.rows[from..]).unwrap();
    let at = t.append("回答");
    store
        .append_stream_journal(id, &[(at, &t.rows[at..])], None)
        .unwrap();
    assert_eq!(journal_rows(&store, "session_stream_journal"), 1);
    let pool = store.read_pool().unwrap();
    assert_eq!(pool.read(|reader| reader.load(id)).unwrap().rows, t.rows);
    store.settle_stream_journal(id).unwrap();
    assert_eq!(store.load(id).unwrap().rows, t.rows);

    // A column that is not text, and a short one, are left to the query.
    for value in ["CAST(blocks_json AS BLOB)", "'[]'"] {
        store
            .conn
            .execute(&format!("UPDATE sessions SET blocks_json={value}"), [])
            .unwrap();
        assert!(copied(&store).is_none(), "{value}");
    }
}
