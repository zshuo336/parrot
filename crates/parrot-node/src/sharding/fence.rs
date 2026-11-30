// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

#[derive(Clone, Default)]
pub(crate) enum Fencing {
    #[default]
    Graceful,
    #[cfg(feature = "postgres")]
    Postgres { pool: sqlx::PgPool, group: String },
}

impl Fencing {
    pub(super) fn allows_takeover(&self) -> bool {
        !matches!(self, Self::Graceful)
    }

    pub(super) async fn install(
        &self,
        record: &OwnershipRecord,
        activate: bool,
        timeout: Duration,
    ) -> ActorResult<Option<uuid::Uuid>> {
        match self {
            Self::Graceful => {
                let _ = (record, activate, timeout);
                Ok(None)
            }
            #[cfg(feature = "postgres")]
            Self::Postgres { pool, group } => {
                let holder = record
                    .holder
                    .as_deref()
                    .ok_or_else(|| error("missing shard holder"))?;
                let proposed = activate.then(id);
                let result = tokio::time::timeout(timeout, async {
                    let mut tx = pool.begin().await?;
                    sqlx::query("SET LOCAL synchronous_commit = on").execute(&mut *tx).await?;
                    let ticket: Option<String> = sqlx::query_scalar(
                        "SELECT parrot_shard.install($1,$2,$3::text::numeric,$4,$5::text::uuid)::text",
                    ).bind(group).bind(&record.resource).bind(record.generation.to_string())
                        .bind(holder).bind(proposed).fetch_one(&mut *tx).await?;
                    tx.commit().await?;
                    Ok::<_, sqlx::Error>(ticket)
                }).await.map_err(|_| ActorError::Timeout)?
                    .map_err(|e| match e {
                        sqlx::Error::Database(db) => error(format!("shard fence rejected (SQLSTATE {})",db.code().as_deref().unwrap_or("unknown"))),
                        _ => error("shard fence database unavailable"),
                    })?;
                match (activate, result) {
                    (true, Some(value)) => uuid::Uuid::parse_str(&value)
                        .map(Some)
                        .map_err(|_| error("invalid shard effect ticket")),
                    (false, None) => Ok(None),
                    _ => Err(error("unexpected shard fence result")),
                }
            }
        }
    }
}
