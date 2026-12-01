// SPDX-License-Identifier: AGPL-3.0-only
//! Application inbox declarations and the packaged counter transition.
use bytes::Bytes;
use parrot_remote::durable::{
    DurableEnvelope, InboxError, InboxLimits, InboxStateMigration, StreamRetirement,
    TransactionalInbox,
};
use std::path::{Path, PathBuf};

pub const FACTORY: &str = "parrot.transactional-inbox";
pub const POSTGRES_FACTORY: &str = "parrot.postgres-inbox";

#[cfg_attr(
    not(feature = "host"),
    expect(
        dead_code,
        reason = "manifest-only builds parse both backends; the runner consumes their settings"
    )
)]
pub(crate) enum BackendConfig {
    File(InboxConfig),
    Postgres(PostgresConfig),
}

impl BackendConfig {
    pub(crate) fn parse(
        factory: &str,
        table: Option<&toml::Table>,
    ) -> Option<Result<Self, String>> {
        match factory {
            FACTORY => Some(InboxConfig::from_table(table).map(Self::File)),
            POSTGRES_FACTORY => Some(PostgresConfig::from_table(table).map(Self::Postgres)),
            _ => None,
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PostgresConfig {
    pub(crate) database_url_env: String,
    pub(crate) mailbox: i64,
    pub(crate) epoch: i64,
}

impl PostgresConfig {
    fn from_table(table: Option<&toml::Table>) -> Result<Self, String> {
        let settings: Self =
            toml::Value::Table(table.cloned().ok_or("PostgreSQL inbox config required")?)
                .try_into()
                .map_err(|_| "expected database_url_env, mailbox and epoch".to_owned())?;
        if settings.mailbox <= 0
            || settings.epoch <= 0
            || settings.database_url_env.is_empty()
            || settings.database_url_env.len() > 256
            || settings.database_url_env.contains(['=', '\0'])
        {
            return Err(
                "invalid PostgreSQL inbox mailbox, epoch or environment variable name".into(),
            );
        }
        Ok(settings)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboxConfig {
    pub directory: PathBuf,
    pub handler: String,
    #[serde(default)]
    pub retire_streams: Vec<StreamRetirement>,
}

impl InboxConfig {
    pub fn from_table(table: Option<&toml::Table>) -> Result<Self, String> {
        let config: Self = toml::Value::Table(table.cloned().ok_or("inbox config required")?)
            .try_into()
            .map_err(|e: toml::de::Error| e.to_string())?;
        if !config.directory.is_absolute()
            || config.handler.is_empty()
            || config.handler.len() > 256
        {
            return Err(
                "inbox requires an absolute directory and a handler name of 1..256 bytes".into(),
            );
        }
        for stream in &config.retire_streams {
            stream.validate().map_err(|e| e.to_string())?;
        }
        Ok(config)
    }
}

/// Link a pure transition into an application runner. Its state format and
/// compatibility checks belong to that application, including during recovery.
pub struct InboxHandler {
    pub name: &'static str,
    pub initial: &'static [u8],
    pub validate_state: fn(&[u8]) -> Result<(), String>,
    pub apply: fn(&[u8], &DurableEnvelope) -> Result<Bytes, String>,
}
parrot_api::message::inventory::collect!(InboxHandler);

/// Register alongside a target handler that can distinguish its current state
/// format from all supported prior formats. Reject unrecognized input and keep
/// conversion free of external effects: the host may retry it after a crash.
pub struct InboxHandlerMigration {
    pub handler: &'static str,
    pub convert: fn(&[u8]) -> Result<Bytes, String>,
}
parrot_api::message::inventory::collect!(InboxHandlerMigration);

impl InboxHandler {
    pub fn named(name: &str) -> Result<&'static Self, String> {
        let mut found =
            parrot_api::message::inventory::iter::<Self>().filter(|entry| entry.name == name);
        let entry = found
            .next()
            .ok_or_else(|| format!("unknown inbox handler {name}"))?;
        if found.next().is_some() {
            return Err(format!("ambiguous inbox handler {name}"));
        }
        Ok(entry)
    }

    pub(crate) fn migration(&self) -> Result<Option<InboxStateMigration>, InboxError> {
        let mut migrations = parrot_api::message::inventory::iter::<InboxHandlerMigration>()
            .filter(|migration| migration.handler == self.name);
        let migration = migrations.next().map(|entry| InboxStateMigration {
            validate: self.validate_state,
            convert: entry.convert,
        });
        if migrations.next().is_some() {
            return Err(InboxError::Invalid(format!(
                "ambiguous state migration for {}",
                self.name
            )));
        }
        Ok(migration)
    }

    pub async fn open(
        &'static self,
        directory: &Path,
        node: &str,
        path: &str,
    ) -> Result<TransactionalInbox, InboxError> {
        (self.validate_state)(self.initial).map_err(InboxError::Invalid)?;
        let inbox = TransactionalInbox::open_with_migration(
            directory,
            node,
            path,
            Bytes::from_static(self.initial),
            InboxLimits::default(),
            self.migration()?,
            move |prior, message| {
                (self.validate_state)(prior)?;
                let next = (self.apply)(prior, message)?;
                (self.validate_state)(&next)?;
                Ok(next)
            },
        )
        .await?;
        (self.validate_state)(&inbox.handle().snapshot().state).map_err(InboxError::Invalid)?;
        Ok(inbox)
    }
}

pub const COUNTER: InboxHandler = InboxHandler {
    name: "parrot.counter.v1",
    initial: &[0; 8],
    validate_state: |state| {
        if state.len() == 8 {
            Ok(())
        } else {
            Err("invalid durable counter state".into())
        }
    },
    apply: |state, message| {
        if message.type_key != "bin:deploy::NInc#v1" {
            return Err("durable counter requires NInc".into());
        }
        let delta: u64 = parrot_api::message::serde_remote_deserialize(&message.payload)?;
        let total = u64::from_le_bytes(
            state
                .try_into()
                .map_err(|_| "invalid durable counter state")?,
        )
        .checked_add(delta)
        .ok_or("durable counter overflow")?;
        Ok(Bytes::copy_from_slice(&total.to_le_bytes()))
    },
};
parrot_api::message::inventory::submit!(COUNTER);
