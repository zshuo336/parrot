// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

#[derive(Clone, Default)]
pub(crate) enum Fencing {
    #[default]
    Graceful,
    #[cfg(feature = "postgres")]
    Postgres {
        pool: sqlx::PgPool,
        group: String,
        family: String,
        registered: Arc<AtomicBool>,
    },
}

impl Fencing {
    #[cfg(feature = "postgres")]
    async fn publish_pulse(&self, node: &str, timeout: Duration) -> ActorResult<bool> {
        let Self::Postgres {
            pool,
            group,
            family,
            registered,
        } = self
        else {
            return Ok(false);
        };
        let query = sqlx::query("SELECT parrot_shard.heartbeat($1,$2,$3)")
            .bind(group)
            .bind(family)
            .bind(node);
        match tokio::time::timeout(timeout, query.execute(pool))
            .await
            .map_err(|_| ActorError::Timeout)?
        {
            Ok(_) => {
                registered.store(true, Ordering::Release);
                Ok(true)
            }
            // An installation running migration 001 retains its original
            // takeover policy. Missing presence never certifies a lost holder.
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("42883") => Ok(false),
            Err(_) => Err(error("shard host heartbeat unavailable")),
        }
    }
    // Returns whether the presence migration is available on this host.
    pub(super) async fn before_claim(&self, node: &str, timeout: Duration) -> ActorResult<bool> {
        #[cfg(feature = "postgres")]
        if let Self::Postgres { registered, .. } = self {
            if !registered.load(Ordering::Acquire) {
                return self.publish_pulse(node, timeout).await;
            }
            return Ok(true);
        }
        let _ = (node, timeout);
        Ok(false)
    }
    pub(super) async fn heartbeat(&self, node: &str, timeout: Duration) {
        #[cfg(feature = "postgres")]
        if let Self::Postgres { family, .. } = self {
            let mut reporting_failure = false;
            loop {
                let healthy = matches!(self.publish_pulse(node, timeout).await, Ok(true));
                if !healthy && !reporting_failure {
                    tracing::warn!(%family, %node, "shard host heartbeat unavailable; check database, migration 002 and grants");
                }
                reporting_failure = !healthy;
                tokio::time::sleep(if healthy {
                    Duration::from_millis(400)
                } else {
                    Duration::from_secs(1)
                })
                .await;
            }
        }
        let _ = (node, timeout);
        std::future::pending::<()>().await
    }

    pub(super) async fn pulse(
        &self,
        holder: &str,
        timeout: Duration,
    ) -> ActorResult<Option<String>> {
        #[cfg(feature = "postgres")]
        if let Self::Postgres {
            pool,
            group,
            family,
            registered,
        } = self
        {
            if !registered.load(Ordering::Acquire) {
                return Ok(None);
            }
            let query = sqlx::query_scalar("SELECT parrot_shard.host_pulse($1,$2,$3)::text")
                .bind(group)
                .bind(family)
                .bind(holder);
            return tokio::time::timeout(timeout, query.fetch_one(pool))
                .await
                .map_err(|_| ActorError::Timeout)?
                .map_err(|_| error("shard host heartbeat unavailable"));
        }
        let _ = (holder, timeout);
        Ok(None)
    }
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
            Self::Postgres { pool, group, .. } => {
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
