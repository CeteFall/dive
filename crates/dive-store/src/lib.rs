use chrono::{DateTime, Utc};
use dive_proto::{ThreadEvent, ThreadId, ThreadSummary, WhaleId};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::sync::Mutex;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("invalid uuid in database: {0}")]
    Uuid(#[from] uuid::Error),
    #[error("invalid timestamp in database: {0}")]
    Chrono(#[from] chrono::ParseError),
    #[error("thread {0:?} not found")]
    ThreadNotFound(ThreadId),
}

pub trait EventStore: Send + Sync {
    fn upsert_thread(&self, summary: &ThreadSummary) -> Result<(), StoreError>;
    fn get_thread(&self, thread_id: ThreadId) -> Result<Option<ThreadSummary>, StoreError>;
    fn list_threads(&self) -> Result<Vec<ThreadSummary>, StoreError>;
    fn rename_thread(&self, thread_id: ThreadId, title: &str) -> Result<ThreadSummary, StoreError>;
    fn set_thread_pinned(
        &self,
        thread_id: ThreadId,
        pinned: bool,
    ) -> Result<ThreadSummary, StoreError>;
    fn set_thread_archived(
        &self,
        thread_id: ThreadId,
        archived: bool,
    ) -> Result<ThreadSummary, StoreError>;
    fn set_thread_snoozed(
        &self,
        thread_id: ThreadId,
        snoozed_until: Option<DateTime<Utc>>,
    ) -> Result<ThreadSummary, StoreError>;
    fn set_thread_shared(
        &self,
        thread_id: ThreadId,
        shared_in_ocean: bool,
    ) -> Result<ThreadSummary, StoreError>;
    fn duplicate_thread(&self, thread_id: ThreadId) -> Result<ThreadSummary, StoreError>;
    fn delete_thread(&self, thread_id: ThreadId) -> Result<(), StoreError>;
    fn append_event(&self, thread_id: ThreadId, event: &ThreadEvent) -> Result<i64, StoreError>;
    fn append_events(&self, thread_id: ThreadId, events: &[ThreadEvent]) -> Result<(), StoreError> {
        for ev in events {
            self.append_event(thread_id, ev)?;
        }
        Ok(())
    }
    fn load_events(&self, thread_id: ThreadId) -> Result<Vec<ThreadEvent>, StoreError>;
    fn record_audit(&self, actor: &WhaleId, action: &str, detail: &str) -> Result<(), StoreError>;
}

pub struct SqliteStore {
    conn: Mutex<Connection>,
}

impl SqliteStore {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, StoreError> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS threads (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                worktree TEXT,
                project_root TEXT,
                worktree_branch TEXT,
                managed_worktree INTEGER NOT NULL DEFAULT 0,
                shared_in_ocean INTEGER NOT NULL DEFAULT 0,
                pinned INTEGER NOT NULL DEFAULT 0,
                archived INTEGER NOT NULL DEFAULT 0,
                snoozed_until TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS thread_events (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                thread_id TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_thread_events_thread
                ON thread_events (thread_id, seq);
            CREATE TABLE IF NOT EXISTS audit_log (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                actor TEXT NOT NULL,
                action TEXT NOT NULL,
                detail TEXT NOT NULL,
                created_at TEXT NOT NULL
            );",
        )?;

        // Idempotent migration for existing SQLite databases created before pinned/archived/worktree columns existed.
        let _ = conn.execute(
            "ALTER TABLE threads ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE threads ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute("ALTER TABLE threads ADD COLUMN project_root TEXT", []);
        let _ = conn.execute("ALTER TABLE threads ADD COLUMN worktree_branch TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE threads ADD COLUMN managed_worktree INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute("ALTER TABLE threads ADD COLUMN snoozed_until TEXT", []);

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn parse_summary_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawSummaryRow> {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get(6)?,
            row.get(7)?,
            row.get(8)?,
            row.get(9)?,
            row.get(10)?,
            row.get(11)?,
        ))
    }

    fn build_summary(raw: RawSummaryRow) -> Result<ThreadSummary, StoreError> {
        let (
            id_s,
            title,
            worktree,
            project_root,
            worktree_branch,
            managed_worktree,
            shared,
            pinned,
            archived,
            snoozed_s,
            created_s,
            updated_s,
        ) = raw;
        let snoozed_until = match snoozed_s {
            Some(s) if !s.trim().is_empty() => {
                Some(DateTime::parse_from_rfc3339(&s)?.with_timezone(&Utc))
            }
            _ => None,
        };
        Ok(ThreadSummary {
            id: ThreadId(Uuid::parse_str(&id_s)?),
            title,
            worktree,
            project_root,
            worktree_branch,
            managed_worktree: managed_worktree != 0,
            shared_in_ocean: shared != 0,
            pinned: pinned != 0,
            archived: archived != 0,
            snoozed_until,
            created_at: DateTime::parse_from_rfc3339(&created_s)?.with_timezone(&Utc),
            updated_at: DateTime::parse_from_rfc3339(&updated_s)?.with_timezone(&Utc),
        })
    }

    fn fetch_thread_locked(
        conn: &Connection,
        thread_id: ThreadId,
    ) -> Result<Option<ThreadSummary>, StoreError> {
        let raw = conn
            .query_row(
                "SELECT id, title, worktree, project_root, worktree_branch, managed_worktree, shared_in_ocean, pinned, archived, snoozed_until, created_at, updated_at
                 FROM threads WHERE id = ?1",
                params![thread_id.0.to_string()],
                Self::parse_summary_row,
            )
            .optional()?;
        match raw {
            Some(r) => Ok(Some(Self::build_summary(r)?)),
            None => Ok(None),
        }
    }
}

type RawSummaryRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    i64,
    i64,
    i64,
    Option<String>,
    String,
    String,
);

impl EventStore for SqliteStore {
    fn upsert_thread(&self, summary: &ThreadSummary) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO threads (id, title, worktree, project_root, worktree_branch, managed_worktree, shared_in_ocean, pinned, archived, snoozed_until, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                worktree = excluded.worktree,
                project_root = excluded.project_root,
                worktree_branch = excluded.worktree_branch,
                managed_worktree = excluded.managed_worktree,
                shared_in_ocean = excluded.shared_in_ocean,
                pinned = excluded.pinned,
                archived = excluded.archived,
                snoozed_until = excluded.snoozed_until,
                updated_at = excluded.updated_at",
            params![
                summary.id.0.to_string(),
                summary.title,
                summary.worktree,
                summary.project_root,
                summary.worktree_branch,
                if summary.managed_worktree { 1i64 } else { 0i64 },
                if summary.shared_in_ocean { 1i64 } else { 0i64 },
                if summary.pinned { 1i64 } else { 0i64 },
                if summary.archived { 1i64 } else { 0i64 },
                summary.snoozed_until.map(|dt| dt.to_rfc3339()),
                summary.created_at.to_rfc3339(),
                summary.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    fn get_thread(&self, thread_id: ThreadId) -> Result<Option<ThreadSummary>, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        Self::fetch_thread_locked(&conn, thread_id)
    }

    fn list_threads(&self) -> Result<Vec<ThreadSummary>, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, title, worktree, project_root, worktree_branch, managed_worktree, shared_in_ocean, pinned, archived, snoozed_until, created_at, updated_at
             FROM threads ORDER BY pinned DESC, updated_at DESC",
        )?;
        let rows = stmt.query_map([], Self::parse_summary_row)?;

        let mut out = Vec::new();
        for row in rows {
            out.push(Self::build_summary(row?)?);
        }
        Ok(out)
    }

    fn rename_thread(&self, thread_id: ThreadId, title: &str) -> Result<ThreadSummary, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let updated = conn.execute(
            "UPDATE threads SET title = ?1, updated_at = ?2 WHERE id = ?3",
            params![title, Utc::now().to_rfc3339(), thread_id.0.to_string()],
        )?;
        if updated == 0 {
            return Err(StoreError::ThreadNotFound(thread_id));
        }
        Self::fetch_thread_locked(&conn, thread_id)?.ok_or(StoreError::ThreadNotFound(thread_id))
    }

    fn set_thread_pinned(
        &self,
        thread_id: ThreadId,
        pinned: bool,
    ) -> Result<ThreadSummary, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let updated = conn.execute(
            "UPDATE threads SET pinned = ?1, archived = CASE WHEN ?1 = 1 THEN 0 ELSE archived END, snoozed_until = CASE WHEN ?1 = 1 THEN NULL ELSE snoozed_until END, updated_at = ?2 WHERE id = ?3",
            params![
                if pinned { 1i64 } else { 0i64 },
                Utc::now().to_rfc3339(),
                thread_id.0.to_string()
            ],
        )?;
        if updated == 0 {
            return Err(StoreError::ThreadNotFound(thread_id));
        }
        Self::fetch_thread_locked(&conn, thread_id)?.ok_or(StoreError::ThreadNotFound(thread_id))
    }

    fn set_thread_archived(
        &self,
        thread_id: ThreadId,
        archived: bool,
    ) -> Result<ThreadSummary, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let updated = conn.execute(
            "UPDATE threads SET archived = ?1, pinned = CASE WHEN ?1 = 1 THEN 0 ELSE pinned END, snoozed_until = CASE WHEN ?1 = 1 THEN NULL ELSE snoozed_until END, updated_at = ?2 WHERE id = ?3",
            params![
                if archived { 1i64 } else { 0i64 },
                Utc::now().to_rfc3339(),
                thread_id.0.to_string()
            ],
        )?;
        if updated == 0 {
            return Err(StoreError::ThreadNotFound(thread_id));
        }
        Self::fetch_thread_locked(&conn, thread_id)?.ok_or(StoreError::ThreadNotFound(thread_id))
    }

    fn set_thread_snoozed(
        &self,
        thread_id: ThreadId,
        snoozed_until: Option<DateTime<Utc>>,
    ) -> Result<ThreadSummary, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let is_snoozing = snoozed_until.is_some();
        let updated = conn.execute(
            "UPDATE threads
             SET snoozed_until = ?1,
                 pinned = CASE WHEN ?2 = 1 THEN 0 ELSE pinned END,
                 archived = CASE WHEN ?2 = 1 THEN 0 ELSE archived END,
                 updated_at = ?3
             WHERE id = ?4",
            params![
                snoozed_until.map(|dt| dt.to_rfc3339()),
                if is_snoozing { 1i64 } else { 0i64 },
                Utc::now().to_rfc3339(),
                thread_id.0.to_string()
            ],
        )?;
        if updated == 0 {
            return Err(StoreError::ThreadNotFound(thread_id));
        }
        Self::fetch_thread_locked(&conn, thread_id)?.ok_or(StoreError::ThreadNotFound(thread_id))
    }

    fn set_thread_shared(
        &self,
        thread_id: ThreadId,
        shared_in_ocean: bool,
    ) -> Result<ThreadSummary, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let updated = conn.execute(
            "UPDATE threads SET shared_in_ocean = ?1, updated_at = ?2 WHERE id = ?3",
            params![
                if shared_in_ocean { 1i64 } else { 0i64 },
                Utc::now().to_rfc3339(),
                thread_id.0.to_string()
            ],
        )?;
        if updated == 0 {
            return Err(StoreError::ThreadNotFound(thread_id));
        }
        Self::fetch_thread_locked(&conn, thread_id)?.ok_or(StoreError::ThreadNotFound(thread_id))
    }

    fn duplicate_thread(&self, thread_id: ThreadId) -> Result<ThreadSummary, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let orig = Self::fetch_thread_locked(&conn, thread_id)?
            .ok_or(StoreError::ThreadNotFound(thread_id))?;

        let new_id = ThreadId::new();
        let now = Utc::now();
        let new_summary = ThreadSummary {
            id: new_id,
            title: format!("{} (Copy)", orig.title),
            worktree: orig.worktree.clone(),
            project_root: orig.project_root.clone(),
            worktree_branch: orig.worktree_branch.clone(),
            managed_worktree: false,
            shared_in_ocean: false,
            pinned: false,
            archived: false,
            snoozed_until: None,
            created_at: now,
            updated_at: now,
        };

        conn.execute(
            "INSERT INTO threads (id, title, worktree, project_root, worktree_branch, managed_worktree, shared_in_ocean, pinned, archived, snoozed_until, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, 0, 0, NULL, ?6, ?7)",
            params![
                new_id.0.to_string(),
                new_summary.title,
                new_summary.worktree,
                new_summary.project_root,
                new_summary.worktree_branch,
                now.to_rfc3339(),
                now.to_rfc3339(),
            ],
        )?;

        let mut stmt = conn.prepare(
            "SELECT payload_json FROM thread_events WHERE thread_id = ?1 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![thread_id.0.to_string()], |r| r.get::<_, String>(0))?;
        let mut payloads = Vec::new();
        for row in rows {
            payloads.push(row?);
        }
        drop(stmt);

        for raw in payloads {
            let mut ev: ThreadEvent = serde_json::from_str(&raw)?;
            match &mut ev {
                ThreadEvent::UserMessage { thread_id, .. }
                | ThreadEvent::AssistantMessage { thread_id, .. }
                | ThreadEvent::ToolInvoked { thread_id, .. }
                | ThreadEvent::ToolCompleted { thread_id, .. }
                | ThreadEvent::Compacted { thread_id, .. }
                | ThreadEvent::SubagentUpdated { thread_id, .. } => {
                    *thread_id = new_id;
                }
            }
            let updated_json = serde_json::to_string(&ev)?;
            conn.execute(
                "INSERT INTO thread_events (thread_id, payload_json, created_at) VALUES (?1, ?2, ?3)",
                params![new_id.0.to_string(), updated_json, now.to_rfc3339()],
            )?;
        }

        Ok(new_summary)
    }

    fn delete_thread(&self, thread_id: ThreadId) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        // Cascade-delete any subagent child transcript rows owned by this parent thread.
        let child_ids: Vec<String> = {
            let mut stmt =
                conn.prepare("SELECT payload_json FROM thread_events WHERE thread_id = ?1")?;
            let rows =
                stmt.query_map(params![thread_id.0.to_string()], |r| r.get::<_, String>(0))?;
            let mut ids = Vec::new();
            for row in rows.flatten() {
                if let Ok(ThreadEvent::SubagentUpdated { activity, .. }) =
                    serde_json::from_str::<ThreadEvent>(&row)
                {
                    let cid = activity.child_thread_id.0.to_string();
                    if !ids.contains(&cid) {
                        ids.push(cid);
                    }
                }
            }
            ids
        };
        for cid in child_ids {
            let _ = conn.execute(
                "DELETE FROM thread_events WHERE thread_id = ?1",
                params![cid],
            );
        }
        conn.execute(
            "DELETE FROM thread_events WHERE thread_id = ?1",
            params![thread_id.0.to_string()],
        )?;
        conn.execute(
            "DELETE FROM threads WHERE id = ?1",
            params![thread_id.0.to_string()],
        )?;
        Ok(())
    }

    fn append_event(&self, thread_id: ThreadId, event: &ThreadEvent) -> Result<i64, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let payload_json = serde_json::to_string(event)?;
        let now = Utc::now().to_rfc3339();
        let tid = thread_id.0.to_string();
        {
            let mut ins = conn.prepare_cached(
                "INSERT INTO thread_events (thread_id, payload_json, created_at) VALUES (?1, ?2, ?3)",
            )?;
            ins.execute(params![&tid, payload_json, &now])?;
        }
        {
            let mut upd =
                conn.prepare_cached("UPDATE threads SET updated_at = ?1 WHERE id = ?2")?;
            let _ = upd.execute(params![&now, &tid]);
        }
        Ok(conn.last_insert_rowid())
    }

    fn append_events(&self, thread_id: ThreadId, events: &[ThreadEvent]) -> Result<(), StoreError> {
        if events.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().expect("sqlite mutex poisoned");
        let tx = conn.transaction()?;
        let now = Utc::now().to_rfc3339();
        let tid = thread_id.0.to_string();
        {
            let mut ins = tx.prepare_cached(
                "INSERT INTO thread_events (thread_id, payload_json, created_at) VALUES (?1, ?2, ?3)",
            )?;
            for ev in events {
                let payload_json = serde_json::to_string(ev)?;
                ins.execute(params![&tid, payload_json, &now])?;
            }
        }
        {
            let mut upd = tx.prepare_cached("UPDATE threads SET updated_at = ?1 WHERE id = ?2")?;
            let _ = upd.execute(params![&now, &tid]);
        }
        tx.commit()?;
        Ok(())
    }

    fn load_events(&self, thread_id: ThreadId) -> Result<Vec<ThreadEvent>, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT payload_json FROM thread_events WHERE thread_id = ?1 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![thread_id.0.to_string()], |row| {
            let json: String = row.get(0)?;
            Ok(json)
        })?;

        let mut out = Vec::new();
        for row in rows {
            let json = row?;
            out.push(serde_json::from_str(&json)?);
        }
        Ok(out)
    }

    fn record_audit(&self, actor: &WhaleId, action: &str, detail: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO audit_log (actor, action, detail, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![actor.to_string(), action, detail, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_proto::TurnId;

    #[test]
    fn appends_replays_and_manages_thread_lifecycle() {
        let store = SqliteStore::open_in_memory().unwrap();
        let tid = ThreadId::new();
        let now = Utc::now();
        store
            .upsert_thread(&ThreadSummary {
                id: tid,
                title: "Refactor Ocean mesh".into(),
                worktree: Some("/tmp/wt-ocean".into()),
                project_root: Some("/tmp/repo-ocean".into()),
                worktree_branch: Some("dive/refactor-ocean".into()),
                managed_worktree: true,
                shared_in_ocean: true,
                pinned: false,
                archived: false,
                snoozed_until: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();

        let whale = WhaleId("aa".repeat(32));
        let turn = TurnId::new();
        let ev1 = ThreadEvent::UserMessage {
            thread_id: tid,
            turn_id: turn,
            author: whale.clone(),
            content: "Run checks".into(),
            images: vec![],
            files: vec![],
            timestamp: now,
        };
        let ev2 = ThreadEvent::AssistantMessage {
            thread_id: tid,
            turn_id: turn,
            content: "All green!".into(),
            reasoning_summary: Some("Checked crates".into()),
            usage: None,
            timestamp: now,
        };

        store.append_event(tid, &ev1).unwrap();
        store.append_event(tid, &ev2).unwrap();
        store
            .record_audit(&whale, "thread.prompt", "submitted prompt")
            .unwrap();

        let renamed = store.rename_thread(tid, "Ocean Mesh Checks").unwrap();
        assert_eq!(renamed.title, "Ocean Mesh Checks");

        let pinned = store.set_thread_pinned(tid, true).unwrap();
        assert!(pinned.pinned);

        let dup = store.duplicate_thread(tid).unwrap();
        assert_eq!(dup.title, "Ocean Mesh Checks (Copy)");
        assert_eq!(dup.project_root.as_deref(), Some("/tmp/repo-ocean"));
        assert_eq!(dup.worktree_branch.as_deref(), Some("dive/refactor-ocean"));
        assert!(!dup.managed_worktree);
        assert_eq!(store.load_events(dup.id).unwrap().len(), 2);

        let archived = store.set_thread_archived(tid, true).unwrap();
        assert!(archived.archived);
        assert!(!archived.pinned);
        assert!(archived.snoozed_until.is_none());

        let wake_at = Utc::now() + chrono::Duration::hours(2);
        let snoozed = store.set_thread_snoozed(tid, Some(wake_at)).unwrap();
        assert!(!snoozed.archived);
        assert!(!snoozed.pinned);
        assert!(snoozed.is_snoozed(Utc::now()));
        assert!(!snoozed.is_snoozed(wake_at + chrono::Duration::seconds(1)));

        let woke = store.set_thread_snoozed(tid, None).unwrap();
        assert!(woke.snoozed_until.is_none());
        assert!(!woke.is_snoozed(Utc::now()));

        store.delete_thread(dup.id).unwrap();
        assert!(store.get_thread(dup.id).unwrap().is_none());
    }
}
