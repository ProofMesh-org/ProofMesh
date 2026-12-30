use super::*;
use std::collections::HashMap;

/// Offload numeric folding / raw materialization to `spawn_blocking` once the
/// history exceeds this row count.
const BLOCKING_FOLD_THRESHOLD: usize = 256;

#[derive(Debug, Default)]
struct StringInterner {
    values: Vec<String>,
    lookup: HashMap<String, u32>,
}

impl StringInterner {
    fn intern(&mut self, value: &str) -> u32 {
        if let Some(&id) = self.lookup.get(value) {
            return id;
        }
        let id = u32::try_from(self.values.len()).expect("string interner overflow");
        let owned = value.to_owned();
        self.values.push(owned.clone());
        self.lookup.insert(owned, id);
        id
    }

    fn get(&self, id: u32) -> &str {
        &self.values[id as usize]
    }
}

#[derive(Debug, Clone)]
pub(super) struct CompactSessionRow {
    session_id: i64,
    task_id: u32,
    node_id: u32,
    node_version: i32,
    member_key: u32,
    model_id: u32,
    harness: u32,
    outcome: u32,
    bucket_id: u32,
    metrics: Metrics,
    saved_checkpoint: bool,
    is_completion: bool,
    is_failed_false: bool,
    ended_at: Option<f64>,
}

#[derive(Debug)]
pub(super) struct SessionsStore {
    replacements: usize,
    pub(super) scope: SessionScope,
    strings: StringInterner,
    bucket_keys: Vec<(u32, u32, u32)>,
    bucket_index: HashMap<(u32, u32, u32), u32>,
    pub(super) rows: Vec<CompactSessionRow>,
    row_index: HashMap<i64, usize>,
    checkpoint_refs: HashMap<(u32, u32, u32, i32), usize>,
    failed_false_refs: HashMap<(u32, u32, u32, i32), usize>,
}

impl SessionsStore {
    pub(super) fn new(scope: SessionScope) -> Self {
        Self {
            scope,
            replacements: 0,
            strings: StringInterner::default(),
            bucket_keys: Vec::new(),
            bucket_index: HashMap::new(),
            rows: Vec::new(),
            row_index: HashMap::new(),
            checkpoint_refs: HashMap::new(),
            failed_false_refs: HashMap::new(),
        }
    }

    fn intern_bucket(&mut self, member: u32, model: u32, harness: u32) -> u32 {
        let key = (member, model, harness);
        if let Some(&id) = self.bucket_index.get(&key) {
            return id;
        }
        let id = u32::try_from(self.bucket_keys.len()).expect("bucket table overflow");
        self.bucket_keys.push(key);
        self.bucket_index.insert(key, id);
        id
    }

    fn adjust_refs(
        map: &mut HashMap<(u32, u32, u32, i32), usize>,
        key: (u32, u32, u32, i32),
        add: bool,
    ) {
        if add {
            *map.entry(key).or_insert(0) += 1;
        } else if let Some(count) = map.get_mut(&key) {
            if *count <= 1 {
                map.remove(&key);
            } else {
                *count -= 1;
            }
        }
    }

    fn encode_pg_row(&mut self, row: &PgRow) -> Result<CompactSessionRow, DataError> {
        let session_id: i64 = row.try_get("session_id")?;
        let task_id = self.strings.intern(row.try_get::<&str, _>("task_id")?);
        let node_id = self.strings.intern(row.try_get::<&str, _>("node_id")?);
        let node_version: i32 = row.try_get("node_version")?;
        let member_key = self.strings.intern(row.try_get::<&str, _>("member_key")?);
        let model_id = self.strings.intern(row.try_get::<&str, _>("model_id")?);
        let harness = self.strings.intern(row.try_get::<&str, _>("harness")?);
        let outcome_str = row.try_get::<&str, _>("outcome")?;
        let outcome = self.strings.intern(outcome_str);
        let is_completion = matches!(outcome_str, "VERIFIED" | "DECOMPOSED");
        let is_failed_false = outcome_str == "FAILED_FALSE";
        let bucket_id = self.intern_bucket(member_key, model_id, harness);
        Ok(CompactSessionRow {
            session_id,
            task_id,
            node_id,
            node_version,
            member_key,
            model_id,
            harness,
            outcome,
            bucket_id,
            metrics: Metrics::from_pg(row)?,
            saved_checkpoint: row.try_get::<i32, _>("saved_checkpoint")? != 0,
            is_completion,
            is_failed_false,
            ended_at: row.try_get("ended_at")?,
        })
    }

    fn encode_decoded(&mut self, row: DecodedRow) -> CompactSessionRow {
        let task_id = self.strings.intern(&row.task_id);
        let node_id = self.strings.intern(&row.node_id);
        let member_key = self.strings.intern(&row.member_key);
        let model_id = self.strings.intern(&row.model_id);
        let harness = self.strings.intern(&row.harness);
        let is_completion = matches!(row.outcome.as_str(), "VERIFIED" | "DECOMPOSED");
        let is_failed_false = row.outcome == "FAILED_FALSE";
        let outcome = self.strings.intern(&row.outcome);
        let bucket_id = self.intern_bucket(member_key, model_id, harness);
        CompactSessionRow {
            session_id: row.session_id,
            task_id,
            node_id,
            node_version: row.node_version,
            member_key,
            model_id,
            harness,
            outcome,
            bucket_id,
            metrics: row.metrics,
            saved_checkpoint: row.saved_checkpoint,
            is_completion,
            is_failed_false,
            ended_at: row.ended_at,
        }
    }

    fn push_ordered(&mut self, compact: CompactSessionRow) {
        let ref_key = (
            compact.member_key,
            compact.task_id,
            compact.node_id,
            compact.node_version,
        );
        if compact.saved_checkpoint {
            Self::adjust_refs(&mut self.checkpoint_refs, ref_key, true);
        }
        if compact.is_failed_false {
            Self::adjust_refs(&mut self.failed_false_refs, ref_key, true);
        }
        let idx = self.rows.len();
        self.row_index.insert(compact.session_id, idx);
        self.rows.push(compact);
    }

    pub(super) fn apply_delta(&mut self, rows: Vec<DecodedRow>, next_scope: SessionScope) {
        let mut needs_sort = false;
        for decoded in rows {
            let compact = self.encode_decoded(decoded);
            let new_ref = (
                compact.member_key,
                compact.task_id,
                compact.node_id,
                compact.node_version,
            );
            if let Some(&idx) = self.row_index.get(&compact.session_id) {
                self.replacements += 1;
                let old = &self.rows[idx];
                let old_ref = (old.member_key, old.task_id, old.node_id, old.node_version);
                if old.saved_checkpoint {
                    Self::adjust_refs(&mut self.checkpoint_refs, old_ref, false);
                }
                if old.is_failed_false {
                    Self::adjust_refs(&mut self.failed_false_refs, old_ref, false);
                }
                if compact.saved_checkpoint {
                    Self::adjust_refs(&mut self.checkpoint_refs, new_ref, true);
                }
                if compact.is_failed_false {
                    Self::adjust_refs(&mut self.failed_false_refs, new_ref, true);
                }
                self.rows[idx] = compact;
            } else {
                if self
                    .rows
                    .last()
                    .is_some_and(|last| compact.session_id < last.session_id)
                {
                    needs_sort = true;
                }
                self.push_ordered(compact);
            }
        }
        if needs_sort {
            self.rows.sort_by_key(|row| row.session_id);
            self.row_index.clear();
            for (idx, row) in self.rows.iter().enumerate() {
                self.row_index.insert(row.session_id, idx);
            }
        }
        self.scope = next_scope;
    }

    pub(super) fn fold_published(&self) -> PublishedSessions {
        let mut totals = Totals::default();
        let mut recent = Vec::with_capacity(11);
        let mut bucket_stats = vec![SessionBucketRollup::default(); self.bucket_keys.len()];
        for (idx, row) in self.rows.iter().enumerate() {
            if row.is_completion {
                contribution::record_completion(&mut recent, row.ended_at, idx);
            }
            totals.add(&mut bucket_stats[row.bucket_id as usize], &row.metrics);
        }

        let recent_records: Vec<RecentCompletionRecord> = recent
            .into_iter()
            .map(|(ended_at, idx)| {
                let r = &self.rows[idx];
                RecentCompletionRecord {
                    node_id: self.strings.get(r.node_id).to_owned(),
                    task_id: self.strings.get(r.task_id).to_owned(),
                    member_key: self.strings.get(r.member_key).to_owned(),
                    model_id: self.strings.get(r.model_id).to_owned(),
                    harness: self.strings.get(r.harness).to_owned(),
                    outcome: self.strings.get(r.outcome).to_owned(),
                    ended_at: Some(ended_at),
                    active_seconds: r.metrics.active_seconds,
                    reported_total_tokens: r.metrics.reported_total_tokens,
                }
            })
            .collect();

        let mut buckets = Vec::with_capacity(bucket_stats.len());
        for (bucket_id, stats) in bucket_stats.into_iter().enumerate() {
            if stats.sessions == 0 {
                continue;
            }
            let (member_id, model_id, harness_id) = self.bucket_keys[bucket_id];
            buckets.push(SessionBucketRollup {
                member_key: self.strings.get(member_id).to_owned(),
                model_id: self.strings.get(model_id).to_owned(),
                harness: self.strings.get(harness_id).to_owned(),
                ..stats
            });
        }
        buckets.sort_by(|a, b| {
            a.member_key
                .cmp(&b.member_key)
                .then_with(|| a.model_id.cmp(&b.model_id))
                .then_with(|| a.harness.cmp(&b.harness))
        });

        let mut checkpoint_refs: Vec<SessionNodeRef> = self
            .checkpoint_refs
            .keys()
            .map(
                |&(member_id, task_id, node_id, node_version)| SessionNodeRef {
                    member_key: self.strings.get(member_id).to_owned(),
                    task_id: self.strings.get(task_id).to_owned(),
                    node_id: self.strings.get(node_id).to_owned(),
                    node_version,
                },
            )
            .collect();
        checkpoint_refs.sort();

        let mut failed_false_refs: Vec<SessionNodeRef> = self
            .failed_false_refs
            .keys()
            .map(
                |&(member_id, task_id, node_id, node_version)| SessionNodeRef {
                    member_key: self.strings.get(member_id).to_owned(),
                    task_id: self.strings.get(task_id).to_owned(),
                    node_id: self.strings.get(node_id).to_owned(),
                    node_version,
                },
            )
            .collect();
        failed_false_refs.sort();

        totals.publish(
            self.scope.clone(),
            buckets,
            checkpoint_refs,
            failed_false_refs,
            recent_records,
        )
    }

    pub(super) fn materialize_raw(&self) -> Vec<ContributionSession> {
        self.rows
            .iter()
            .map(|r| ContributionSession {
                task_id: self.strings.get(r.task_id).to_owned(),
                node_id: self.strings.get(r.node_id).to_owned(),
                node_version: r.node_version,
                member_key: self.strings.get(r.member_key).to_owned(),
                model_id: self.strings.get(r.model_id).to_owned(),
                harness: self.strings.get(r.harness).to_owned(),
                active_seconds: r.metrics.active_seconds,
                verify_calls: r.metrics.verify_calls,
                compile_ms: r.metrics.compile_ms,
                saved_checkpoint: r.saved_checkpoint,
                reported_input_tokens: r.metrics.reported_input_tokens,
                reported_output_tokens: r.metrics.reported_output_tokens,
                reported_total_tokens: r.metrics.reported_total_tokens,
                outcome: self.strings.get(r.outcome).to_owned(),
            })
            .collect()
    }

    pub(super) fn plan(&self, limit: usize, total: i64, changed: Vec<i64>) -> Refresh {
        if changed.len() > MAX_DELTA_ROWS || total > limit as i64 {
            return Refresh::Stream;
        }
        // session_id is the PK, so every changed ID is distinct.
        let inserts = changed
            .iter()
            .filter(|id| !self.row_index.contains_key(id))
            .count();
        if self.rows.len() + inserts != total as usize {
            return Refresh::Rebuild;
        }
        if changed.is_empty() {
            return Refresh::Unchanged;
        }
        // Reclaim obsolete interned strings and bucket keys under repeated edits.
        if self.replacements + changed.len() - inserts > limit {
            return Refresh::Rebuild;
        }
        Refresh::Patch(changed)
    }
}

pub(super) async fn scan_full_store(
    db: &mut PgConnection,
    limit: usize,
) -> Result<Option<SessionsStore>, DataError> {
    let mut store = SessionsStore::new(SessionScope {
        source: String::new(),
        filenode: 0,
        snapshot_text: String::new(),
        xmin: 0,
        xmax: 0,
        xip: Vec::new(),
    });
    let mut seen = 0usize;
    {
        let mut rows = sqlx::query(FULL_SESSIONS)
            .bind((limit + 1) as i64)
            .fetch(&mut *db);
        while let Some(row) = poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
            let row = row?;
            if seen == limit {
                return Ok(None);
            }
            let compact = store.encode_pg_row(&row)?;
            store.push_ordered(compact);
            seen += 1;
            if seen.is_multiple_of(YIELD_EVERY_ROWS) {
                tokio::task::yield_now().await;
            }
        }
    }
    // Read scope AFTER FULL_SESSIONS acquires AccessShareLock on contribution_sessions.
    store.scope = SessionScope::read(db).await?;
    Ok(Some(store))
}

pub(super) async fn fold_store(
    mut store: SessionsStore,
    patch: Option<(Vec<DecodedRow>, SessionScope)>,
    include_raw_sessions: bool,
) -> Result<
    (
        SessionsStore,
        Arc<PublishedSessions>,
        Option<Vec<ContributionSession>>,
    ),
    DataError,
> {
    let work = store.rows.len() + patch.as_ref().map_or(0, |(rows, _)| rows.len());
    let fold = move || {
        if let Some((decoded, next_scope)) = patch {
            store.apply_delta(decoded, next_scope);
        }
        let published = Arc::new(store.fold_published());
        let raw = include_raw_sessions.then(|| store.materialize_raw());
        (store, published, raw)
    };
    if work < BLOCKING_FOLD_THRESHOLD {
        return Ok(fold());
    }
    tokio::task::spawn_blocking(fold)
        .await
        .map_err(|_| DataError::Unavailable("contribution session fold interrupted".into()))
}
