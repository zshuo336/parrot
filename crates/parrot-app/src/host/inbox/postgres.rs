// SPDX-License-Identifier: AGPL-3.0-only
use crate::{assemble::DeployError, durable::inbox::PostgresConfig};
use parrot_remote::durable::{DurableEnvelope, DurableReceiver, InboxError};
use sqlx::{
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
    PgPool,
};
use std::{str::FromStr, time::Duration};
use tokio::sync::Semaphore;

const CONNECTIONS: u32 = 4;
const DATABASE_TIMEOUT: Duration = Duration::from_secs(10);
const SIGNATURE: &str =
    "parrot_business.apply_envelope(bigint,bigint,text,text,text,text,numeric,text,bytea)";

pub(super) struct Receiver {
    pool: PgPool,
    slots: Semaphore,
    mailbox: i64,
    epoch: i64,
    node: String,
    path: String,
}

fn database_error(error: sqlx::Error) -> InboxError {
    // SQL diagnostics can include business data or connection information.
    match error {
        sqlx::Error::Database(ref db) => InboxError::Storage(format!(
            "PostgreSQL transaction failed (SQLSTATE {})",
            db.code().as_deref().unwrap_or("unknown")
        )),
        sqlx::Error::PoolClosed => InboxError::Closed,
        sqlx::Error::PoolTimedOut => InboxError::Capacity,
        _ => InboxError::Storage("PostgreSQL connection or response failed".into()),
    }
}

impl Receiver {
    pub(super) async fn open(
        config: PostgresConfig,
        node: &str,
        path: &str,
    ) -> Result<Self, DeployError> {
        let url = std::env::var(&config.database_url_env).map_err(|_| {
            DeployError::Config("missing PostgreSQL inbox connection environment".into())
        })?;
        let mut options = PgConnectOptions::from_str(&url)
            .map_err(|_| DeployError::Config("invalid PostgreSQL inbox connection URL".into()))?;
        if options.get_socket().is_none() && !options.get_host().starts_with('/') {
            options = options.ssl_mode(PgSslMode::VerifyFull);
        }
        let pool = PgPoolOptions::new()
            .max_connections(CONNECTIONS)
            .acquire_timeout(DATABASE_TIMEOUT)
            .connect_with(
                options.options([("statement_timeout", "8000"), ("synchronous_commit", "on")]),
            )
            .await
            .map_err(|e| DeployError::Engine(database_error(e).to_string()))?;
        let readiness = sqlx::query_scalar::<_, bool>(
            "SELECT current_setting('fsync') = 'on' AND current_setting('server_encoding') = 'UTF8'
             AND coalesce(has_function_privilege(current_user, to_regprocedure($1), 'execute'), false)")
            .bind(SIGNATURE).fetch_one(&pool);
        let ready = tokio::time::timeout(DATABASE_TIMEOUT, readiness)
            .await
            .map_err(|_| DeployError::Engine("PostgreSQL inbox readiness timed out".into()))?
            .map_err(|e| DeployError::Engine(database_error(e).to_string()))?;
        if !ready {
            return Err(DeployError::Config(
                "PostgreSQL inbox requires fsync, UTF8 and an executable business function".into(),
            ));
        }
        Ok(Self {
            pool,
            mailbox: config.mailbox,
            epoch: config.epoch,
            slots: Semaphore::new(CONNECTIONS as usize),
            node: node.into(),
            path: path.into(),
        })
    }

    pub(super) fn close(&self) -> impl std::future::Future<Output = ()> + '_ {
        self.slots.close();
        self.pool.close()
    }

    async fn apply(&self, msg: DurableEnvelope) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL synchronous_commit = on")
            .execute(&mut *tx)
            .await?;
        // A false result denotes an already committed sequence. Both outcomes
        // require a successful commit before ingress may acknowledge the sender.
        let _: bool = sqlx::query_scalar(
            "SELECT parrot_business.apply_envelope($1,$2,$3,$4,$5,$6,$7::text::numeric,$8,$9)",
        )
        .bind(self.mailbox)
        .bind(self.epoch)
        .bind(msg.receiver)
        .bind(msg.path)
        .bind(msg.source)
        .bind(msg.session)
        .bind(msg.sequence.to_string())
        .bind(msg.type_key)
        .bind(msg.payload.as_ref())
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await
    }
}

#[async_trait::async_trait]
impl DurableReceiver for Receiver {
    async fn receive(&self, message: DurableEnvelope) -> Result<(), InboxError> {
        message.validate().map_err(InboxError::Invalid)?;
        if message.receiver != self.node || message.path != self.path {
            return Err(InboxError::Invalid(
                "PostgreSQL inbox binding mismatch".into(),
            ));
        }
        let _slot = self.slots.try_acquire().map_err(|e| match e {
            tokio::sync::TryAcquireError::Closed => InboxError::Closed,
            tokio::sync::TryAcquireError::NoPermits => InboxError::Capacity,
        })?;
        tokio::time::timeout(DATABASE_TIMEOUT, self.apply(message))
            .await
            .map_err(|_| InboxError::Storage("PostgreSQL transaction timed out".into()))?
            .map_err(database_error)
    }
}
