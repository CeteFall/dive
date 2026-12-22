use chrono::{DateTime, Utc};
use dive_proto::{ProviderSessionBinding, ThreadEvent, ThreadId, ThreadSummary, WhaleId};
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
    fn fork_thread(
        &self,
        thread_id: ThreadId,
        title: Option<&str>,
        up_to_event_index: Option<usize>,
    ) -> Result<ThreadSummary, StoreError>;
    fn update_thread_worktree(
        &self,
        thread_id: ThreadId,
        worktree: Option<&str>,
        project_root: Option<&str>,
        worktree_branch: Option<&str>,
        managed_worktree: bool,
    ) -> Result<ThreadSummary, StoreError>;
    fn delete_thread(&self, thread_id: ThreadId) -> Result<(), StoreError>;
    fn append_event(&self, thread_id: ThreadId, event: &ThreadEvent) -> Result<i64, StoreError>;
    fn append_events(&self, thread_id: ThreadId, events: &[ThreadEvent]) -> Result<(), StoreError> {
        for ev in events {
            self.append_event(thread_id, ev)?;
        }
        Ok(())
    }
    fn load_events(&self, thread_id: ThreadId) -> Result<Vec<ThreadEvent>, StoreError>;
    /// Load events paired with their monotonic SQLite `seq` row IDs (`ev-{seq}` item identity).
    fn load_events_with_seq(
        &self,
        thread_id: ThreadId,
    ) -> Result<Vec<(i64, ThreadEvent)>, StoreError> {
        Ok(self
            .load_events(thread_id)?
            .into_iter()
            .enumerate()
            .map(|(i, ev)| ((i + 1) as i64, ev))
            .collect())
    }
    fn upsert_provider_binding(&self, binding: &ProviderSessionBinding) -> Result<(), StoreError>;
    fn get_provider_binding(
        &self,
        thread_id: ThreadId,
        provider_id: &str,
    ) -> Result<Option<ProviderSessionBinding>, StoreError>;
    fn list_provider_bindings(
        &self,
        thread_id: ThreadId,
    ) -> Result<Vec<ProviderSessionBinding>, StoreError>;
    fn delete_provider_bindings(&self, thread_id: ThreadId) -> Result<(), StoreError>;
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
                parent_thread_id TEXT,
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
            CREATE TABLE IF NOT EXISTS provider_session_bindings (
                thread_id TEXT NOT NULL,
                provider_id TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (thread_id, provider_id)
            );
            CREATE INDEX IF NOT EXISTS idx_provider_bindings_thread
                ON provider_session_bindings (thread_id, updated_at DESC);
            CREATE TABLE IF NOT EXISTS audit_log (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                actor TEXT NOT NULL,
                action TEXT NOT NULL,
                detail TEXT NOT NULL,
                created_at TEXT NOT NULL
            );",
        )?;

        // Idempotent migration for existing SQLite databases created before pinned/archived/worktree/lineage columns existed.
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
        let _ = conn.execute("ALTER TABLE threads ADD COLUMN parent_thread_id TEXT", []);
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
            row.get(12)?,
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
            parent_s,
            snoozed_s,
            created_s,
            updated_s,
        ) = raw;
        let parent_thread_id = match parent_s {
            Some(s) if !s.trim().is_empty() => Some(ThreadId(Uuid::parse_str(&s)?)),
            _ => None,
        };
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
            parent_thread_id,
            snoozed_until,
            last_provider_id: None,
            last_model: None,
            created_at: DateTime::parse_from_rfc3339(&created_s)?.with_timezone(&Utc),
            updated_at: DateTime::parse_from_rfc3339(&updated_s)?.with_timezone(&Utc),
        })
    }

    fn latest_binding_meta_for_thread(
        conn: &Connection,
        thread_id: ThreadId,
    ) -> Option<(String, Option<String>)> {
        let payload: String = conn
            .query_row(
                "SELECT payload_json FROM provider_session_bindings
                 WHERE thread_id = ?1 ORDER BY updated_at DESC LIMIT 1",
                params![thread_id.0.to_string()],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()?;
        let binding: ProviderSessionBinding = serde_json::from_str(&payload).ok()?;
        Some((binding.provider_id, binding.last_model))
    }

    fn fetch_thread_locked(
        conn: &Connection,
        thread_id: ThreadId,
    ) -> Result<Option<ThreadSummary>, StoreError> {
        let raw = conn
            .query_row(
                "SELECT id, title, worktree, project_root, worktree_branch, managed_worktree, shared_in_ocean, pinned, archived, parent_thread_id, snoozed_until, created_at, updated_at
                 FROM threads WHERE id = ?1",
                params![thread_id.0.to_string()],
                Self::parse_summary_row,
            )
            .optional()?;
        match raw {
            Some(r) => {
                let mut summary = Self::build_summary(r)?;
                if let Some((pid, model)) = Self::latest_binding_meta_for_thread(conn, thread_id) {
                    summary.last_provider_id = Some(pid);
                    summary.last_model = model;
                }
                Ok(Some(summary))
            }
            None => Ok(None),
        }
    }

    fn clone_thread_inner(
        &self,
        thread_id: ThreadId,
        title_override: Option<&str>,
        up_to_event_index: Option<usize>,
        record_parent: bool,
    ) -> Result<ThreadSummary, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let orig = Self::fetch_thread_locked(&conn, thread_id)?
            .ok_or(StoreError::ThreadNotFound(thread_id))?;

        let new_id = ThreadId::new();
        let now = Utc::now();
        let default_title = if record_parent {
            format!("{} (Fork)", orig.title)
        } else {
            format!("{} (Copy)", orig.title)
        };
        let title = title_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or(default_title);
        let parent_thread_id = record_parent.then_some(orig.id);

        let new_summary = ThreadSummary {
            id: new_id,
            title,
            worktree: orig.worktree.clone(),
            project_root: orig.project_root.clone(),
            worktree_branch: orig.worktree_branch.clone(),
            managed_worktree: false,
            shared_in_ocean: false,
            pinned: false,
            archived: false,
            parent_thread_id,
            snoozed_until: None,
            last_provider_id: None,
            last_model: None,
            created_at: now,
            updated_at: now,
        };

        conn.execute(
            "INSERT INTO threads (id, title, worktree, project_root, worktree_branch, managed_worktree, shared_in_ocean, pinned, archived, parent_thread_id, snoozed_until, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, 0, 0, ?6, NULL, ?7, ?8)",
            params![
                new_id.0.to_string(),
                new_summary.title,
                new_summary.worktree,
                new_summary.project_root,
                new_summary.worktree_branch,
                parent_thread_id.map(|id| id.0.to_string()),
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

        let limit = up_to_event_index
            .map(|n| n.min(payloads.len()))
            .unwrap_or(payloads.len());

        for raw in payloads.into_iter().take(limit) {
            let mut ev: ThreadEvent = serde_json::from_str(&raw)?;
            match &mut ev {
                ThreadEvent::UserMessage { thread_id, .. }
                | ThreadEvent::AssistantMessage { thread_id, .. }
                | ThreadEvent::ToolInvoked { thread_id, .. }
                | ThreadEvent::ToolCompleted { thread_id, .. }
                | ThreadEvent::Compacted { thread_id, .. }
                | ThreadEvent::SubagentUpdated { thread_id, .. }
                | ThreadEvent::ContextHandoff { thread_id, .. } => {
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
    Option<String>,
    String,
    String,
);

impl EventStore for SqliteStore {
    fn upsert_thread(&self, summary: &ThreadSummary) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO threads (id, title, worktree, project_root, worktree_branch, managed_worktree, shared_in_ocean, pinned, archived, parent_thread_id, snoozed_until, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                worktree = excluded.worktree,
                project_root = excluded.project_root,
                worktree_branch = excluded.worktree_branch,
                managed_worktree = excluded.managed_worktree,
                shared_in_ocean = excluded.shared_in_ocean,
                pinned = excluded.pinned,
                archived = excluded.archived,
                parent_thread_id = excluded.parent_thread_id,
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
                summary.parent_thread_id.map(|id| id.0.to_string()),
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
        let mut latest_bindings: std::collections::HashMap<String, (String, Option<String>)> =
            std::collections::HashMap::new();
        if let Ok(mut bstmt) = conn.prepare(
            "SELECT thread_id, payload_json FROM provider_session_bindings ORDER BY updated_at DESC",
        ) && let Ok(brows) = bstmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            for brow in brows.flatten() {
                if !latest_bindings.contains_key(&brow.0)
                    && let Ok(binding) = serde_json::from_str::<ProviderSessionBinding>(&brow.1)
                {
                    latest_bindings.insert(brow.0, (binding.provider_id, binding.last_model));
                }
            }
        }
        let mut stmt = conn.prepare(
            "SELECT id, title, worktree, project_root, worktree_branch, managed_worktree, shared_in_ocean, pinned, archived, parent_thread_id, snoozed_until, created_at, updated_at
             FROM threads ORDER BY pinned DESC, updated_at DESC",
        )?;
        let rows = stmt.query_map([], Self::parse_summary_row)?;

        let mut out = Vec::new();
        for row in rows {
            let mut summary = Self::build_summary(row?)?;
            if let Some((pid, model)) = latest_bindings.get(&summary.id.0.to_string()) {
                summary.last_provider_id = Some(pid.clone());
                summary.last_model = model.clone();
            }
            out.push(summary);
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
        self.clone_thread_inner(thread_id, None, None, false)
    }

    fn fork_thread(
        &self,
        thread_id: ThreadId,
        title: Option<&str>,
        up_to_event_index: Option<usize>,
    ) -> Result<ThreadSummary, StoreError> {
        self.clone_thread_inner(thread_id, title, up_to_event_index, true)
    }

    fn update_thread_worktree(
        &self,
        thread_id: ThreadId,
        worktree: Option<&str>,
        project_root: Option<&str>,
        worktree_branch: Option<&str>,
        managed_worktree: bool,
    ) -> Result<ThreadSummary, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let updated = conn.execute(
            "UPDATE threads
             SET worktree = ?1, project_root = ?2, worktree_branch = ?3, managed_worktree = ?4, updated_at = ?5
             WHERE id = ?6",
            params![
                worktree,
                project_root,
                worktree_branch,
                if managed_worktree { 1i64 } else { 0i64 },
                Utc::now().to_rfc3339(),
                thread_id.0.to_string()
            ],
        )?;
        if updated == 0 {
            return Err(StoreError::ThreadNotFound(thread_id));
        }
        Self::fetch_thread_locked(&conn, thread_id)?.ok_or(StoreError::ThreadNotFound(thread_id))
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
            let _ = conn.execute(
                "DELETE FROM provider_session_bindings WHERE thread_id = ?1",
                params![cid],
            );
        }
        conn.execute(
            "DELETE FROM provider_session_bindings WHERE thread_id = ?1",
            params![thread_id.0.to_string()],
        )?;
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
        Ok(self
            .load_events_with_seq(thread_id)?
            .into_iter()
            .map(|(_, ev)| ev)
            .collect())
    }

    fn load_events_with_seq(
        &self,
        thread_id: ThreadId,
    ) -> Result<Vec<(i64, ThreadEvent)>, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT seq, payload_json FROM thread_events WHERE thread_id = ?1 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![thread_id.0.to_string()], |row| {
            let seq: i64 = row.get(0)?;
            let json: String = row.get(1)?;
            Ok((seq, json))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (seq, json) = row?;
            out.push((seq, serde_json::from_str(&json)?));
        }
        Ok(out)
    }

    fn upsert_provider_binding(&self, binding: &ProviderSessionBinding) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let payload_json = serde_json::to_string(binding)?;
        let updated_at = binding.updated_at.to_rfc3339();
        conn.execute(
            "INSERT INTO provider_session_bindings (thread_id, provider_id, payload_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(thread_id, provider_id) DO UPDATE SET
                payload_json = excluded.payload_json,
                updated_at = excluded.updated_at",
            params![
                binding.thread_id.0.to_string(),
                binding.provider_id,
                payload_json,
                updated_at,
            ],
        )?;
        Ok(())
    }

    fn get_provider_binding(
        &self,
        thread_id: ThreadId,
        provider_id: &str,
    ) -> Result<Option<ProviderSessionBinding>, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM provider_session_bindings WHERE thread_id = ?1 AND provider_id = ?2",
                params![thread_id.0.to_string(), provider_id],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => Ok(Some(serde_json::from_str(&json)?)),
            None => Ok(None),
        }
    }

    fn list_provider_bindings(
        &self,
        thread_id: ThreadId,
    ) -> Result<Vec<ProviderSessionBinding>, StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT payload_json FROM provider_session_bindings WHERE thread_id = ?1 ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map(params![thread_id.0.to_string()], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    fn delete_provider_bindings(&self, thread_id: ThreadId) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "DELETE FROM provider_session_bindings WHERE thread_id = ?1",
            params![thread_id.0.to_string()],
        )?;
        Ok(())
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
                parent_thread_id: None,
                snoozed_until: None,
                last_provider_id: None,
                last_model: None,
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

        // Fork lineage, monotonic seq loading, and provider session bindings
        let forked = store
            .fork_thread(tid, Some("Forked Ocean Check"), Some(1))
            .unwrap();
        assert_eq!(forked.title, "Forked Ocean Check");
        assert_eq!(forked.parent_thread_id, Some(tid));
        let forked_seq = store.load_events_with_seq(forked.id).unwrap();
        assert_eq!(forked_seq.len(), 1);
        assert!(forked_seq[0].0 > 0);

        let binding = ProviderSessionBinding {
            thread_id: tid,
            provider_id: "claude".into(),
            provider_protocol: dive_proto::ProviderProtocol::Acp,
            native_session_id: Some("sess-native-1".into()),
            last_model: Some("claude-sonnet-4".into()),
            last_event_seq: 2,
            last_turn_ordinal: 1,
            delivery_status: dive_proto::ContextHandoffDeliveryStatus::Inline,
            delivered_item_ids: vec!["ev-1".into()],
            omitted_item_ids: vec![],
            errored: false,
            updated_at: Utc::now(),
        };
        store.upsert_provider_binding(&binding).unwrap();
        let loaded = store.get_provider_binding(tid, "claude").unwrap().unwrap();
        assert_eq!(loaded.native_session_id.as_deref(), Some("sess-native-1"));
        assert_eq!(store.list_provider_bindings(tid).unwrap().len(), 1);
        store.delete_provider_bindings(tid).unwrap();
        assert!(store.get_provider_binding(tid, "claude").unwrap().is_none());
    }
}
