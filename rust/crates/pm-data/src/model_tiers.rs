//! PostgreSQL model directory. Serialize import and edits on the same row.
//! Read the replacement snapshot before committing so a read/decode failure
//! rolls back both the edit and its audit record.
use crate::{DataError, PgRepositories};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Postgres, Row, Transaction};
use std::collections::{BTreeMap, HashSet};

type Rules = Vec<(String, String)>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelTierRow {
    pub model_id: String,
    pub tier: String,
    pub version: String,
    pub aliases: Vec<String>,
    pub source: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ModelTierAuditRow {
    pub id: String,
    pub actor: String,
    pub changed_at: i64,
    pub action: String,
    pub model_id: String,
    pub tier: Option<String>,
    pub aliases: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TierSnapshot {
    pub models: Vec<ModelTierRow>,
    pub audit: Vec<ModelTierAuditRow>,
    pub tier_overrides: Rules,
    pub member_tier_overrides: BTreeMap<String, Rules>,
}

impl PgRepositories {
    pub async fn init_model_tiers(
        &self,
        global: &[(String, String)],
        members: &BTreeMap<String, Rules>,
    ) -> Result<TierSnapshot, DataError> {
        self.init_model_tiers_with_file(global, members, &[], &BTreeMap::new())
            .await
    }

    pub async fn init_model_tiers_with_file(
        &self,
        global: &[(String, String)],
        members: &BTreeMap<String, Rules>,
        file_global: &[(String, String)],
        file_members: &BTreeMap<String, Rules>,
    ) -> Result<TierSnapshot, DataError> {
        let mut tx = self.pool.pool().begin().await?;
        if !lock_directory(&mut tx).await? {
            import_rules(&mut tx, global, members, false, &HashSet::new()).await?;
            import_rules(&mut tx, file_global, file_members, true, &HashSet::new()).await?;
            sqlx::query(
                "UPDATE pm_model_import SET imported_at = clock_timestamp() WHERE singleton",
            )
            .execute(&mut *tx)
            .await?;
        }
        commit_snapshot(tx).await
    }

    /// Explicit reload replaces only the file layer, including removal via {}.
    pub async fn reload_model_rules(
        &self,
        global: &[(String, String)],
        members: &BTreeMap<String, Rules>,
    ) -> Result<TierSnapshot, DataError> {
        let mut tx = self.pool.pool().begin().await?;
        lock_directory(&mut tx).await?;
        // A retained member key may outlive the global name that originally
        // made its effort-like suffix canonical. Never extend it to other owners.
        let previous = sqlx::query_as::<_, (String, String)>(
            "DELETE FROM pm_model_rules WHERE from_file RETURNING member_id, pattern",
        )
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        import_rules(&mut tx, global, members, true, &previous).await?;
        commit_snapshot(tx).await
    }

    pub async fn put_model_tier(
        &self,
        actor: &str,
        row: &ModelTierRow,
    ) -> Result<TierSnapshot, DataError> {
        let mut tx = self.pool.pool().begin().await?;
        lock_directory(&mut tx).await?;
        check_version(&mut tx, &row.model_id, &row.version, true).await?;
        // A member-only exact rule can outlive its catalog row. Redirecting
        // that name to a different model would silently bypass the rule.
        if sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM pm_model_rules
             WHERE pattern = ANY($1::text[]))",
        )
        .bind(&row.aliases)
        .fetch_one(&mut *tx)
        .await?
        {
            return Err(DataError::Conflict(
                "alias already used by a model rule".into(),
            ));
        }
        upsert_model(&mut tx, &row.model_id, &row.tier, false).await?;
        sqlx::query("DELETE FROM pm_model_names WHERE alias_for = $1")
            .bind(&row.model_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO pm_model_names(name, alias_for) SELECT unnest($1::text[]), $2")
            .bind(&row.aliases)
            .bind(&row.model_id)
            .execute(&mut *tx)
            .await
            .map_err(|err| {
                if err
                    .as_database_error()
                    .is_some_and(|e| e.is_unique_violation())
                {
                    DataError::Conflict("model ID or alias already in use".into())
                } else {
                    DataError::from(err)
                }
            })?;
        audit(&mut tx, actor, "put", &row.model_id).await?;
        commit_snapshot(tx).await
    }

    pub async fn delete_model_tier(
        &self,
        actor: &str,
        id: &str,
        version: &str,
    ) -> Result<TierSnapshot, DataError> {
        let mut tx = self.pool.pool().begin().await?;
        lock_directory(&mut tx).await?;
        check_version(&mut tx, id, version, false).await?;
        audit(&mut tx, actor, "delete", id).await?;
        sqlx::query("DELETE FROM pm_model_names WHERE canonical_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        commit_snapshot(tx).await
    }
}

async fn lock_directory(db: &mut PgConnection) -> Result<bool, DataError> {
    sqlx::query_scalar(
        "SELECT imported_at IS NOT NULL FROM pm_model_import WHERE singleton FOR UPDATE",
    )
    .fetch_optional(db)
    .await?
    .ok_or_else(|| DataError::Unavailable("missing model import state".into()))
}

// Called under the singleton lock. A sequence (not a per-row counter) also
// distinguishes a delete followed by a fresh insert with the same name.
async fn check_version(
    db: &mut PgConnection,
    id: &str,
    version: &str,
    allow_new: bool,
) -> Result<(), DataError> {
    let current: Option<String> =
        sqlx::query_scalar("SELECT version::text FROM pm_model_names WHERE canonical_id=$1")
            .bind(id)
            .fetch_optional(db)
            .await?;
    if current.as_deref() == Some(version) || (allow_new && version == "new" && current.is_none()) {
        Ok(())
    } else {
        Err(DataError::Conflict(
            "model changed or deleted; refresh before retrying".into(),
        ))
    }
}

async fn upsert_model(
    db: &mut PgConnection,
    id: &str,
    tier: &str,
    importing: bool,
) -> Result<(), DataError> {
    let changed = sqlx::query(
        "INSERT INTO pm_model_names AS m(name,tier,source) VALUES ($1,$2,'override')
         ON CONFLICT(name) DO UPDATE SET tier = EXCLUDED.tier,
             version = EXCLUDED.version,
             source = CASE WHEN NOT $3 AND m.tier = EXCLUDED.tier THEN m.source
                           WHEN m.source IN ('routing_default','routing_override')
                           THEN 'routing_override' ELSE 'override' END
         WHERE m.alias_for IS NULL",
    )
    .bind(id)
    .bind(tier)
    .bind(importing)
    .execute(db)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(DataError::Conflict("model ID already used as alias".into()));
    }
    Ok(())
}

async fn audit(
    db: &mut PgConnection,
    actor: &str,
    action: &str,
    id: &str,
) -> Result<(), DataError> {
    let inserted = sqlx::query(
        "INSERT INTO pm_model_audit(actor,action,model_id,tier,aliases)
         SELECT $1,$2,m.name,m.tier,
             ARRAY(SELECT name FROM pm_model_names WHERE alias_for=m.name ORDER BY ordinal)
         FROM pm_model_names m WHERE m.canonical_id=$3",
    )
    .bind(actor)
    .bind(action)
    .bind(id)
    .execute(db)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(DataError::NotFound("model not found".into()));
    }
    Ok(())
}

async fn import_rules(
    db: &mut PgConnection,
    global: &[(String, String)],
    members: &BTreeMap<String, Rules>,
    from_file: bool,
    previous: &HashSet<(String, String)>,
) -> Result<(), DataError> {
    // Legacy parsing resolved aliases before duplicate checks. Only names
    // already present in the seed could keep a trailing effort suffix.
    let names: BTreeMap<String, String> =
        sqlx::query_as("SELECT name, COALESCE(alias_for,name) FROM pm_model_names")
            .fetch_all(&mut *db)
            .await?
            .into_iter()
            .collect();
    let mut seen = HashSet::new();
    let mut owners = Vec::new();
    let mut patterns = Vec::new();
    let mut tiers = Vec::new();
    for (member, rules) in
        std::iter::once(("", global)).chain(members.iter().map(|(k, r)| (k.as_str(), r.as_slice())))
    {
        for (key, tier) in rules {
            let glob = key.contains(['*', '?']);
            let id = names.get(key).unwrap_or(key);
            if !glob
                && !names.contains_key(key)
                && matches!(
                    key.rsplit_once('-'),
                    Some((_, "low" | "medium" | "high" | "xhigh" | "max"))
                )
                && (member.is_empty() || !previous.contains(&(member.to_owned(), key.clone())))
            {
                return Err(DataError::Conflict(format!(
                    "noncanonical model override {key}"
                )));
            }
            if !seen.insert((member, id)) {
                return Err(DataError::Conflict(format!(
                    "duplicate model override {id}"
                )));
            }
            if member.is_empty() && !glob && !from_file {
                upsert_model(db, id, tier, true).await?;
            } else {
                owners.push(member);
                patterns.push(id.as_str());
                tiers.push(tier.as_str());
            }
        }
    }
    sqlx::query(
        "INSERT INTO pm_model_rules(from_file,member_id,pattern,tier)
                 SELECT $4,* FROM unnest($1::text[],$2::text[],$3::text[])",
    )
    .bind(owners)
    .bind(patterns)
    .bind(tiers)
    .bind(from_file)
    .execute(db)
    .await?;
    Ok(())
}

async fn commit_snapshot(mut tx: Transaction<'_, Postgres>) -> Result<TierSnapshot, DataError> {
    let mut snapshot = TierSnapshot::default();
    let rows: Vec<(String, String, String, String, Vec<String>)> = sqlx::query_as(
        "SELECT m.name,m.tier,m.source,m.version::text,
            ARRAY(SELECT name FROM pm_model_names WHERE alias_for=m.name ORDER BY ordinal)
         FROM pm_model_names m WHERE m.alias_for IS NULL ORDER BY m.ordinal",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (model_id, tier, source, version, aliases) in rows {
        snapshot.models.push(ModelTierRow {
            model_id,
            tier,
            source,
            version,
            aliases,
        });
    }
    let rules: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT member_id,pattern,tier FROM pm_model_rules ORDER BY from_file DESC,ordinal",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (member, key, tier) in rules {
        let rules = if member.is_empty() {
            &mut snapshot.tier_overrides
        } else {
            snapshot.member_tier_overrides.entry(member).or_default()
        };
        // File overrides precede imported rules, keeping their original order.
        if !rules.iter().any(|(pattern, _)| pattern == &key) {
            rules.push((key, tier));
        }
    }
    // Read the admin history under the same directory lock as the rows.
    // Use the numeric PK for order and expose it losslessly to JS as text.
    snapshot.audit = sqlx::query(
        "SELECT a.id::text AS id,actor,floor(extract(epoch FROM changed_at))::bigint AS changed_at,
                action,model_id,tier,aliases
         FROM pm_model_audit a ORDER BY a.id DESC LIMIT 20",
    )
    .try_map(|row: sqlx::postgres::PgRow| {
        Ok(ModelTierAuditRow {
            id: row.try_get("id")?,
            actor: row.try_get("actor")?,
            changed_at: row.try_get("changed_at")?,
            action: row.try_get("action")?,
            model_id: row.try_get("model_id")?,
            tier: row.try_get("tier")?,
            aliases: row.try_get("aliases")?,
        })
    })
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(snapshot)
}
