use crate::{config::Storage, workspace::Workspace};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    time::Duration,
};

const SCHEMA: i64 = 20;
/// A record delivered and ignored in this many sessions, and never used, is
/// demoted from automatic recall.
pub const DEMOTED_AFTER: i64 = 3;
/// Version of the local summary format. When it increases, the worker
/// rebuilds the local summaries of earlier turns in place.
const SUMMARY_FORMAT: i64 = 3;

/// (record id, workspace, project, little-endian f32 vector)
pub type VectorRow = (i64, String, String, Vec<u8>);
/// (record id, workspace, project, body)
pub type PendingText = (i64, String, String, String);

const RECORD_COLUMNS: &str = "e.id, e.source, e.session, e.kind, e.body, e.workspace, e.head, e.created_at, e.turn_id, e.project, e.git_ref";
/// Prompt recall's keyword matches. They are filtered and ranked on the
/// keyword index and `events_scope` alone, and only the 12 kept records are
/// read: `project`, `superseded_by` and the later columns sit after `body`, so
/// reading one of them from a long record reads its whole body.
fn recall_sql() -> String {
    format!(
        "WITH hits AS MATERIALIZED (
           SELECT rowid AS id, bm25(event_search) AS rank FROM event_search WHERE event_search MATCH ?1
         )
         SELECT {RECORD_COLUMNS} FROM (
           SELECT s.id, s.workspace = ?3 AS here, h.rank FROM hits h
           JOIN events s INDEXED BY events_scope ON s.id = h.id
           WHERE s.project = ?2 AND (s.source != ?4 OR s.session != ?5)
             AND s.superseded_by IS NULL
             AND s.created_at > unixepoch() - 15552000
             AND NOT EXISTS (SELECT 1 FROM deliveries d WHERE d.source = ?4 AND d.session = ?5 AND d.event_id = s.id)
           ORDER BY here DESC, h.rank, s.id DESC LIMIT 12
         ) t JOIN events e ON e.id = t.id
         ORDER BY t.here DESC, t.rank, t.id DESC"
    )
}

/// The records `term_rarity` counts terms against, read from the
/// `events_scope` and `events_turn` indexes alone.
const RARITY_SCOPE_SQL: &str = "SELECT e.id FROM events e INDEXED BY events_scope
    WHERE e.project = ?1 AND (e.source != ?2 OR e.session != ?3)
      AND e.superseded_by IS NULL AND (e.kind != 'prompt' OR EXISTS (
        SELECT 1 FROM events r INDEXED BY events_turn
         WHERE r.source = e.source AND r.session = e.session
           AND r.workspace = e.workspace AND r.turn_id IS e.turn_id AND r.id > e.id
           AND r.kind = 'tool' AND r.superseded_by IS NULL
      ))";

/// Shown recalls ready to judge: their session has run 60 more tools or
/// replies since, or has been quiet for 30 minutes. The worker runs this every
/// 30 seconds; `events_activity` answers the session checks without reading
/// records, whose `created_at` sits after `body`.
const JUDGE_READY_SQL: &str = "SELECT d.rowid, d.source, d.session, d.delivered_at, e.body
    FROM deliveries d JOIN events e ON e.id = d.event_id
    WHERE d.used IS NULL AND d.shown AND d.delivered_at IS NOT NULL
      AND d.\"trigger\" != 'action' AND e.kind = 'summary'
      AND ((SELECT count(*) FROM (SELECT 1 FROM events l INDEXED BY events_activity
              WHERE l.source = d.source AND l.session = d.session
                AND l.kind IN ('tool', 'assistant') AND l.created_at >= d.delivered_at
              LIMIT 60)) = 60
        OR max(d.delivered_at, coalesce((SELECT max(l.created_at) FROM events l INDEXED BY events_activity
              WHERE l.source = d.source AND l.session = d.session), 0))
             <= unixepoch() - 1800)
    ORDER BY d.delivered_at";

const MEMORY_FILTER: &str = "(
    e.kind IN ('note', 'observation') OR (e.kind = 'summary' AND (
        e.source = 'claude-mem' OR EXISTS (
            SELECT 1 FROM (
                SELECT 'Files: ' AS label UNION ALL SELECT 'Commits: ' UNION ALL SELECT 'Explored: ' UNION ALL SELECT 'Checks: '
                UNION ALL SELECT 'Errors seen: ' UNION ALL SELECT 'Decision: ' UNION ALL SELECT 'Abandoned: ' UNION ALL SELECT 'Next: '
            ) AS fact
            WHERE instr(e.body, char(10) || fact.label) BETWEEN 1 AND min(
                coalesce(nullif(instr(e.body, char(10) || 'Outcome: '), 0), length(e.body) + 1),
                coalesce(nullif(instr(e.body, char(10) || 'Model summary: '), 0), length(e.body) + 1)
            ) - 1
        ) OR (
            (e.body LIKE 'Evidence [#%' OR e.body LIKE 'Model summary. Evidence [#%') AND EXISTS (
                SELECT 1 FROM events t WHERE t.session = e.session AND t.source = e.source
                  AND t.workspace = e.workspace AND t.turn_id IS e.turn_id AND t.id < e.id
                  AND t.kind = 'tool' AND t.superseded_by IS NULL
                  AND instr(substr(e.body, 1, instr(e.body || char(10), char(10)) - 1), '[#' || t.id || ']') > 0
            )
        )
    ))
)";

/// What a finished summary is indexed and marked with.
pub struct SummaryIndex<'a> {
    pub files: &'a [String],
    pub commits: &'a [&'a str],
    /// Earlier summaries, or `None` for this one, to mark `reverted` or `disputed`.
    pub marks: &'a [(Option<i64>, &'static str)],
}

#[derive(Clone, Debug, Serialize)]
pub struct Record {
    pub id: i64,
    pub source: String,
    pub session: String,
    pub kind: String,
    pub body: String,
    pub workspace: String,
    pub head: Option<String>,
    pub created_at: i64,
    pub turn_id: Option<String>,
    #[serde(skip_serializing)]
    pub project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
}

/// Usage figures. Byte counts are measured; token figures divide by four.
#[derive(Debug, Serialize)]
pub struct Stats {
    pub workspace: Option<String>,
    pub records: i64,
    pub memories: i64,
    pub sessions: i64,
    pub workspaces: i64,
    pub sessions_helped: i64,
    pub evidence_delivered: i64,
    pub evidence_source_bytes: i64,
    pub context_injections: i64,
    pub context_bytes: i64,
    pub mcp_searches: i64,
    pub mcp_records: i64,
    pub mcp_bytes: i64,
    pub mcp_source_bytes: i64,
    pub observer_tokens: i64,
    /// Recalled summaries that named files or commits and have been judged.
    pub recall_checked: i64,
    /// Of those, the ones after which the agent touched a recalled file or
    /// mentioned a recalled commit in the same session.
    pub recall_followed: i64,
    /// Records that automatic recall now skips: ignored in three or more
    /// sessions and never used.
    pub demoted: i64,
    /// Recalls delivered at the point of action.
    pub action_injections: i64,
}

pub struct RecentDelivery {
    pub record: Record,
    pub recipient: String,
    pub delivered_at: i64,
}

impl Stats {
    /// Upper-bound estimate: raw evidence delivered minus what was injected to deliver it.
    pub fn estimated_tokens_saved(&self) -> i64 {
        ((self.evidence_source_bytes + self.mcp_source_bytes - self.context_bytes - self.mcp_bytes)
            / 4)
        .max(0)
    }
}

pub struct RecentActivity {
    pub id: i64,
    pub source: String,
    pub kind: String,
    pub body: String,
    pub date: String,
    pub time: String,
}

#[derive(Clone, Copy)]
pub struct Observation<'a> {
    pub source: &'a str,
    pub session: &'a str,
    pub key: Option<&'a str>,
    pub turn_id: Option<&'a str>,
    pub kind: &'a str,
    pub body: &'a str,
    pub workspace: &'a Workspace,
    /// Size of the raw material this record condenses, when larger than `body`.
    pub source_bytes: Option<usize>,
}

pub struct Store {
    db: Connection,
    lock: File,
    rollback: bool,
}

struct DatabaseGuard<'a>(&'a File);

impl Drop for DatabaseGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub fn prepare_dir(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    Ok(())
}

impl Store {
    pub fn open(storage: &Storage) -> Result<Self> {
        let store = Self::open_database(storage)?;
        if store.rollback {
            store.configure_journal(storage)
        } else {
            Ok(store)
        }
    }

    fn open_database(storage: &Storage) -> Result<Self> {
        let db_path = &storage.database;
        let dir = db_path.parent().context("database path has no parent")?;
        prepare_dir(dir)?;
        let rollback = network_filesystem(dir);
        ensure!(
            fs::metadata(dir)?.permissions().mode() & 0o022 == 0,
            "memory directory is writable by other users"
        );
        ensure!(
            !db_path.is_symlink(),
            "memory database must be a regular file"
        );
        if !db_path.exists() {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(db_path)
            {
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        let metadata = fs::metadata(db_path)?;
        ensure!(metadata.is_file(), "memory database must be a regular file");
        if metadata.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(db_path, fs::Permissions::from_mode(0o600))?;
        }
        let schema_lock = open_lock(&storage.database_lock("schema.lock"))?;
        let write_lock = open_lock(&storage.database_lock("write.lock"))?;
        schema_lock.lock_shared()?;
        let mut db = connect(db_path)?;
        let existing = rollback
            .then(|| lock_database(&write_lock, false))
            .transpose()?;
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        drop(existing);
        ensure!(
            version <= SCHEMA,
            "memory database is from a newer Mem in Black version"
        );
        if version < SCHEMA {
            drop(db);
            schema_lock.unlock()?;
            schema_lock.lock()?;
            let _write = lock_database(&write_lock, true)?;
            db = connect(db_path)?;
            let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
            ensure!(
                version <= SCHEMA,
                "memory database is from a newer Mem in Black version"
            );
            if version == SCHEMA {
                drop(_write);
                return Ok(Self {
                    db,
                    lock: write_lock,
                    rollback,
                });
            }
            if !rollback {
                db.pragma_update(None, "journal_mode", "WAL")?;
                sync_for_journal(&db)?;
            }
            let migration = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if version == 0 {
                migration.execute_batch(
                    "CREATE TABLE IF NOT EXISTS events (
                   id INTEGER PRIMARY KEY,
                   source TEXT NOT NULL,
                   session TEXT NOT NULL,
                   event_key TEXT,
                   kind TEXT NOT NULL,
                   body TEXT NOT NULL,
                   workspace TEXT NOT NULL,
                   project TEXT NOT NULL,
                   head TEXT,
                   created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                   UNIQUE(source, session, event_key)
                 );
                 CREATE INDEX IF NOT EXISTS events_workspace ON events(workspace, id DESC);
                 CREATE INDEX IF NOT EXISTS events_session ON events(source, session, id DESC);
                 CREATE VIRTUAL TABLE IF NOT EXISTS event_search USING fts5(body, content='events', content_rowid='id');
                 CREATE TRIGGER IF NOT EXISTS event_insert AFTER INSERT ON events BEGIN
                   INSERT INTO event_search(rowid, body) VALUES (new.id, new.body);
                 END;
                 CREATE TABLE IF NOT EXISTS sessions (
                   source TEXT NOT NULL, session TEXT NOT NULL, private INTEGER NOT NULL,
                   PRIMARY KEY(source, session)
                 );
                 CREATE TABLE IF NOT EXISTS deliveries (
                   source TEXT NOT NULL, session TEXT NOT NULL, event_id INTEGER NOT NULL,
                   PRIMARY KEY(source, session, event_id)
                 );
                 CREATE TABLE IF NOT EXISTS memory_meta (
                   key TEXT PRIMARY KEY, value INTEGER NOT NULL
                 );"
                )?;
            }
            if version < 2 {
                migration.execute_batch(
                    "ALTER TABLE events ADD COLUMN turn_id TEXT;
                     CREATE TABLE turn_privacy (
                       source TEXT NOT NULL, session TEXT NOT NULL, turn_id TEXT NOT NULL, private INTEGER NOT NULL,
                       PRIMARY KEY(source, session, turn_id)
                     );
                     "
                )?;
            }
            if version < 3 {
                migration.execute_batch(
                    "CREATE TABLE private_tools (
                       source TEXT NOT NULL, session TEXT NOT NULL, tool_id TEXT NOT NULL,
                       PRIMARY KEY(source, session, tool_id)
                     );",
                )?;
            }
            if version < 4 {
                migration.execute_batch(
                "ALTER TABLE events ADD COLUMN superseded_by INTEGER;
                 CREATE TRIGGER event_delete AFTER DELETE ON events BEGIN
                   INSERT INTO event_search(event_search, rowid, body) VALUES ('delete', old.id, old.body);
                 END;
                 CREATE TRIGGER event_update AFTER UPDATE OF body ON events BEGIN
                   INSERT INTO event_search(event_search, rowid, body) VALUES ('delete', old.id, old.body);
                   INSERT INTO event_search(rowid, body) VALUES (new.id, new.body);
                 END;",
                )?;
            }
            if version < 5 {
                // Porter stemming lets `retries` match `retry`. The triggers keep
                // working because they address the table by name.
                migration.execute_batch(
                    "DROP TABLE event_search;
                     CREATE VIRTUAL TABLE event_search USING fts5(
                       body, content='events', content_rowid='id', tokenize='porter unicode61'
                     );
                     INSERT INTO event_search(event_search) VALUES ('rebuild');",
                )?;
            }
            if version < 6 {
                migration.execute_batch(
                    "CREATE TABLE vectors (
                       event_id INTEGER PRIMARY KEY, model TEXT NOT NULL, vector BLOB NOT NULL
                     );
                     CREATE TRIGGER event_vector_delete AFTER DELETE ON events BEGIN
                       DELETE FROM vectors WHERE event_id = old.id;
                     END;
                     CREATE TRIGGER event_vector_update AFTER UPDATE OF body ON events BEGIN
                       DELETE FROM vectors WHERE event_id = old.id;
                     END;",
                )?;
            }
            if version < 7 {
                migration.execute_batch(
                    "ALTER TABLE events ADD COLUMN source_bytes INTEGER;
                     ALTER TABLE deliveries ADD COLUMN shown INTEGER NOT NULL DEFAULT 1;",
                )?;
            }
            if version < 8 {
                migration.execute_batch(
                    "ALTER TABLE deliveries ADD COLUMN delivered_at INTEGER;
                     CREATE INDEX deliveries_recent ON deliveries(delivered_at DESC)
                        WHERE delivered_at IS NOT NULL AND shown;",
                )?;
            }
            if version < 9 {
                // Earlier versions stored Claude Code shell results as raw JSON
                // and kept terminal escape codes.
                let rows: Vec<(i64, String, String)> = migration
                    .prepare("SELECT id, kind, body FROM events")?
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                for (id, kind, body) in rows {
                    let repaired = (kind == "tool")
                        .then(|| crate::hooks::repair_shell_record(&body))
                        .flatten()
                        .unwrap_or_else(|| crate::hooks::strip_terminal_codes(&body).into_owned());
                    if repaired != body {
                        migration.execute(
                            "UPDATE events SET body = ?1 WHERE id = ?2",
                            params![repaired, id],
                        )?;
                    }
                }
            }
            if version < 10 {
                migration.execute_batch(
                    "ALTER TABLE events ADD COLUMN git_ref TEXT;
                     CREATE INDEX events_checkout ON events(workspace, git_ref, id DESC);",
                )?;
            }
            if version < 11 {
                // Which summaries touched a file or made a commit, as an
                // indexed lookup instead of a scan of the `Files:` lines.
                migration.execute_batch(
                    "CREATE TABLE summary_files (
                       path TEXT NOT NULL, event_id INTEGER NOT NULL, PRIMARY KEY(path, event_id)
                     ) WITHOUT ROWID;
                     CREATE INDEX summary_files_event ON summary_files(event_id);
                     CREATE TABLE summary_commits (
                       hash TEXT NOT NULL, event_id INTEGER NOT NULL, PRIMARY KEY(hash, event_id)
                     ) WITHOUT ROWID;
                     CREATE INDEX summary_commits_event ON summary_commits(event_id);
                     CREATE TRIGGER summary_index_delete AFTER DELETE ON events BEGIN
                       DELETE FROM summary_files WHERE event_id = old.id;
                       DELETE FROM summary_commits WHERE event_id = old.id;
                     END;",
                )?;
                let rows: Vec<(i64, String)> = migration
                    .prepare("SELECT id, body FROM events WHERE kind = 'summary'")?
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                for (id, body) in rows {
                    let (files, commits) = crate::distill::listed_facts(&body);
                    index_summary(&migration, id, &files, &commits)?;
                }
            }
            if version < 12 {
                // Why a delivery happened: `prompt`, `handoff` or `action`.
                migration.execute_batch(
                    "ALTER TABLE deliveries ADD COLUMN \"trigger\" TEXT NOT NULL DEFAULT 'prompt';",
                )?;
            }
            if version < 13 {
                // A later outcome of a summary, kept beside it so that its
                // evidence text is never rewritten: `reverted` or `disputed`.
                migration.execute_batch(
                    "CREATE TABLE IF NOT EXISTS summary_status (
                       event_id INTEGER PRIMARY KEY, status TEXT NOT NULL, by_event_id INTEGER
                     );
                     CREATE INDEX IF NOT EXISTS summary_status_by ON summary_status(by_event_id);
                     CREATE TRIGGER IF NOT EXISTS summary_status_delete AFTER DELETE ON events BEGIN
                       DELETE FROM summary_status WHERE event_id = old.id OR by_event_id = old.id;
                     END;",
                )?;
            }
            if version < 14 {
                // Whether the agent used a delivered record: 1, 0, -1 when use
                // can never be checked, or NULL while unjudged.
                migration.execute_batch(
                    "ALTER TABLE deliveries ADD COLUMN used INTEGER;
                     CREATE INDEX deliveries_judged ON deliveries(event_id) WHERE used >= 0;",
                )?;
            }
            if version < 15 {
                // Project facts are notes; this lists the summaries each one
                // condenses. The partial index finds a project's summaries
                // without scanning every record. The tables use IF NOT EXISTS
                // because an upgrade test rewinds `user_version` only.
                migration.execute_batch(
                    "CREATE TABLE IF NOT EXISTS knowledge_sources (
                       note_id INTEGER NOT NULL, event_id INTEGER NOT NULL, PRIMARY KEY(note_id, event_id)
                     ) WITHOUT ROWID;
                     CREATE INDEX IF NOT EXISTS knowledge_sources_event ON knowledge_sources(event_id);
                     CREATE INDEX IF NOT EXISTS events_summaries ON events(project, id) WHERE kind = 'summary';
                     CREATE TRIGGER IF NOT EXISTS knowledge_sources_delete AFTER DELETE ON events BEGIN
                       DELETE FROM knowledge_sources WHERE note_id = old.id OR event_id = old.id;
                     END;",
                )?;
            }
            if version < 16 {
                // Forgotten words leave the keyword index at once, not at its next merge.
                migration.execute_batch(
                    "INSERT INTO event_search(event_search, rank) VALUES('secure-delete', 1);",
                )?;
            }
            if version < 17 {
                // Prompt recall counts a project's records on every prompt;
                // this index answers that without reading the records.
                migration.execute_batch(
                    "CREATE INDEX IF NOT EXISTS events_project
                       ON events(project, superseded_by, kind, source, session);",
                )?;
            }
            if version < 18 {
                // Forgetting a record deletes its deliveries by record id. One
                // full index serves that and the judged-recall counts the
                // partial index was for.
                migration.execute_batch(
                    "DROP INDEX IF EXISTS deliveries_judged;
                     CREATE INDEX IF NOT EXISTS deliveries_event ON deliveries(event_id, used);",
                )?;
            }
            if version < 19 {
                // `project`, `superseded_by` and `turn_id` sit after `body`, so
                // reading them from a long record reads its whole body. These
                // indexes hold every column prompt recall filters on, so a
                // prompt reads no record it does not show.
                migration.execute_batch(
                    "DROP INDEX IF EXISTS events_project;
                     CREATE INDEX IF NOT EXISTS events_scope
                       ON events(project, superseded_by, kind, source, session, workspace, turn_id, created_at);
                     CREATE INDEX IF NOT EXISTS events_turn
                       ON events(source, session, workspace, turn_id, kind, superseded_by);",
                )?;
            }
            if version < 20 {
                // The worker's judge pass reads when each session was last
                // active every 30 seconds; `vectors_model` lets it check
                // whether stored vectors changed without reading them.
                migration.execute_batch(
                    "CREATE INDEX IF NOT EXISTS events_activity ON events(source, session, created_at, kind);
                     CREATE INDEX IF NOT EXISTS vectors_model ON vectors(model);",
                )?;
            }
            migration.pragma_update(None, "user_version", SCHEMA)?;
            migration.commit()?;
        }
        Ok(Self {
            db,
            lock: write_lock,
            rollback,
        })
    }

    pub fn open_worker(storage: &Storage) -> Result<Self> {
        Self::open_database(storage)?.configure_journal(storage)
    }

    fn configure_journal(self, storage: &Storage) -> Result<Self> {
        let preferred = if self.rollback { "delete" } else { "wal" };
        if self.journal_mode()? == preferred {
            return Ok(self);
        }
        let Self { db, lock, rollback } = self;
        // An idle connection can block a WAL checkpoint. Close the probe
        // before waiting for exclusive access to make the change.
        drop(db);
        let schema_lock = open_lock(&storage.database_lock("schema.lock"))?;
        schema_lock.lock()?;
        let guard = lock_database(&lock, true)?;
        let db = connect(&storage.database)?;
        let statement = if rollback {
            "PRAGMA journal_mode=DELETE"
        } else {
            "PRAGMA journal_mode=WAL"
        };
        let mode: String = db
            .query_row(statement, [], |row| row.get(0))
            .with_context(|| format!("switching the memory database to {preferred} journaling"))?;
        ensure!(
            mode == preferred,
            "SQLite did not switch to {preferred} journaling"
        );
        sync_for_journal(&db)?;
        drop(guard);
        Ok(Self { db, lock, rollback })
    }

    pub fn journal_mode(&self) -> Result<String> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .pragma_query_value(None, "journal_mode", |row| row.get(0))?)
    }

    pub fn data_version(&self) -> Result<i64> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .pragma_query_value(None, "data_version", |row| row.get(0))?)
    }

    /// Runs `work`, interrupting any query still running after `budget`.
    /// The interrupted query returns an error. Nothing is interrupted once
    /// `work` returns.
    pub fn within<T>(&self, budget: std::time::Duration, work: impl FnOnce() -> T) -> T {
        let handle = self.db.get_interrupt_handle();
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let watchdog = std::thread::spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(budget) {
                handle.interrupt();
            }
        });
        let result = work();
        drop(done);
        let _ = watchdog.join();
        result
    }

    fn read_guard(&self) -> Result<Option<DatabaseGuard<'_>>> {
        self.rollback
            .then(|| lock_database(&self.lock, false))
            .transpose()
    }

    fn write_guard(&self) -> Result<DatabaseGuard<'_>> {
        lock_database(&self.lock, true)
    }

    pub fn record(&self, event: Observation<'_>) -> Result<()> {
        self.record_at(event, None)?;
        Ok(())
    }

    pub fn record_at(&self, event: Observation<'_>, created_at: Option<i64>) -> Result<bool> {
        let _guard = self.write_guard()?;
        self.insert(event, created_at)
    }

    fn insert(&self, event: Observation<'_>, created_at: Option<i64>) -> Result<bool> {
        let changes = self.db.execute(
            "INSERT INTO events(source, session, event_key, kind, body, workspace, project, head, created_at, turn_id, source_bytes, git_ref)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, coalesce(?9, unixepoch()), ?10, ?11, ?12)
             ON CONFLICT(source, session, event_key) DO NOTHING",
            params![event.source, event.session, event.key, event.kind, event.body,
                event.workspace.root, event.workspace.project, event.workspace.head, created_at, event.turn_id,
                event.source_bytes.map(|bytes| bytes as i64), event.workspace.git_ref],
        )?;
        Ok(changes > 0)
    }

    pub fn set_private(
        &self,
        source: &str,
        session: &str,
        turn: Option<&str>,
        private: bool,
    ) -> Result<()> {
        let _guard = self.write_guard()?;
        let transaction = self.db.unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO sessions VALUES (?1, ?2, ?3)
             ON CONFLICT(source, session) DO UPDATE SET private = excluded.private",
            params![source, session, private],
        )?;
        if let Some(turn) = turn {
            transaction.execute(
                "INSERT INTO turn_privacy VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(source, session, turn_id) DO UPDATE SET private = max(private, excluded.private)",
                params![source, session, turn, private],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn is_private(&self, source: &str, session: &str, turn: Option<&str>) -> Result<bool> {
        let _guard = self.read_guard()?;
        Ok(self.db.query_row(
            "SELECT coalesce(
                (SELECT private FROM turn_privacy WHERE source = ?1 AND session = ?2 AND turn_id = ?3),
                (SELECT private FROM sessions WHERE source = ?1 AND session = ?2),
                0
             )",
            params![source, session, turn], |row| row.get(0)
        )?)
    }

    pub fn mark_private_tool(&self, source: &str, session: &str, id: &str) -> Result<()> {
        let _guard = self.write_guard()?;
        self.db.execute(
            "INSERT OR IGNORE INTO private_tools VALUES (?1, ?2, ?3)",
            params![source, session, id],
        )?;
        Ok(())
    }

    pub fn was_private_tool(&self, source: &str, session: &str, id: Option<&str>) -> Result<bool> {
        let Some(id) = id else {
            return Ok(false);
        };
        let _guard = self.read_guard()?;
        Ok(self.db.query_row(
            "SELECT EXISTS (SELECT 1 FROM private_tools WHERE source = ?1 AND session = ?2 AND tool_id = ?3)",
            params![source, session, id], |row| row.get(0),
        )?)
    }

    pub fn search(
        &self,
        query: Option<&str>,
        workspace: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Record>> {
        self.search_filtered(query, workspace, limit, false)
    }

    pub fn search_filtered(
        &self,
        query: Option<&str>,
        workspace: Option<&str>,
        limit: usize,
        memories_only: bool,
    ) -> Result<Vec<Record>> {
        let filter = if memories_only { MEMORY_FILTER } else { "1" };
        let newest = if memories_only {
            "e.created_at DESC, e.id DESC"
        } else {
            "e.id DESC"
        };
        match query {
            Some(fts) => self.query(&format!(
                "SELECT {RECORD_COLUMNS} FROM event_search JOIN events e ON e.id = event_search.rowid
                 WHERE event_search MATCH ?1 AND (?2 IS NULL OR e.workspace = ?2) AND e.superseded_by IS NULL AND {filter}
                 ORDER BY bm25(event_search), {newest} LIMIT ?3"
            ), params![fts, workspace, limit.clamp(1, 100) as i64]),
            None => self.query(&format!(
                "SELECT {RECORD_COLUMNS} FROM events e WHERE (?1 IS NULL OR e.workspace = ?1) AND e.superseded_by IS NULL
                 AND {filter} ORDER BY {newest} LIMIT ?2"
            ), params![workspace, limit.clamp(1, 100) as i64]),
        }
    }

    /// Recent work in a worktree from the last 30 days. Work summaries, notes
    /// and imported observations come first; individual prompts and tool calls
    /// are shown only when the worktree has none of those yet.
    pub fn recent_activity(&self, workspace: &str, limit: u8) -> Result<Vec<RecentActivity>> {
        let _guard = self.read_guard()?;
        let mut statement = self.db.prepare(
            "WITH recent AS (
               SELECT * FROM events WHERE workspace = ?1 AND created_at >= unixepoch() - 2592000
                 AND superseded_by IS NULL AND NOT (source = 'mib' AND kind = 'note')
             ), outcomes AS (
               SELECT * FROM recent WHERE kind IN ('summary', 'note', 'observation')
             )
             SELECT id, source, kind, body,
                    strftime('%Y-%m-%d', created_at, 'unixepoch', 'localtime'),
                    strftime('%H:%M', created_at, 'unixepoch', 'localtime')
             FROM (SELECT * FROM outcomes UNION ALL
                   SELECT * FROM recent WHERE NOT EXISTS (SELECT 1 FROM outcomes))
             ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![workspace, limit], |row| {
            Ok(RecentActivity {
                id: row.get(0)?,
                source: row.get(1)?,
                kind: row.get(2)?,
                body: row.get(3)?,
                date: row.get(4)?,
                time: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn recall(
        &self,
        fts: &str,
        project: &str,
        root: &str,
        source: &str,
        session: &str,
    ) -> Result<Vec<Record>> {
        self.query(&recall_sql(), params![fts, project, root, source, session])
    }

    /// Apply the recall filters to semantic matches, keeping their order.
    pub fn recall_ids(
        &self,
        ids: &[i64],
        project: &str,
        source: &str,
        session: &str,
    ) -> Result<Vec<Record>> {
        let _guard = self.read_guard()?;
        let mut statement = self.db.prepare(&format!(
            "SELECT {RECORD_COLUMNS} FROM events e
             WHERE e.id = ?1 AND (e.source != ?2 OR e.session != ?3) AND e.project = ?4
               AND e.superseded_by IS NULL AND e.created_at > unixepoch() - 15552000
               AND NOT EXISTS (SELECT 1 FROM deliveries d WHERE d.source = ?2 AND d.session = ?3 AND d.event_id = e.id)"
        ))?;
        let mut records = Vec::new();
        for id in ids.iter().take(50) {
            if let Some(record) = statement
                .query_row(params![id, source, session, project], row_record)
                .optional()?
            {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// Measure rarity against prior project evidence. Repeated questions with
    /// no tool activity should not change which evidence a prompt retrieves.
    pub fn term_rarity(
        &self,
        terms: &[String],
        project: &str,
        source: &str,
        session: &str,
    ) -> Result<std::collections::HashMap<String, f64>> {
        let _guard = self.read_guard()?;
        // Each term is counted on the keyword index alone, so no record is read.
        let scope: std::collections::HashSet<i64> = self
            .db
            .prepare(RARITY_SCOPE_SQL)?
            .query_map(params![project, source, session], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut matches = self
            .db
            .prepare("SELECT rowid FROM event_search WHERE event_search MATCH ?1")?;
        let mut rarity = std::collections::HashMap::new();
        let records = scope.len().max(1) as f64 + 1.0;
        for term in terms {
            let query = format!("\"{}\"", term.replace('"', ""));
            let mut documents = 0usize;
            for id in matches.query_map([query], |row| row.get::<_, i64>(0))? {
                documents += usize::from(scope.contains(&id?));
            }
            if documents > 0 {
                rarity.insert(
                    term.clone(),
                    (records / documents as f64).ln() / records.ln(),
                );
            }
        }
        Ok(rarity)
    }

    /// Whether the turn that produced `reply` ran any tools.
    pub fn turn_has_tools(&self, reply: &Record) -> Result<bool> {
        let _guard = self.read_guard()?;
        Ok(self.db.query_row(
            "SELECT EXISTS (SELECT 1 FROM events e
               WHERE e.source = ?1 AND e.session = ?2 AND e.workspace = ?3 AND e.kind = 'tool' AND e.git_ref IS ?5
                 AND e.id < ?4
                 AND e.id > coalesce((SELECT max(p.id) FROM events p
                     WHERE p.source = ?1 AND p.session = ?2 AND p.workspace = ?3
                       AND p.kind = 'prompt' AND p.id < ?4), 0))",
            params![reply.source, reply.session, reply.workspace, reply.id, reply.git_ref],
            |row| row.get(0),
        )?)
    }

    pub fn latest_work_matches(
        &self,
        workspace: &Workspace,
        source: &str,
        session: &str,
    ) -> Result<bool> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .query_row(
                "SELECT workspace = ?3 AND git_ref IS ?4 AND (?4 IS NOT NULL OR project = workspace)
                 FROM events WHERE source = ?1 AND session = ?2 AND kind IN ('assistant', 'tool')
                   AND superseded_by IS NULL ORDER BY id DESC LIMIT 1",
                params![source, session, workspace.root, workspace.git_ref],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    pub fn captured_prompt(
        &self,
        source: &str,
        session: &str,
        workspace: &Workspace,
        turn: &str,
    ) -> Result<Option<String>> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .query_row(
                "SELECT body FROM events WHERE source = ?1 AND session = ?2 AND workspace = ?3
               AND event_key = 'prompt:' || ?4 AND kind = 'prompt' AND superseded_by IS NULL
               AND git_ref IS ?5",
                params![source, session, workspace.root, turn, workspace.git_ref],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn latest_handoff(
        &self,
        workspace: &Workspace,
        source: &str,
        session: &str,
        wanted: Option<&str>,
        before: Option<i64>,
    ) -> Result<Option<Record>> {
        let _guard = self.read_guard()?;
        // A missing ref is usable only for non-Git history. A captured scope
        // change since the turn's prompt disqualifies later events as anchors.
        Ok(self.db.query_row(&format!(
            "SELECT {RECORD_COLUMNS} FROM events e
             WHERE e.workspace = ?1 AND (e.source != ?2 OR e.session != ?3) AND (?4 IS NULL OR e.source = ?4)
               AND e.git_ref IS ?5 AND (?5 IS NOT NULL OR e.project = e.workspace)
               AND (?6 IS NULL OR e.id < ?6)
               AND e.superseded_by IS NULL
               AND e.kind IN ('assistant', 'tool', 'prompt') AND e.created_at > unixepoch() - 1209600
               AND NOT EXISTS (SELECT 1 FROM sessions s WHERE s.source = e.source AND s.session = e.session AND s.private)
               AND NOT EXISTS (
                   SELECT 1 FROM events prior WHERE prior.source = e.source AND prior.session = e.session
                     AND prior.id < e.id AND prior.kind IN ('prompt', 'tool', 'assistant')
                     AND (e.turn_id IS NULL OR prior.turn_id = e.turn_id)
                     AND (prior.workspace != e.workspace OR prior.git_ref IS NOT e.git_ref)
                     AND prior.id >= coalesce((
                         SELECT max(request.id) FROM events request
                         WHERE request.source = e.source AND request.session = e.session
                           AND request.kind = 'prompt' AND request.id <= e.id
                           AND (e.turn_id IS NULL OR request.turn_id = e.turn_id)
                     ), 0)
               )
             ORDER BY e.id DESC LIMIT 1"
        ), params![workspace.root, source, session, wanted, workspace.git_ref, before], row_record).optional()?)
    }

    pub fn related(
        &self,
        anchor: &Record,
        kind: Option<&str>,
        same_turn: bool,
        limit: usize,
    ) -> Result<Vec<Record>> {
        let turn = same_turn.then_some(anchor.turn_id.as_deref()).flatten();
        self.query(
            &format!(
                "SELECT {RECORD_COLUMNS} FROM events e
             WHERE e.source = ?1 AND e.session = ?2 AND e.workspace = ?3 AND e.id <= ?4
               AND (?5 IS NULL OR e.kind = ?5) AND (?6 IS NULL OR e.turn_id = ?6)
               AND (NOT ?7 OR (e.git_ref IS ?8 AND e.id >= coalesce((
                   SELECT max(p.id) FROM events p WHERE p.source = ?1 AND p.session = ?2 AND p.workspace = ?3
                     AND p.kind = 'prompt' AND p.id <= ?4 AND (?6 IS NULL OR p.turn_id = ?6)
               ), 0)))
             ORDER BY e.id DESC LIMIT ?9"
            ),
            params![
                anchor.source,
                anchor.session,
                anchor.workspace,
                anchor.id,
                kind,
                turn,
                same_turn,
                anchor.git_ref,
                limit.clamp(1, 100) as i64
            ],
        )
    }

    /// The latest assistant reply that answered `prompt`, before the session's next prompt.
    pub fn turn_reply(&self, prompt: &Record) -> Result<Option<Record>> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .query_row(
                &format!(
                    "SELECT {RECORD_COLUMNS} FROM events e
                     WHERE e.source = ?1 AND e.session = ?2 AND e.workspace = ?3
                       AND e.kind = 'assistant' AND e.id > ?4 AND e.git_ref IS ?5
                       AND e.id < coalesce((SELECT min(n.id) FROM events n
                           WHERE n.source = ?1 AND n.session = ?2 AND n.workspace = ?3
                             AND n.kind = 'prompt' AND n.id > ?4), 9223372036854775807)
                     ORDER BY e.id DESC LIMIT 1"
                ),
                params![
                    prompt.source,
                    prompt.session,
                    prompt.workspace,
                    prompt.id,
                    prompt.git_ref
                ],
                row_record,
            )
            .optional()?)
    }

    /// The worker summary built from an assistant reply, if the worker has processed it.
    pub fn summary_of(&self, reply: &Record) -> Result<Option<Record>> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .query_row(
                &format!(
                    "SELECT {RECORD_COLUMNS} FROM events e
                     WHERE e.source = ?1 AND e.session = ?2 AND e.event_key = ?3
                       AND e.workspace = ?4 AND e.git_ref IS ?5"
                ),
                params![
                    reply.source,
                    reply.session,
                    format!("summary:{}", reply.id),
                    reply.workspace,
                    reply.git_ref
                ],
                row_record,
            )
            .optional()?)
    }

    pub fn details(&self, ids: &[i64]) -> Result<Vec<Record>> {
        let _guard = self.read_guard()?;
        let mut statement = self.db.prepare(&format!(
            "SELECT {RECORD_COLUMNS} FROM events e WHERE e.id = ?1"
        ))?;
        let mut records = Vec::new();
        for id in ids.iter().take(30) {
            if let Some(record) = statement.query_row([id], row_record).optional()? {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// Summaries of `project` that edited `path`, relative to the worktree
    /// root, newest first. Superseded summaries are left out.
    pub fn summaries_touching(
        &self,
        project: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<Record>> {
        self.query(
            &format!(
                "SELECT {RECORD_COLUMNS} FROM summary_files f JOIN events e ON e.id = f.event_id
                 WHERE f.path = ?2 AND e.project = ?1 AND e.superseded_by IS NULL
                 ORDER BY e.created_at DESC, e.id DESC LIMIT ?3"
            ),
            params![project, path, limit as i64],
        )
    }

    /// Summaries of `project` that made the commit `hash`, newest first. The
    /// index holds short hashes, so `hash` may be a full hash or a short one
    /// of at least 7 characters.
    pub fn summaries_with_commit(&self, project: &str, hash: &str) -> Result<Vec<Record>> {
        // Stored hashes are exactly 7 characters, so one is a prefix of `hash`,
        // or the reverse, exactly when it equals `hash`'s first 7.
        let Some(short) = hash.get(..7) else {
            return Ok(Vec::new());
        };
        self.query(
            &format!(
                "SELECT {RECORD_COLUMNS} FROM summary_commits c JOIN events e ON e.id = c.event_id
                 WHERE c.hash = ?2 AND e.project = ?1 AND e.superseded_by IS NULL
                 ORDER BY e.created_at DESC, e.id DESC"
            ),
            params![project, short.to_ascii_lowercase()],
        )
    }

    /// The later outcome recorded for each of the summaries `ids` that has
    /// one: `reverted` or `disputed`, and the summary that caused it.
    pub fn summary_statuses(
        &self,
        ids: &[i64],
    ) -> Result<std::collections::HashMap<i64, (String, Option<i64>)>> {
        let _guard = self.read_guard()?;
        let mut statement = self
            .db
            .prepare_cached("SELECT status, by_event_id FROM summary_status WHERE event_id = ?1")?;
        let mut found = std::collections::HashMap::new();
        for id in ids {
            let row = statement
                .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            if let Some(status) = row {
                found.insert(*id, status);
            }
        }
        Ok(found)
    }

    /// The assistant reply that closed the session's turn immediately before
    /// `prompt`: none when a stored prompt (a turn that never got a reply, as
    /// after an interrupt) lies between that reply and `prompt`.
    pub fn previous_reply(&self, prompt: &Record) -> Result<Option<Record>> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .query_row(
                &format!(
                    "SELECT {RECORD_COLUMNS} FROM events e
                     WHERE e.source = ?1 AND e.session = ?2 AND e.workspace = ?3
                       AND e.kind = 'assistant' AND e.id < ?4
                       AND NOT EXISTS (SELECT 1 FROM events p WHERE p.source = ?1
                         AND p.session = ?2 AND p.kind = 'prompt' AND p.id > e.id AND p.id < ?4)
                     ORDER BY e.id DESC LIMIT 1"
                ),
                params![prompt.source, prompt.session, prompt.workspace, prompt.id],
                row_record,
            )
            .optional()?)
    }

    /// Whether any turn of the session was private, which leaves no stored
    /// record to tell a turn's neighbours apart.
    pub fn has_private_turn(&self, source: &str, session: &str) -> Result<bool> {
        let _guard = self.read_guard()?;
        Ok(self.db.query_row(
            "SELECT EXISTS (SELECT 1 FROM turn_privacy WHERE source = ?1 AND session = ?2 AND private = 1)
                 OR coalesce((SELECT private FROM sessions WHERE source = ?1 AND session = ?2), 0)",
            params![source, session],
            |row| row.get(0),
        )?)
    }

    /// The first prompt the session received after `reply`, if any.
    pub fn next_prompt(&self, reply: &Record) -> Result<Option<Record>> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .query_row(
                &format!(
                    "SELECT {RECORD_COLUMNS} FROM events e
                     WHERE e.source = ?1 AND e.session = ?2 AND e.workspace = ?3
                       AND e.kind = 'prompt' AND e.id > ?4
                     ORDER BY e.id LIMIT 1"
                ),
                params![reply.source, reply.session, reply.workspace, reply.id],
                row_record,
            )
            .optional()?)
    }

    /// The worktree root and project of the newest record of a session, or
    /// nothing for a session with no record yet.
    pub fn session_checkout(
        &self,
        source: &str,
        session: &str,
    ) -> Result<Option<(String, String)>> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .query_row(
                "SELECT workspace, project FROM events WHERE source = ?1 AND session = ?2
                 ORDER BY id DESC LIMIT 1",
                params![source, session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// Recalls delivered to a session at the point of action. The count is a
    /// metric per session, since several calls can land in the same second.
    pub fn action_recalls(&self, source: &str, session: &str) -> Result<i64> {
        self.metric(&action_counter(source, session))
    }

    /// Summaries of `project` outside the given session whose `Checks:` line
    /// lists `check` with any status, newest first. Candidates come from the
    /// full-text index, so the cost follows the summaries that mention the
    /// command, not the size of the store.
    pub fn summaries_running_check(
        &self,
        project: &str,
        check: &str,
        source: &str,
        session: &str,
        limit: usize,
    ) -> Result<Vec<Record>> {
        let Some(phrase) = check_phrase(check) else {
            return Ok(Vec::new());
        };
        let found = self.query(
            &running_check_sql(),
            params![project, phrase, source, session],
        )?;
        let listed = format!("`{check}` → ");
        Ok(found
            .into_iter()
            .filter(|record| {
                crate::distill::summary_fact(&record.body, "Checks: ")
                    .is_some_and(|checks| checks.contains(&listed))
            })
            .take(limit)
            .collect())
    }

    /// Delete records, the summaries built from them and their delivery
    /// history. Every project fact that cites one of them goes too, without a
    /// tombstone, so that the next consolidation pass rebuilds it from the
    /// sources that remain and no forgotten text survives. A fact deleted
    /// directly is not written again by consolidation.
    pub fn forget(&self, ids: &[i64]) -> Result<usize> {
        self.delete(ids, true)
    }

    /// Deletes project facts that no longer hold, so that a later pass may
    /// write them again.
    pub fn drop_facts(&self, ids: &[i64]) -> Result<usize> {
        self.delete(ids, false)
    }

    fn delete(&self, ids: &[i64], tombstones: bool) -> Result<usize> {
        let _guard = self.write_guard()?;
        let transaction = self.db.unchecked_transaction()?;
        let mut removed = 0;
        // Tombstones are written for every id before anything is deleted:
        // forgetting a source deletes the facts that cite it, and a fact named
        // later in the same call must still be found. A prompt, tool record or
        // reply takes the summaries of its turn with it; they are found through
        // the session index, so nothing below scans the records.
        let mut targets = ids.to_vec();
        if tombstones {
            for id in ids {
                tombstone(&transaction, *id)?;
                targets.extend(forget_turn_summaries(&transaction, *id)?);
            }
        }
        for id in &targets {
            if tombstones {
                let citing: Vec<i64> = transaction
                    .prepare_cached("SELECT note_id FROM knowledge_sources WHERE event_id = ?1")?
                    .query_map([id], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                for fact in citing {
                    transaction.execute("DELETE FROM deliveries WHERE event_id = ?1", [fact])?;
                    removed += transaction.execute("DELETE FROM events WHERE id = ?1", [fact])?;
                }
            }
            transaction.execute("DELETE FROM deliveries WHERE event_id = ?1", [id])?;
            removed += transaction.execute("DELETE FROM events WHERE id = ?1", [id])?;
        }
        let orphans: Vec<i64> = transaction
            .prepare(
                "SELECT e.id FROM events e WHERE e.source = 'mib' AND e.kind = 'note'
                   AND e.event_key LIKE 'knowledge:%'
                   AND NOT EXISTS (SELECT 1 FROM knowledge_sources k WHERE k.note_id = e.id)",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in orphans {
            transaction.execute("DELETE FROM deliveries WHERE event_id = ?1", [id])?;
            removed += transaction.execute("DELETE FROM events WHERE id = ?1", [id])?;
        }
        // A replaced fact does not come back when its replacement goes: the
        // rule that wrote it writes it again if it still holds.
        const DANGLING_FACTS: &str = "SELECT id FROM events WHERE source = 'mib' AND kind = 'note'
            AND event_key LIKE 'knowledge:%' AND superseded_by IS NOT NULL
            AND superseded_by NOT IN (SELECT id FROM events)";
        transaction.execute(
            &format!("DELETE FROM deliveries WHERE event_id IN ({DANGLING_FACTS})"),
            [],
        )?;
        transaction.execute(
            &format!("DELETE FROM events WHERE id IN ({DANGLING_FACTS})"),
            [],
        )?;
        transaction.execute(
            "UPDATE events SET superseded_by = NULL
             WHERE superseded_by IS NOT NULL AND superseded_by NOT IN (SELECT id FROM events)",
            [],
        )?;
        transaction.commit()?;
        Ok(removed)
    }

    /// Record a note and hide the records it corrects from search and recall.
    pub fn supersede(&self, note: Observation<'_>, replaces: &[i64]) -> Result<i64> {
        self.supersede_with_sources(note, replaces, &[])?
            .context("a note without sources is always written")
    }

    /// Like [`Store::supersede`], and lists the summaries `sources` as the
    /// ones the note condenses, in the same transaction.
    pub fn supersede_with_sources(
        &self,
        note: Observation<'_>,
        replaces: &[i64],
        sources: &[i64],
    ) -> Result<Option<i64>> {
        let _guard = self.write_guard()?;
        let transaction = self.db.unchecked_transaction()?;
        // A source forgotten since the caller read it must not live on in the note.
        for source in sources {
            let live: bool = transaction.query_row(
                "SELECT EXISTS (SELECT 1 FROM events WHERE id = ?1)",
                [source],
                |row| row.get(0),
            )?;
            if !live {
                return Ok(None);
            }
        }
        ensure!(
            self.insert(note, None)?,
            "a record with this key already exists"
        );
        let id = transaction.last_insert_rowid();
        // Someone else's note replacing a fact ends it, like forgetting it.
        for old in replaces.iter().take(100).filter(|old| **old != id) {
            if note.source != "mib" {
                tombstone(&transaction, *old)?;
            }
            transaction.execute(
                "UPDATE events SET superseded_by = ?1 WHERE id = ?2",
                params![id, old],
            )?;
        }
        for source in sources {
            transaction.execute(
                "INSERT OR IGNORE INTO knowledge_sources VALUES (?1, ?2)",
                params![id, source],
            )?;
        }
        transaction.commit()?;
        Ok(Some(id))
    }

    /// A project with at least `every` summaries newer than the last it was
    /// consolidated at, and its newest summary. Only the index is scanned.
    pub fn due_project(&self, every: i64) -> Result<Option<(String, i64)>> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .query_row(
                "SELECT p.project, (SELECT max(e.id) FROM events e WHERE e.kind = 'summary' AND e.project = p.project)
                 FROM (SELECT DISTINCT project FROM events WHERE kind = 'summary') p
                 WHERE (SELECT count(*) FROM events e WHERE e.kind = 'summary' AND e.project = p.project
                          AND e.id > coalesce((SELECT value FROM memory_meta WHERE key = 'consolidated:' || p.project), 0)) >= ?1
                 ORDER BY 2 DESC LIMIT 1",
                [every],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// The newest summaries of a project that are not superseded, newest first.
    pub fn recent_summaries(&self, project: &str, limit: usize) -> Result<Vec<Record>> {
        self.query(
            &format!(
                "SELECT {RECORD_COLUMNS} FROM events e
                 WHERE e.kind = 'summary' AND e.project = ?1 AND e.superseded_by IS NULL
                 ORDER BY e.id DESC LIMIT ?2"
            ),
            params![project, limit as i64],
        )
    }

    /// Records that the project's summaries up to `newest` have been consolidated.
    pub fn set_consolidated(&self, project: &str, newest: i64) -> Result<()> {
        let _guard = self.write_guard()?;
        self.db.execute(
            "INSERT INTO memory_meta VALUES ('consolidated:' || ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = max(value, excluded.value)",
            params![project, newest],
        )?;
        Ok(())
    }

    /// The project facts that are not superseded, as `(key, record)`, newest
    /// first. Without a project, those of every project.
    pub fn facts(&self, project: Option<&str>) -> Result<Vec<(String, Record)>> {
        let _guard = self.read_guard()?;
        let mut statement = self.db.prepare(&format!(
            "SELECT {RECORD_COLUMNS}, e.event_key FROM events e
             WHERE e.source = 'mib' AND e.kind = 'note' AND e.event_key LIKE 'knowledge:%'
               AND e.superseded_by IS NULL AND (?1 IS NULL OR e.project = ?1)
             ORDER BY e.created_at DESC, e.id DESC"
        ))?;
        let rows = statement.query_map([project], |row| Ok((row.get(11)?, row_record(row)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The summaries a project fact condenses, oldest first.
    pub fn fact_sources(&self, note: i64) -> Result<Vec<i64>> {
        let _guard = self.read_guard()?;
        let mut statement = self.db.prepare_cached(
            "SELECT event_id FROM knowledge_sources WHERE note_id = ?1 ORDER BY event_id",
        )?;
        let rows = statement.query_map([note], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether the user deleted or replaced the fact with this key. The
    /// consolidation pass never writes such a fact again.
    pub fn fact_forgotten(&self, key: &str) -> Result<bool> {
        let _guard = self.read_guard()?;
        Ok(self.db.query_row(
            "SELECT EXISTS (SELECT 1 FROM memory_meta WHERE key = 'forgotten:' || ?1)",
            [key],
            |row| row.get(0),
        )?)
    }

    /// Records after `after`, oldest first, for embedding.
    pub fn texts_after(&self, after: i64, limit: usize) -> Result<Vec<(i64, String, String)>> {
        let _guard = self.read_guard()?;
        let mut statement = self
            .db
            .prepare("SELECT id, workspace, body FROM events WHERE id > ?1 ORDER BY id LIMIT ?2")?;
        let rows = statement.query_map(params![after, limit as i64], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Records after `after` without a vector from `model`, oldest first.
    pub fn unembedded(&self, model: &str, after: i64, limit: usize) -> Result<Vec<PendingText>> {
        let _guard = self.read_guard()?;
        let mut statement = self.db.prepare_cached(
            "SELECT e.id, e.workspace, e.project, e.body FROM events e
             WHERE e.id > ?2
               AND NOT EXISTS (SELECT 1 FROM vectors v WHERE v.event_id = e.id AND v.model = ?1)
             ORDER BY e.id LIMIT ?3",
        )?;
        let rows = statement.query_map(params![model, after, limit as i64], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many records have a vector from `model`.
    pub fn vector_count(&self, model: &str) -> Result<i64> {
        let _guard = self.read_guard()?;
        Ok(self.db.query_row(
            "SELECT count(*) FROM vectors v JOIN events e ON e.id = v.event_id WHERE v.model = ?1",
            [model],
            |row| row.get(0),
        )?)
    }

    pub fn save_vectors(&self, model: &str, vectors: &[(i64, Vec<u8>)]) -> Result<()> {
        let _guard = self.write_guard()?;
        let transaction = self.db.unchecked_transaction()?;
        for (id, vector) in vectors {
            transaction.execute(
                "INSERT INTO vectors VALUES (?1, ?2, ?3)
                 ON CONFLICT(event_id) DO UPDATE SET model = excluded.model, vector = excluded.vector",
                params![id, model, vector],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Every stored vector for `model` with its record's workspace and project.
    /// Workspaces and projects come from `events_scope`, since `events` keeps
    /// them after `body`, and the vectors are read in storage order, so the
    /// rebuild neither reads record bodies nor sorts vectors in a temp file.
    pub fn vectors(&self, model: &str) -> Result<Vec<VectorRow>> {
        let _guard = self.read_guard()?;
        let mut places: HashMap<i64, (String, String)> = self
            .db
            .prepare("SELECT id, workspace, project FROM events INDEXED BY events_scope")?
            .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?
            .collect::<rusqlite::Result<_>>()?;
        // `+model` keeps the scan in `event_id` order instead of following
        // `vectors_model` to each row.
        let mut statement = self
            .db
            .prepare("SELECT event_id, vector FROM vectors WHERE +model = ?1 ORDER BY event_id")?;
        let mut rows = statement.query([model])?;
        let mut vectors = Vec::new();
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            if let Some((workspace, project)) = places.remove(&id) {
                vectors.push((id, workspace, project, row.get(1)?));
            }
        }
        Ok(vectors)
    }

    /// The largest record id, or 0 with no records.
    pub fn newest_event_id(&self) -> Result<i64> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .query_row("SELECT coalesce(max(id), 0) FROM events", [], |row| {
                row.get(0)
            })?)
    }

    /// How many vectors `model` has and the sum of their record ids, read from
    /// `vectors_model` alone. The worker compares it to skip reloading an
    /// unchanged index.
    pub fn vector_fingerprint(&self, model: &str) -> Result<(i64, i64)> {
        let _guard = self.read_guard()?;
        Ok(self.db.query_row(
            "SELECT count(*), coalesce(sum(event_id), 0) FROM vectors WHERE model = ?1",
            [model],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    /// The records for `ids` that still exist and are not superseded, in the given order.
    pub fn live(&self, ids: &[i64]) -> Result<Vec<Record>> {
        self.live_filtered(ids, false)
    }

    pub fn memory_ids(&self) -> Result<HashSet<i64>> {
        let _guard = self.read_guard()?;
        let mut statement = self.db.prepare(&format!(
            "SELECT e.id FROM events e WHERE e.superseded_by IS NULL AND {MEMORY_FILTER}"
        ))?;
        let ids = statement.query_map([], |row| row.get(0))?;
        Ok(ids.collect::<rusqlite::Result<_>>()?)
    }

    pub fn live_filtered(&self, ids: &[i64], memories_only: bool) -> Result<Vec<Record>> {
        let filter = if memories_only { MEMORY_FILTER } else { "1" };
        let _guard = self.read_guard()?;
        let mut statement = self.db.prepare(&format!(
            "SELECT {RECORD_COLUMNS} FROM events e WHERE e.id = ?1 AND e.superseded_by IS NULL AND {filter}"
        ))?;
        let mut records = Vec::new();
        for id in ids.iter().take(100) {
            if let Some(record) = statement.query_row([id], row_record).optional()? {
                records.push(record);
            }
        }
        Ok(records)
    }

    pub fn id_for_key(&self, key: &str) -> Result<Option<i64>> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .query_row("SELECT id FROM events WHERE event_key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    /// Remove lines that start with any prefix from every record (benchmark setup).
    pub fn strip_lines(&self, prefixes: &[&str]) -> Result<()> {
        let _guard = self.write_guard()?;
        let transaction = self.db.unchecked_transaction()?;
        let rows: Vec<(i64, String)> = transaction
            .prepare("SELECT id, body FROM events")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (id, body) in rows {
            let kept = body
                .lines()
                .filter(|line| !prefixes.iter().any(|prefix| line.starts_with(prefix)))
                .collect::<Vec<_>>()
                .join("\n");
            if kept != body {
                transaction.execute(
                    "UPDATE events SET body = ?1 WHERE id = ?2",
                    params![kept, id],
                )?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn was_delivered(&self, source: &str, session: &str, id: i64) -> Result<bool> {
        let _guard = self.read_guard()?;
        Ok(self.db.query_row(
            "SELECT EXISTS (SELECT 1 FROM deliveries WHERE source = ?1 AND session = ?2 AND event_id = ?3)",
            params![source, session, id], |row| row.get(0),
        )?)
    }

    /// Mark `shown` evidence as delivered to a session, plus `matched` records
    /// that led to it, so neither is offered to that session again. `trigger`
    /// is why the delivery happened: `prompt`, `handoff` or `action`.
    pub fn record_delivery(
        &self,
        source: &str,
        session: &str,
        trigger: &str,
        shown: &[&Record],
        matched: &[&Record],
        render: impl FnOnce(&[&Record]) -> Option<String>,
    ) -> Result<Option<String>> {
        let _guard = self.write_guard()?;
        let transaction = self.db.unchecked_transaction()?;
        // Parallel tool calls each read the count before any of them added to it.
        if trigger == "action" {
            let used: i64 = transaction.query_row(
                "SELECT coalesce((SELECT value FROM memory_meta WHERE key = ?1), 0)",
                [action_counter(source, session)],
                |row| row.get(0),
            )?;
            if used >= crate::hooks::ACTION_LIMIT {
                return Ok(None);
            }
        }
        let mut fresh = Vec::new();
        {
            let mut delivered = transaction.prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM deliveries WHERE source = ?1 AND session = ?2 AND event_id = ?3)",
            )?;
            for record in shown {
                if !delivered.query_row(params![source, session, record.id], |row| row.get(0))? {
                    fresh.push(*record);
                }
            }
        }
        let Some(context) = render(&fresh) else {
            return Ok(None);
        };
        for (records, flag) in [(fresh.as_slice(), 1), (matched, 0)] {
            for record in records {
                transaction.execute(
                    "INSERT INTO deliveries(source, session, event_id, shown, delivered_at, \"trigger\")
                       VALUES (?1, ?2, ?3, ?4, CASE WHEN ?4 THEN unixepoch() END, ?5)
                     ON CONFLICT(source, session, event_id) DO UPDATE SET
                       \"trigger\" = CASE WHEN excluded.shown > shown THEN excluded.\"trigger\" ELSE \"trigger\" END,
                       shown = max(shown, excluded.shown),
                       delivered_at = coalesce(excluded.delivered_at, delivered_at)",
                    params![source, session, record.id, flag, trigger],
                )?;
            }
        }
        // The episodes behind a delivered fact are matched, so the session is
        // not sent them again.
        for record in fresh
            .iter()
            .filter(|record| crate::consolidate::is_fact(record))
        {
            transaction.execute(
                "INSERT INTO deliveries(source, session, event_id, shown, \"trigger\")
                   SELECT ?1, ?2, k.event_id, 0, ?3 FROM knowledge_sources k WHERE k.note_id = ?4
                 ON CONFLICT(source, session, event_id) DO NOTHING",
                params![source, session, trigger, record.id],
            )?;
        }
        self.add_metric("context_injections", 1)?;
        self.add_metric("context_bytes", context.len() as i64)?;
        if trigger == "action" {
            self.add_metric("action_injections", 1)?;
            self.add_metric(&action_counter(source, session), 1)?;
        }
        transaction.commit()?;
        Ok(Some(context))
    }

    pub fn bump(&self, metrics: &[(&str, i64)]) -> Result<()> {
        let _guard = self.write_guard()?;
        for (key, amount) in metrics {
            self.add_metric(key, *amount)?;
        }
        Ok(())
    }

    pub fn recent_deliveries(&self) -> Result<Vec<RecentDelivery>> {
        let _guard = self.read_guard()?;
        let mut statement = self.db.prepare(&format!(
            "SELECT {RECORD_COLUMNS}, d.source, d.delivered_at
             FROM deliveries d JOIN events e ON e.id = d.event_id
             WHERE d.delivered_at IS NOT NULL AND d.shown AND e.kind != 'prompt'
               AND e.superseded_by IS NULL
             ORDER BY d.delivered_at DESC, e.id DESC LIMIT 5"
        ))?;
        let rows = statement.query_map([], |row| {
            Ok(RecentDelivery {
                record: row_record(row)?,
                recipient: row.get(11)?,
                delivered_at: row.get(12)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Total raw size behind records, falling back to the stored text.
    pub fn source_size(&self, ids: &[i64]) -> Result<i64> {
        let _guard = self.read_guard()?;
        let mut total = 0;
        for id in ids {
            total += self
                .db
                .query_row(
                    "SELECT coalesce(source_bytes, length(body)) FROM events WHERE id = ?1",
                    [id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .unwrap_or(0);
        }
        Ok(total)
    }

    /// Whether the agent used a recalled summary: a file counts when a later
    /// tool call in the session names its path, a commit when a later tool call
    /// or reply mentions its hash, within the session's next 60 records.
    /// `None` when the summary names no files or commits, so use cannot be seen.
    /// This is the one definition of "used"; [`Store::judge_deliveries`] stores it.
    fn follow_up(
        &self,
        (source, session, delivered_at): (&str, &str, i64),
        body: &str,
    ) -> Result<Option<bool>> {
        let files: Vec<String> = crate::distill::summary_fact(body, "Files: ")
            .into_iter()
            .flat_map(|files| files.split(", "))
            .filter(|file| file.len() > 2)
            .map(str::to_owned)
            .collect();
        let commits: Vec<&str> = crate::distill::summary_fact(body, "Commits: ")
            .into_iter()
            .flat_map(|commits| commits.split("; "))
            .filter_map(|commit| commit.split_whitespace().next())
            .filter(|hash| hash.len() >= 7)
            .collect();
        if files.is_empty() && commits.is_empty() {
            return Ok(None);
        }
        let mut later = self.db.prepare_cached(
            "SELECT kind, body FROM events WHERE source = ?1 AND session = ?2
               AND kind IN ('tool', 'assistant') AND created_at >= ?3
             ORDER BY id LIMIT 60",
        )?;
        let used = later
            .query_map(params![source, session, delivered_at], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .filter_map(Result::ok)
            .any(|(kind, text)| {
                (kind == "tool" && files.iter().any(|file| text.contains(file.as_str())))
                    || commits.iter().any(|hash| text.contains(hash))
            });
        Ok(Some(used))
    }

    /// Judges up to `limit` recalled summaries once their session has 60 later
    /// records or has been quiet for 30 minutes, storing whether the agent
    /// used them in `deliveries.used`. Deliveries at the point of action are
    /// never judged: the edit that triggered one names the recalled file, so it
    /// would count as used by construction. A summary that names no files or
    /// commits can never be checked; its deliveries are marked `-1` so that no
    /// pass reads them again and they never count as judged. Returns how many
    /// deliveries it judged.
    pub fn judge_deliveries(&self, limit: i64) -> Result<usize> {
        let read = self.read_guard()?;
        let mut ready = self.db.prepare(JUDGE_READY_SQL)?;
        let mut rows = ready.query([])?;
        // Rows that cannot be checked cost only parsing, so they do not count
        // toward the limit.
        let mut verdicts: Vec<(i64, i64)> = Vec::new();
        let mut judged = 0;
        while let Some(row) = rows.next()? {
            let (id, source, session, delivered_at, body): (i64, String, String, i64, String) = (
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            );
            match self.follow_up((&source, &session, delivered_at), &body)? {
                Some(used) => {
                    verdicts.push((id, i64::from(used)));
                    judged += 1;
                    if judged == limit {
                        break;
                    }
                }
                None => verdicts.push((id, -1)),
            }
        }
        drop(rows);
        drop(ready);
        drop(read);
        if verdicts.is_empty() {
            return Ok(0);
        }
        // Only the writes hold the lock: one transaction of updates by rowid.
        let _guard = self.write_guard()?;
        let transaction = self.db.unchecked_transaction()?;
        let mut written = 0;
        for (row, used) in verdicts {
            let changed = transaction.execute(
                "UPDATE deliveries SET used = ?1 WHERE rowid = ?2 AND used IS NULL",
                params![used, row],
            )?;
            if used >= 0 {
                written += changed;
            }
        }
        transaction.commit()?;
        Ok(written)
    }

    /// `(used, ignored)` for each record: in how many sessions the agent used
    /// it after a recall, and in how many it did not. Deliveries that were
    /// never judged count for neither.
    pub fn usefulness(&self, ids: &[i64]) -> Result<HashMap<i64, (i64, i64)>> {
        let _guard = self.read_guard()?;
        let mut statement = self.db.prepare_cached(
            "SELECT coalesce(sum(used), 0), count(*) FROM deliveries
             WHERE event_id = ?1 AND used >= 0",
        )?;
        let mut counts = HashMap::new();
        for id in ids {
            let (used, judged): (i64, i64) =
                statement.query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
            counts.insert(*id, (used, judged - used));
        }
        Ok(counts)
    }

    pub fn stats(&self, workspace: Option<&str>) -> Result<Stats> {
        let _guard = self.read_guard()?;
        let scalar = |sql: &str| -> Result<i64> {
            Ok(self
                .db
                .query_row(sql, params![workspace], |row| row.get(0))?)
        };
        let metric = |key: &str| -> Result<i64> {
            Ok(self
                .db
                .query_row(
                    "SELECT value FROM memory_meta WHERE key = ?1",
                    [key],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(0))
        };
        Ok(Stats {
            recall_checked: scalar(
                "SELECT count(*) FROM deliveries d JOIN events e ON e.id = d.event_id
                 WHERE d.used >= 0 AND (?1 IS NULL OR e.workspace = ?1)",
            )?,
            recall_followed: scalar(
                "SELECT count(*) FROM deliveries d JOIN events e ON e.id = d.event_id
                 WHERE d.used = 1 AND (?1 IS NULL OR e.workspace = ?1)",
            )?,
            demoted: scalar(&format!(
                "SELECT count(*) FROM (SELECT d.event_id FROM deliveries d
                 JOIN events e ON e.id = d.event_id
                 WHERE d.used >= 0 AND (?1 IS NULL OR e.workspace = ?1)
                 GROUP BY d.event_id HAVING sum(d.used) = 0 AND count(*) >= {DEMOTED_AFTER})"
            ))?,
            action_injections: metric("action_injections")?,
            workspace: workspace.map(str::to_owned),
            records: scalar("SELECT count(*) FROM events WHERE ?1 IS NULL OR workspace = ?1")?,
            memories: scalar(&format!("SELECT count(*) FROM events e WHERE (?1 IS NULL OR e.workspace = ?1)
                AND e.superseded_by IS NULL AND {MEMORY_FILTER}"))?,
            sessions: scalar(
                "SELECT count(*) FROM (SELECT DISTINCT source, session FROM events
                 WHERE (?1 IS NULL OR workspace = ?1) AND source != 'claude-mem')",
            )?,
            workspaces: scalar(
                "SELECT count(DISTINCT workspace) FROM events WHERE ?1 IS NULL OR workspace = ?1",
            )?,
            sessions_helped: scalar(
                "SELECT count(*) FROM (SELECT DISTINCT d.source, d.session FROM deliveries d
                 JOIN events e ON e.id = d.event_id WHERE d.shown AND (?1 IS NULL OR e.workspace = ?1))",
            )?,
            evidence_delivered: scalar(
                "SELECT count(*) FROM deliveries d JOIN events e ON e.id = d.event_id
                 WHERE d.shown AND e.kind != 'prompt' AND (?1 IS NULL OR e.workspace = ?1)",
            )?,
            evidence_source_bytes: scalar(
                "SELECT coalesce(sum(coalesce(e.source_bytes, length(e.body))), 0)
                 FROM deliveries d JOIN events e ON e.id = d.event_id
                 WHERE d.shown AND e.kind != 'prompt' AND (?1 IS NULL OR e.workspace = ?1)",
            )?,
            context_injections: metric("context_injections")?,
            context_bytes: metric("context_bytes")?,
            mcp_searches: metric("mcp_searches")?,
            mcp_records: metric("mcp_records")?,
            mcp_bytes: metric("mcp_bytes")?,
            mcp_source_bytes: metric("mcp_source_bytes")?,
            observer_tokens: metric("observer_tokens")?,
        })
    }

    fn add_metric(&self, key: &str, amount: i64) -> Result<()> {
        self.db.execute(
            "INSERT INTO memory_meta VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = value + excluded.value",
            params![key, amount],
        )?;
        Ok(())
    }

    pub fn metric(&self, key: &str) -> Result<i64> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .query_row(
                "SELECT value FROM memory_meta WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    pub fn project_of(&self, id: i64) -> Result<String> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .query_row("SELECT project FROM events WHERE id = ?1", [id], |row| {
                row.get(0)
            })?)
    }

    /// Starts a rebuild of earlier local summaries when their format is out
    /// of date. Returns the last reply id whose summary is being rebuilt.
    pub fn summary_refresh_bound(&self) -> Result<i64> {
        let _guard = self.write_guard()?;
        let transaction = self.db.unchecked_transaction()?;
        let meta = |key: &str| -> rusqlite::Result<i64> {
            transaction
                .query_row(
                    "SELECT value FROM memory_meta WHERE key = ?1",
                    [key],
                    |row| row.get(0),
                )
                .optional()
                .map(Option::unwrap_or_default)
        };
        if meta("summary_format")? < SUMMARY_FORMAT {
            transaction.execute(
                "INSERT INTO memory_meta VALUES ('summary_refresh', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = max(value, excluded.value)",
                [meta("observe_cursor")?],
            )?;
            transaction.execute_batch(&format!(
                "INSERT INTO memory_meta VALUES ('summary_format', {SUMMARY_FORMAT})
                   ON CONFLICT(key) DO UPDATE SET value = excluded.value;
                 UPDATE memory_meta SET value = 0 WHERE key = 'observe_cursor';"
            ))?;
        }
        let bound = meta("summary_refresh")?;
        transaction.commit()?;
        Ok(bound)
    }

    /// Moves the observation cursor past `anchor` without writing a summary.
    pub fn skip_observation(&self, anchor: &Record) -> Result<()> {
        let _guard = self.write_guard()?;
        self.db.execute(
            "INSERT INTO memory_meta VALUES ('observe_cursor', ?1)
             ON CONFLICT(key) DO UPDATE SET value = max(value, excluded.value)",
            [anchor.id],
        )?;
        Ok(())
    }

    pub fn observe_next(&self) -> Result<Option<Record>> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .query_row(
                &format!(
                    "SELECT {RECORD_COLUMNS} FROM events e WHERE e.kind = 'assistant'
               AND e.id > coalesce((SELECT value FROM memory_meta WHERE key = 'observe_cursor'), 0)
             ORDER BY e.id LIMIT 1"
                ),
                [],
                row_record,
            )
            .optional()?)
    }

    pub fn finish_observation(
        &self,
        anchor: &Record,
        summary: Observation<'_>,
        reported_tokens: i64,
        replace: bool,
        index: SummaryIndex<'_>,
    ) -> Result<()> {
        let _guard = self.write_guard()?;
        let transaction = self.db.unchecked_transaction()?;
        // A turn forgotten while it was being summarized gets no summary:
        // forgetting any of its records leaves this tombstone.
        let forgotten: bool = transaction.query_row(
            "SELECT EXISTS (SELECT 1 FROM memory_meta WHERE key = 'forgotten:summary:' || ?1)",
            [anchor.id],
            |row| row.get(0),
        )?;
        let inserted = !forgotten && self.insert(summary, Some(anchor.created_at))?;
        if inserted {
            self.add_metric("observer_tokens", reported_tokens)?;
        } else if replace && !forgotten {
            transaction.execute(
                "UPDATE events SET body = ?1
                 WHERE source = ?2 AND session = ?3 AND event_key = ?4 AND body != ?1",
                params![summary.body, summary.source, summary.session, summary.key],
            )?;
        }
        if !forgotten && (inserted || replace || !index.marks.is_empty()) {
            let id: Option<i64> = transaction
                .query_row(
                    "SELECT id FROM events WHERE source = ?1 AND session = ?2 AND event_key = ?3",
                    params![summary.source, summary.session, summary.key],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = id {
                if inserted || replace {
                    index_summary(&transaction, id, index.files, index.commits)?;
                }
                for (target, status) in index.marks {
                    // A summary never rules on itself, except through a later prompt.
                    let by = target.map(|_| id);
                    mark_summary(&transaction, target.unwrap_or(id), status, by)?;
                }
            }
        }
        transaction.execute(
            "INSERT INTO memory_meta VALUES ('observe_cursor', ?1)
             ON CONFLICT(key) DO UPDATE SET value = max(value, excluded.value)",
            [anchor.id],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn export(&self, mut output: impl std::io::Write) -> Result<()> {
        let _guard = self.read_guard()?;
        let mut statement = self.db.prepare(&format!(
            "SELECT {RECORD_COLUMNS} FROM events e ORDER BY e.id"
        ))?;
        let rows = statement.query_map([], row_record)?;
        for row in rows {
            serde_json::to_writer(&mut output, &row?)?;
            writeln!(output)?;
        }
        Ok(())
    }

    pub fn counts(&self) -> Result<std::collections::BTreeMap<String, i64>> {
        let _guard = self.read_guard()?;
        let mut statement = self
            .db
            .prepare("SELECT kind, count(*) FROM events GROUP BY kind ORDER BY kind")?;
        Ok(statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn query(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Record>> {
        let _guard = self.read_guard()?;
        Ok(self
            .db
            .prepare(sql)?
            .query_map(params, row_record)?
            .collect::<rusqlite::Result<_>>()?)
    }
}

/// The full-text phrase that finds summaries listing `check`: its words in
/// order, or nothing for a command without any.
fn check_phrase(check: &str) -> Option<String> {
    let words: Vec<String> = check
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .take(24)
        .map(str::to_lowercase)
        .collect();
    (!words.is_empty()).then(|| format!("\"{}\"", words.join(" ")))
}

/// Newest summaries of a project, outside one session, matching a phrase.
/// The 50 newest candidates are enough: the caller applies the exact test.
fn running_check_sql() -> String {
    format!(
        "SELECT {RECORD_COLUMNS} FROM event_search JOIN events e ON e.id = event_search.rowid
         WHERE event_search MATCH ?2 AND e.kind = 'summary' AND e.project = ?1
           AND e.superseded_by IS NULL AND NOT (e.source = ?3 AND e.session = ?4)
         ORDER BY e.created_at DESC, e.id DESC LIMIT 50"
    )
}

/// The metric that counts a session's recalls at the point of action.
fn action_counter(source: &str, session: &str) -> String {
    format!("action:{source}:{session}")
}

/// Remembers the key of record `id` when it is a project fact or a work
/// summary, so that the worker does not write it again.
fn tombstone(db: &Connection, id: i64) -> rusqlite::Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO memory_meta
           SELECT 'forgotten:' || event_key, 1 FROM events
           WHERE id = ?1 AND ((source = 'mib' AND kind = 'note' AND event_key LIKE 'knowledge:%')
             OR (kind = 'summary' AND event_key LIKE 'summary:%'))",
        [id],
    )?;
    Ok(())
}

/// The summaries of the turn that prompt, tool record or reply `id` belongs
/// to: those of the session's replies from `id` up to its next prompt. Each
/// reply gets a tombstone, so a summary still being written is dropped too.
fn forget_turn_summaries(db: &Connection, id: i64) -> rusqlite::Result<Vec<i64>> {
    let replies: Vec<(i64, Option<i64>)> = db
        .prepare_cached(
            "SELECT a.id, s.id FROM events t
             JOIN events a ON a.source = t.source AND a.session = t.session AND a.kind = 'assistant'
               AND a.id >= t.id AND a.id < coalesce((
                 SELECT min(p.id) FROM events p WHERE p.source = t.source AND p.session = t.session
                   AND p.kind = 'prompt' AND p.id > t.id), 9223372036854775807)
             LEFT JOIN events s ON s.source = a.source AND s.session = a.session
               AND s.event_key = 'summary:' || a.id
             WHERE t.id = ?1 AND t.kind IN ('prompt', 'tool', 'assistant')",
        )?
        .query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut summaries = Vec::new();
    for (reply, summary) in replies {
        db.execute(
            "INSERT OR IGNORE INTO memory_meta VALUES ('forgotten:summary:' || ?1, 1)",
            [reply],
        )?;
        summaries.extend(summary);
    }
    Ok(summaries)
}

/// Replaces the index rows of summary `id` with `files` and `commits`.
fn index_summary(
    db: &Connection,
    id: i64,
    files: &[impl AsRef<str>],
    commits: &[impl AsRef<str>],
) -> rusqlite::Result<()> {
    db.execute("DELETE FROM summary_files WHERE event_id = ?1", [id])?;
    db.execute("DELETE FROM summary_commits WHERE event_id = ?1", [id])?;
    let mut file = db.prepare_cached("INSERT OR IGNORE INTO summary_files VALUES (?1, ?2)")?;
    for path in files {
        file.execute(params![path.as_ref(), id])?;
    }
    let mut commit = db.prepare_cached("INSERT OR IGNORE INTO summary_commits VALUES (?1, ?2)")?;
    for hash in commits {
        commit.execute(params![hash.as_ref(), id])?;
    }
    Ok(())
}

/// Records `status` on summary `id`. `reverted` outranks `disputed`.
fn mark_summary(db: &Connection, id: i64, status: &str, by: Option<i64>) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO summary_status VALUES (?1, ?2, ?3)
         ON CONFLICT(event_id) DO UPDATE SET status = excluded.status, by_event_id = excluded.by_event_id
         WHERE summary_status.status != 'reverted' OR excluded.status = 'reverted'",
        params![id, status, by],
    )?;
    Ok(())
}

fn connect(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_millis(900))?;
    // Forgotten records are overwritten, not left readable on free pages.
    db.pragma_update(None, "secure_delete", true)?;
    sync_for_journal(&db)?;
    Ok(db)
}

/// With WAL, `NORMAL` syncs at checkpoints instead of on every commit, which
/// cost a hook 20 to 60 ms in fsyncs. A crash of mib cannot lose a commit; a
/// power loss can lose the last ones but cannot corrupt the database. Rollback
/// journaling keeps `FULL`, which it needs to stay consistent.
fn sync_for_journal(db: &Connection) -> Result<()> {
    let mode: String = db.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    let level = if mode.eq_ignore_ascii_case("wal") {
        "NORMAL"
    } else {
        "FULL"
    };
    db.pragma_update(None, "synchronous", level)?;
    Ok(())
}

fn open_lock(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?)
}

fn lock_database(file: &File, exclusive: bool) -> Result<DatabaseGuard<'_>> {
    if exclusive {
        file.lock()?;
    } else {
        file.lock_shared()?;
    }
    Ok(DatabaseGuard(file))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn network_filesystem(dir: &Path) -> bool {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};

    let Ok(path) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stats = MaybeUninit::<libc::statfs>::uninit();
    // The C string lives through the call. statfs writes a complete output on success.
    if unsafe { libc::statfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return false;
    }
    let stats = unsafe { stats.assume_init() };
    #[cfg(target_os = "linux")]
    return stats.f_type == libc::NFS_SUPER_MAGIC
        || matches!(stats.f_type as u32, 0xff534d42 | 0xfe534d42);
    #[cfg(target_os = "macos")]
    {
        // Darwin's statfs supplies the filesystem name as a NUL-terminated C string.
        let name = unsafe { std::ffi::CStr::from_ptr(stats.f_fstypename.as_ptr()) };
        matches!(name.to_bytes(), b"nfs" | b"smbfs")
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn network_filesystem(_dir: &Path) -> bool {
    false
}

fn row_record(row: &Row<'_>) -> rusqlite::Result<Record> {
    Ok(Record {
        id: row.get(0)?,
        source: row.get(1)?,
        session: row.get(2)?,
        kind: row.get(3)?,
        body: row.get(4)?,
        workspace: row.get(5)?,
        head: row.get(6)?,
        created_at: row.get(7)?,
        turn_id: row.get(8)?,
        project: row.get(9)?,
        git_ref: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every prompt runs these. Reading a record they filter on reads its
    /// whole body, which made prompt hooks take seconds on a busy disk.
    #[test]
    fn prompt_recall_filters_on_indexes_without_reading_records() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&Storage::resolve(Some(temp.path().join("data")))?)?;
        let plan = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> Result<Vec<String>> {
            Ok(store
                .db
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?
                .query_map(params, |row| row.get(3))?
                .collect::<rusqlite::Result<_>>()?)
        };
        let recall = plan(&recall_sql(), &[&"word", &"p", &"r", &"s", &"x"])?;
        let rarity = plan(RARITY_SCOPE_SQL, &[&"p", &"s", &"x"])?;
        // The worker's judge pass runs every 30 seconds.
        let judge = plan(JUDGE_READY_SQL, &[])?;
        assert!(
            judge
                .iter()
                .filter(|step| step.starts_with("SEARCH l "))
                .all(|step| step.contains("COVERING INDEX events_activity")),
            "{judge:?}"
        );
        for step in recall.iter().chain(&rarity) {
            if step.starts_with("SEARCH s ")
                || step.starts_with("SEARCH e ")
                || step.starts_with("SEARCH r ")
            {
                assert!(
                    step.contains("COVERING INDEX") || step.contains("INTEGER PRIMARY KEY"),
                    "{step}"
                );
            }
            assert!(
                !["SCAN e", "SCAN s", "SCAN r"]
                    .iter()
                    .any(|scan| step == scan || step.starts_with(&format!("{scan} "))),
                "{step}"
            );
        }
        // Only the kept matches are read in full, after the limit.
        let full_read = recall
            .iter()
            .position(|step| step.contains("INTEGER PRIMARY KEY"));
        let scope = recall
            .iter()
            .position(|step| step.contains("COVERING INDEX events_scope"));
        assert!(scope < full_read && full_read.is_some(), "{recall:?}");
        assert!(
            rarity
                .iter()
                .any(|step| step.contains("COVERING INDEX events_turn")),
            "{rarity:?}"
        );
        Ok(())
    }

    #[test]
    fn vectors_load_with_their_places_and_the_fingerprint_tracks_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&Storage::resolve(Some(temp.path().join("data")))?)?;
        let workspace = Workspace::read(temp.path());
        for body in ["first record", "second record", "third record"] {
            store.record(Observation {
                source: "manual",
                session: "fixture",
                key: None,
                turn_id: None,
                kind: "note",
                body,
                workspace: &workspace,
                source_bytes: None,
            })?;
        }
        let ids: Vec<i64> = store
            .db
            .prepare("SELECT id FROM events ORDER BY id")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(store.vector_fingerprint("m")?, (0, 0));
        // Saved out of order, with one vector from another model.
        store.save_vectors("m", &[(ids[2], vec![3]), (ids[0], vec![1])])?;
        store.save_vectors("other", &[(ids[1], vec![2])])?;
        let loaded = store.vectors("m")?;
        assert_eq!(
            loaded,
            vec![
                (
                    ids[0],
                    workspace.root.clone(),
                    workspace.project.clone(),
                    vec![1]
                ),
                (
                    ids[2],
                    workspace.root.clone(),
                    workspace.project.clone(),
                    vec![3]
                ),
            ]
        );
        let before = store.vector_fingerprint("m")?;
        assert_eq!(before, (2, ids[0] + ids[2]));
        store.forget(&[ids[2]])?;
        assert_ne!(store.vector_fingerprint("m")?, before);
        assert_eq!(store.vectors("m")?.len(), 1);
        Ok(())
    }

    #[test]
    fn wal_connections_sync_at_checkpoints_and_rollback_ones_on_commit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let storage = Storage::resolve(Some(temp.path().join("data")))?;
        let synchronous = |store: &Store| -> Result<i64> {
            Ok(store
                .db
                .pragma_query_value(None, "synchronous", |row| row.get(0))?)
        };
        let store = Store::open(&storage)?;
        assert_eq!(store.journal_mode()?, "wal");
        assert_eq!(synchronous(&store)?, 1, "NORMAL");
        drop(store);
        let mut store = Store::open(&storage)?;
        store.rollback = true;
        let store = store.configure_journal(&storage)?;
        assert_eq!(store.journal_mode()?, "delete");
        assert_eq!(synchronous(&store)?, 2, "FULL");
        Ok(())
    }

    #[test]
    fn a_query_past_its_budget_is_interrupted_and_later_ones_run() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&Storage::resolve(Some(temp.path().join("data")))?)?;
        let slow = store.within(std::time::Duration::from_millis(50), || {
            store.db.query_row(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n",
                [],
                |row| row.get::<_, i64>(0),
            )
        });
        assert!(matches!(
            slow,
            Err(rusqlite::Error::SqliteFailure(failure, _))
                if failure.code == rusqlite::ErrorCode::OperationInterrupted
        ));
        let fast = store.within(std::time::Duration::from_secs(5), || {
            store
                .db
                .query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
        })?;
        assert_eq!(fast, 1);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(
            store
                .db
                .query_row("SELECT 2", [], |row| row.get::<_, i64>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn checkpointing_a_legacy_wal_preserves_memory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let storage = Storage::resolve(Some(temp.path().join("data")))?;
        let mut store = Store::open(&storage)?;
        let current: String = store
            .db
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        assert_eq!(current, "wal");
        let workspace = Workspace::read(temp.path());
        store.record(Observation {
            source: "manual",
            session: "fixture",
            key: None,
            turn_id: None,
            kind: "note",
            body: "Preserve the existing observation",
            workspace: &workspace,
            source_bytes: None,
        })?;

        store.rollback = true;
        let store = store.configure_journal(&storage)?;
        assert_eq!(store.journal_mode()?, "delete");
        let history = store.search(None, Some(&workspace.root), 2)?;
        assert_eq!(history[0].body, "Preserve the existing observation");
        let integrity: String = store
            .db
            .pragma_query_value(None, "quick_check", |row| row.get(0))?;
        assert_eq!(integrity, "ok");
        Ok(())
    }

    fn summary<'a>(workspace: &'a Workspace, turn: &'a str, body: &'a str) -> Observation<'a> {
        Observation {
            source: "claude",
            session: "s",
            key: Some(turn),
            turn_id: None,
            kind: "summary",
            body,
            workspace,
            source_bytes: None,
        }
    }

    fn anchor(workspace: &Workspace) -> Record {
        Record {
            id: 1,
            source: "claude".into(),
            session: "s".into(),
            kind: "assistant".into(),
            body: String::new(),
            workspace: workspace.root.clone(),
            head: None,
            created_at: 100,
            turn_id: None,
            project: workspace.project.clone(),
            git_ref: None,
        }
    }

    #[test]
    fn a_rebuilt_summary_replaces_its_index_rows_and_lookups_skip_stale_and_foreign_ones()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&Storage::resolve(Some(temp.path().join("data")))?)?;
        let workspace = Workspace::read(temp.path());
        let other = Workspace {
            project: "/elsewhere/.git".into(),
            ..workspace.clone()
        };
        let anchor = anchor(&workspace);
        let first = ["src/a.rs".to_owned(), "src/b.rs".to_owned()];
        store.finish_observation(
            &anchor,
            summary(&workspace, "summary:1", "Change: one"),
            0,
            false,
            SummaryIndex {
                files: &first,
                commits: &["abc1234"],
                marks: &[],
            },
        )?;
        let id = store.summaries_touching(&workspace.project, "src/a.rs", 5)?[0].id;
        assert_eq!(
            store.summaries_touching(&workspace.project, "src/b.rs", 5)?[0].id,
            id
        );
        assert!(
            store
                .summaries_touching(&other.project, "src/a.rs", 5)?
                .is_empty()
        );

        store.finish_observation(
            &anchor,
            summary(&workspace, "summary:1", "Change: two"),
            0,
            true,
            SummaryIndex {
                files: &["src/b.rs".to_owned(), "src/c.rs".to_owned()],
                commits: &["def5678"],
                marks: &[],
            },
        )?;
        assert!(
            store
                .summaries_touching(&workspace.project, "src/a.rs", 5)?
                .is_empty()
        );
        assert_eq!(
            store.summaries_touching(&workspace.project, "src/c.rs", 5)?[0].body,
            "Change: two"
        );
        assert!(
            store
                .summaries_with_commit(&workspace.project, "abc1234ffff")?
                .is_empty()
        );
        let full = "def5678aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(
            store.summaries_with_commit(&workspace.project, full)?[0].id,
            id
        );
        assert_eq!(
            store.summaries_with_commit(&workspace.project, "def5678")?[0].id,
            id,
            "a short hash matches too"
        );
        assert!(
            store
                .summaries_with_commit(&workspace.project, "def567")?
                .is_empty()
        );
        assert!(
            store
                .summaries_with_commit(&other.project, full)?
                .is_empty()
        );

        store
            .db
            .execute("UPDATE events SET superseded_by = 99", [])?;
        assert!(
            store
                .summaries_touching(&workspace.project, "src/c.rs", 5)?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn summary_marks_keep_reverted_over_disputed_and_go_with_either_summary() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&Storage::resolve(Some(temp.path().join("data")))?)?;
        let workspace = Workspace::read(temp.path());
        let finish = |reply: i64, marks: &[(Option<i64>, &'static str)]| -> Result<i64> {
            let anchor = Record {
                id: reply,
                ..anchor(&workspace)
            };
            let key = format!("summary:{reply}");
            store.finish_observation(
                &anchor,
                summary(&workspace, &key, "Change: x"),
                0,
                false,
                SummaryIndex {
                    files: &[],
                    commits: &[],
                    marks,
                },
            )?;
            Ok(store
                .db
                .query_row("SELECT id FROM events WHERE event_key = ?1", [key], |row| {
                    row.get(0)
                })?)
        };
        let first = finish(1, &[])?;
        let second = finish(2, &[(Some(first), "reverted"), (None, "disputed")])?;
        let third = finish(3, &[(Some(first), "disputed")])?;
        let statuses = store.summary_statuses(&[first, second, third])?;
        assert_eq!(statuses[&first], ("reverted".to_owned(), Some(second)));
        assert_eq!(statuses[&second], ("disputed".to_owned(), None));
        assert!(!statuses.contains_key(&third));
        store
            .db
            .execute("DELETE FROM events WHERE id = ?1", [second])?;
        assert!(store.summary_statuses(&[first, second])?.is_empty());
        Ok(())
    }

    #[test]
    fn a_summary_with_only_an_abandoned_line_counts_as_a_memory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&Storage::resolve(Some(temp.path().join("data")))?)?;
        let workspace = Workspace::read(temp.path());
        let body = "Change: Rework retries\nAbandoned: ran `git reset --hard` after editing a.rs\nOutcome: Done.\nEvidence [#9]";
        store.finish_observation(
            &anchor(&workspace),
            summary(&workspace, "summary:1", body),
            0,
            false,
            SummaryIndex {
                files: &[],
                commits: &[],
                marks: &[],
            },
        )?;
        let id: i64 = store.db.query_row(
            "SELECT id FROM events WHERE event_key = 'summary:1'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(store.live_filtered(&[id], true)?.len(), 1);
        let plain = body.replace("Abandoned: ran `git reset --hard` after editing a.rs\n", "");
        store.db.execute("UPDATE events SET body = ?1", [plain])?;
        assert!(store.live_filtered(&[id], true)?.is_empty());
        Ok(())
    }

    #[test]
    fn the_check_lookup_reads_the_full_text_index_and_never_scans_events() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&Storage::resolve(Some(temp.path().join("data")))?)?;
        let workspace = Workspace::read(temp.path());
        store.finish_observation(
            &anchor(&workspace),
            summary(
                &workspace,
                "summary:1",
                "Change: one\nChecks: `cargo test retry_loop` → failed\nEvidence #1",
            ),
            0,
            false,
            SummaryIndex {
                files: &[],
                commits: &[],
                marks: &[],
            },
        )?;
        let found = |check: &str, source: &str| {
            store
                .summaries_running_check(&workspace.project, check, source, "s", 5)
                .map(|records| records.len())
        };
        assert_eq!(found("cargo test retry_loop", "codex")?, 1);
        assert_eq!(found("cargo test retry_loop", "claude")?, 0, "same session");
        assert_eq!(found("cargo test retry", "codex")?, 0, "exact command only");

        let plan: Vec<String> = store
            .db
            .prepare(&format!("EXPLAIN QUERY PLAN {}", running_check_sql()))?
            .query_map(params!["p", "\"a b\"", "x", "y"], |row| row.get(3))?
            .collect::<rusqlite::Result<_>>()?;
        assert!(
            plan.iter().any(|step| step.contains("VIRTUAL TABLE")),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|step| step.starts_with("SCAN events")
                || step == "SCAN e"
                || step.starts_with("SCAN e ")),
            "{plan:?}"
        );
        Ok(())
    }
}
