// SPDX-License-Identifier: AGPL-3.0-only
use super::LeaseParams;
use crate::{
    roles::directory::{
        network::NetworkDirectoryError,
        ownership::{OwnershipClusterClient, OwnershipCommand, OwnershipOutcome, OwnershipStatus},
    },
    NodeAddr, RemoteActorSystem,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::watch, task::JoinHandle};

const POLL: Duration = Duration::from_millis(500);
const RPC: Duration = Duration::from_secs(1);
// With monotonic clocks within +/-1% of real time, a fast observer must
// wait at least 10s * 1.01 / 0.99 for a slow owner's ten seconds to elapse.
const DRIFT_MARGIN: Duration = Duration::from_millis(250);

/// A committed acquisition and its latest committed renewal. The epoch stays
/// fixed for one activation. External effects need a receiver-side fence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SingletonGrant {
    pub epoch: u64,
    pub revision: u64,
    pub expires_at: Instant,
}

/// A candidate driven by a durable Directory and a local monotonic clock.
/// All candidates for a name must use the same group, this protocol and a
/// clock which advances across pauses within the documented drift bound.
/// Dropping the handle cancels renewal. A successor waits out the last grant.
pub struct SingletonElection {
    view: SingletonLeaseView,
    driver: JoinHandle<()>,
}

/// Read-only admission check. Clones cannot keep the election driver running.
#[derive(Clone)]
pub struct SingletonLeaseView {
    grants: watch::Receiver<Option<SingletonGrant>>,
    shutdown: watch::Receiver<bool>,
}
impl SingletonLeaseView {
    pub fn current(&self) -> Option<SingletonGrant> {
        if *self.shutdown.borrow() || self.grants.has_changed().is_err() {
            return None;
        }
        self.grants
            .borrow()
            .filter(|g| Instant::now() < g.expires_at)
    }
}

impl SingletonElection {
    /// Start the three-second renewal loop on the current Tokio runtime.
    /// Use a stable name across candidate restarts and distinct names for
    /// independent services. A new process cannot inherit a previous grant.
    pub fn start(
        remote: Arc<RemoteActorSystem>,
        group: impl Into<String>,
        routes: Vec<NodeAddr>,
        name: &str,
    ) -> Result<Self, NetworkDirectoryError> {
        if name.is_empty()
            || name.len() > 128
            || matches!(name, "." | "..")
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(NetworkDirectoryError::Invalid(
                "invalid singleton name".into(),
            ));
        }
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|e| NetworkDirectoryError::Invalid(e.to_string()))?;
        let shutdown = remote.shutdown_signal();
        let mut stop = shutdown.clone();
        let driver = Candidate {
            node: remote.config.node_id.clone(),
            resource: format!("/singletons/{name}"),
            directory: OwnershipClusterClient::new(remote, group, routes)?,
            observed: None,
            params: LeaseParams::default(),
        };
        let (publish, grants) = watch::channel(None);
        let driver = runtime.spawn(async move {
            if !*stop.borrow_and_update() {
                tokio::select! {
                    biased;
                    _ = stop.changed() => {}
                    _ = driver.run(&publish) => {}
                }
            }
        });
        Ok(Self {
            view: SingletonLeaseView { grants, shutdown },
            driver,
        })
    }

    /// Check current local authority immediately before admitting work.
    /// A previously copied grant is historical after loss or expiry.
    pub fn current(&self) -> Option<SingletonGrant> {
        self.view.current()
    }

    pub fn view(&self) -> SingletonLeaseView {
        self.view.clone()
    }

    /// Wait for acquisition, renewal, loss or driver exit. Notifications can
    /// coalesce. Compare the current epoch with the attached actor's epoch.
    pub async fn changed(&mut self) -> Result<(), NetworkDirectoryError> {
        self.view
            .grants
            .changed()
            .await
            .map_err(|_| NetworkDirectoryError::Closed)
    }
}
impl Drop for SingletonElection {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

struct Candidate {
    node: String,
    resource: String,
    directory: OwnershipClusterClient,
    observed: Option<(u64, Instant)>,
    params: LeaseParams,
}

enum Source {
    Vacant(Option<u64>),
    Held(u64),
}
impl Candidate {
    async fn run(mut self, publish: &watch::Sender<Option<SingletonGrant>>) {
        let mut active = None;
        let mut directory_failed = false;
        loop {
            let started = Instant::now();
            active = match self.step(active).await {
                Ok(next) => {
                    directory_failed = false;
                    next
                }
                Err(error) => {
                    if !directory_failed {
                        tracing::warn!(resource=%self.resource, %error, "singleton authority unavailable");
                    }
                    directory_failed = true;
                    None
                }
            };
            publish.send_if_modified(|previous| {
                if *previous == active {
                    return false;
                }
                *previous = active;
                true
            });
            let interval = if active.is_some() {
                self.params.renew_interval
            } else {
                POLL
            };
            tokio::time::sleep_until((started + interval).into()).await;
        }
    }

    async fn eligible_source(&mut self) -> Result<Option<Source>, NetworkDirectoryError> {
        let observation = self.directory.observe(&self.resource, RPC).await?;
        let OwnershipStatus::Applied {
            outcome: OwnershipOutcome::Observed(record),
            ..
        } = observation
        else {
            return Err(NetworkDirectoryError::Operation(
                "invalid singleton observation".into(),
            ));
        };
        let Some(record) = record else {
            return Ok(Some(Source::Vacant(None)));
        };
        if record.resource != self.resource {
            return Err(NetworkDirectoryError::Operation(
                "invalid singleton resource".into(),
            ));
        }
        if record.holder.is_none() {
            return Ok(Some(Source::Vacant(Some(record.generation))));
        }
        // Even if the previous process used our authenticated identity, wait
        // out its last committed renewal before trying to consume that revision.
        if let Some((revision, since)) = self.observed {
            if revision == record.generation {
                return Ok((since.elapsed() >= self.params.lease + DRIFT_MARGIN)
                    .then_some(Source::Held(revision)));
            }
        }
        self.observed = Some((record.generation, Instant::now()));
        Ok(None)
    }

    async fn step(
        &mut self,
        active: Option<SingletonGrant>,
    ) -> Result<Option<SingletonGrant>, NetworkDirectoryError> {
        let active = active.filter(|g| Instant::now() < g.expires_at);
        let source = if let Some(grant) = active {
            Source::Held(grant.revision)
        } else if let Some(source) = self.eligible_source().await? {
            source
        } else {
            return Ok(None);
        };
        // Charge request, commit and reply time to the owner's lease. A late
        // receipt cannot extend an expired incarnation, even if it committed.
        let start = Instant::now();
        let nonce = uuid::Uuid::new_v4().to_string();
        let source_generation = match source {
            Source::Vacant(expected) => expected.unwrap_or(0),
            Source::Held(revision) => revision,
        };
        let status = match source {
            Source::Held(source) => {
                self.directory
                    .replace_shard_holder(&nonce, &self.resource, source, RPC)
                    .await?
            }
            Source::Vacant(expected) => {
                self.directory
                    .submit_shard_control(
                        &nonce,
                        &OwnershipCommand::Claim {
                            resource: self.resource.clone(),
                            expected,
                        },
                        RPC,
                    )
                    .await?
            }
        };
        let now = Instant::now();
        let expires_at = start + self.params.lease;
        match status {
            OwnershipStatus::Applied {
                outcome: OwnershipOutcome::Changed(r),
                ..
            } if r.resource == self.resource
                && r.holder.as_ref() == Some(&self.node)
                && r.generation > source_generation
                && now < expires_at
                && active.is_none_or(|g| now < g.expires_at) =>
            {
                self.observed = None;
                Ok(Some(SingletonGrant {
                    epoch: active.map_or(r.generation, |g| g.epoch),
                    revision: r.generation,
                    expires_at,
                }))
            }
            _ => Ok(None),
        }
    }
}
