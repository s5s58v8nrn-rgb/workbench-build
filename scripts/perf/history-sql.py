#!/usr/bin/env python3
"""Isolated SQLite portion of PendingSave; no application, network or real DB.

python3 scripts/perf/history-sql.py --mode both
Times exclude Rust JSON/projection, UI and providers. Run each variant with
identical pre-encoded blobs. The queue case accepts the first of two messages.
"""
import argparse
import json
import math
from pathlib import Path
import sqlite3
import statistics
import tempfile
import time
import tracemalloc

SCHEMA = Path(__file__).resolve().parents[2] / 'crates/monocode-core/src/store/shared_schema.sql'
PROVIDERS = ('pi', 'codex', 'claude', 'antigravity')
SESSIONS = 4000
TURNS = 1000
TOTAL = 30


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(',', ':'))


def blob():
    blocks = []
    for i in range(TURNS):
        blocks.extend([{'id': f'u{i}', 'role': 'user', 'text': f'问题 {i}'},
                       {'id': f'a{i}', 'role': 'assistant', 'text': '中文回复🙂\n' * 240}])
    return encode(blocks)[:-1]


def run(folder, mode, kind, prefix):
    path = Path(folder) / f'{mode}-{kind}.db'
    c = sqlite3.connect(path)
    c.execute('pragma journal_mode=wal')
    c.executescript(SCHEMA.read_text())
    with c:
        c.executemany('insert into sessions(id,cwd,harness,model,runtime_mode,title,created_at,updated_at) '
                      'values(?,?,?,?,?,?,?,?)', ((str(i), '/synthetic', PROVIDERS[i % 4], 'default',
                      'default', '对话', 0, i) for i in range(SESSIONS)))
        c.executemany('update sessions set blocks_json=?, has_user_message=1 where id=?',
                      ((prefix + ']', str(i)) for i in range(5)))
    c.execute('pragma wal_checkpoint(truncate)')
    times, cpu = [], []
    for n in range(TOTAL + 5):
        ident = str(n % 5)
        key = (ident,)
        queued = kind == 'queue'
        answer = prefix + ',' + encode({'role': 'assistant', 'id': 'tail', 'text': '流式末段' * (n + 1)}) + ']'
        if queued:
            answer = prefix + ',' + encode({'role': 'user', 'id': 'tail', 'text': '继续', 'appRequestId': 'q1'}) + ']'
            with c:
                c.execute('update sessions set queued_messages_json=? where id=?', ('[{"id":"q1"},{"id":"q2"}]', ident))
        t, p = time.perf_counter_ns(), time.process_time_ns()
        if kind == 'owner':
            # Local owner SQL only. Excludes the common remote lookup and
            # native settings map; neither is represented in this fixture.
            c.execute("select exists(select 1 from sqlite_master where type='table' and name='orchestration_workers')").fetchone()
            if mode == 'old':
                provider, account = c.execute('select harness,provider_account_id from sessions where id=?', key).fetchone()
                raw = c.execute('select blocks_json from sessions where id=?', key).fetchone()[0]
                summaries = c.execute('select id,title,harness,cwd,provider_session_id,updated_at,has_user_message,'
                                      'archived,pinned,linked_work_item_json,sidebar_hidden from sessions '
                                      'where id not in (select id from sessions where inbox_ask is not null) '
                                      'order by updated_at desc,id').fetchall()
                assert raw and any(row[0] == ident and row[2] == provider for row in summaries)
                del summaries, raw
            else:
                provider, account, hidden = c.execute('select harness,provider_account_id,sidebar_hidden '
                    'from sessions where id=? and inbox_ask is null', key).fetchone()
                assert not hidden
            assert provider == PROVIDERS[int(ident) % 4] and account is None
        else:
            with c:
                c.execute('begin')
                raw = c.execute('select blocks_json from sessions where id=?', key).fetchone()[0]
                if queued:
                    queue = c.execute('select queued_messages_json from sessions where id=?', key).fetchone()[0]
                    assert queue == '[{"id":"q1"},{"id":"q2"}]'
                fields = {'blocks_json': answer, 'has_user_message': 1, 'is_draft': 0}
                if queued:
                    fields['queued_messages_json'] = '[{"id":"q2"}]'
                fields['updated_at'] = n
                if mode == 'old':
                    c.execute('update sessions set blocks_json=? where id=?', (answer, ident))
                    c.execute('update sessions set has_user_message=?,is_draft=? where id=?', (1, 0, ident))
                    if queued:
                        c.execute('update sessions set queued_messages_json=? where id=?', ('[{"id":"q2"}]', ident))
                    c.execute('update sessions set updated_at=? where id=?', (n, ident))
                else:
                    sql = ','.join(f'{k}=?' for k in fields)
                    c.execute(f'update sessions set {sql} where id=?', (*fields.values(), ident))
                del raw
        elapsed, used = (time.perf_counter_ns() - t) / 1e6, (time.process_time_ns() - p) / 1e6
        if n >= 5:
            times.append(elapsed)
            cpu.append(used)
        if kind != 'owner':
            assert c.execute('select blocks_json,has_user_message,is_draft,updated_at,queued_messages_json '
                             'from sessions where id=?', key).fetchone() == (answer, 1, 0, n, '[{"id":"q2"}]' if queued else '[]')
    c.close()
    return [statistics.median(times), sorted(times)[math.ceil(.95 * len(times)) - 1], statistics.median(cpu)]


def indexed_search(mode, prefix):
    # Isolate storage cursor retention. Python heap only, not native RSS or
    # SQLite page cache. Same SQL, no projected rows or application code.
    c = sqlite3.connect(':memory:')
    c.executescript(SCHEMA.read_text())
    c.execute("insert into sessions(id,cwd,harness,model,runtime_mode,title,created_at,updated_at) "
              "values('mono','/synthetic','pi','default','default','回放',0,0)")
    schema = (SCHEMA.parents[4] / 'src-tauri/src/mono_transcript.rs').read_text()
    start = schema.index('CREATE TABLE IF NOT EXISTS mono_transcripts (')
    c.executescript(schema[start:].split('\",')[0])
    payload = json.loads(prefix + ']')
    c.execute("insert into mono_transcripts values('mono')")
    c.executemany('insert into mono_blocks(session_id,seq,block_id,block_json,search_text,is_user,is_draft) '
                  "values('mono',?,?,?,?,?,0)", ((i, b['id'], encode(b), b['text'], b['role'] == 'user')
                  for i, b in enumerate(payload, 1)))
    del payload
    for limit in (400, 2 * TURNS):
        peaks = []
        for _ in range(3):
            tracemalloc.start()
            cursor = c.execute('select block_json from mono_blocks where session_id=? and seq>=? and seq<? order by seq',
                               ('mono', 0, 2**63-1))
            records = cursor.fetchall() if mode == 'old' else cursor
            for count, (raw,) in enumerate(records, 1):
                assert raw and count <= limit
                if count == limit:
                    break
            assert count == limit
            peaks.append(tracemalloc.get_traced_memory()[1])
            tracemalloc.stop()
            cursor.close()
            del records, raw
        print('indexed SQL', mode, 'rows consumed', limit, 'Python peak bytes (median)', statistics.median(peaks))
    c.close()


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--mode', choices=('old', 'new', 'both'), default='both')
    args = parser.parse_args()
    history = blob()
    print(f'SQLite {sqlite3.sqlite_version}, WAL, {SESSIONS} sessions, 5 x {TURNS} turns, '
          f'{len(history.encode()) + 1} bytes per history, ms: p50 p95 CPU-p50 ({TOTAL} samples/round)')
    for variant in (('old', 'new') if args.mode == 'both' else (args.mode,)):
        indexed_search(variant, history)
    for case in ('owner', 'stream', 'queue'):
        for i in range(3):
            modes = (('old', 'new') if i % 2 == 0 else ('new', 'old')) if args.mode == 'both' else (args.mode,)
            for variant in modes:
                with tempfile.TemporaryDirectory(prefix='mono-sql-') as tmp:
                    print(case, i, variant, *(round(v, 3) for v in run(tmp, variant, case, history)), flush=True)
