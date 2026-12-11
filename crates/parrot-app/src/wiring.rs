//! Generation-bound application references. Connections grant message access;
//! component references retain the underlying target's stop capability.
//! Closing a generation rejects subsequent polling of component stops and sends,
//! including futures created before closure but not yet polled.
//! Message and stop futures retain their construction-time trace context (including None)
//! through polling and disposal. A connection adds no synthetic handler span.
use parrot_api::{
    address::ActorRef,
    errors::ActorError,
    types::{ActorResult, BoxedActorRef, BoxedFuture, BoxedMessage},
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

#[derive(Debug)]
pub(crate) struct WiredRef {
    source: Option<String>,
    target: Arc<dyn ActorRef>,
    admitted: Admission,
    access: Access,
}
#[derive(Clone, Debug)]
enum Admission {
    Application(Arc<AtomicBool>),
    #[cfg(feature = "host")]
    Inbound {
        host: Option<crate::assemble::ApplicationAdmission>,
        tree: parrot::thread::system::IngressAdmission,
    },
}
#[derive(Clone, Copy, Debug)]
enum Access {
    Connection,
    Component,
}
impl WiredRef {
    pub(crate) fn connection(
        source: String,
        target: BoxedActorRef,
        admitted: Arc<AtomicBool>,
    ) -> Self {
        Self {
            source: Some(source),
            target: target.into(),
            admitted: Admission::Application(admitted),
            access: Access::Connection,
        }
    }
    pub(crate) fn component(
        source: String,
        target: BoxedActorRef,
        admitted: Arc<AtomicBool>,
    ) -> Self {
        Self {
            source: Some(source),
            target: target.into(),
            admitted: Admission::Application(admitted),
            access: Access::Component,
        }
    }
    pub(crate) fn owned_component(target: Arc<dyn ActorRef>, admitted: Arc<AtomicBool>) -> Self {
        Self {
            source: None,
            target,
            admitted: Admission::Application(admitted),
            access: Access::Component,
        }
    }
    #[cfg(feature = "host")]
    pub(crate) fn inbound(
        target: Arc<dyn ActorRef>,
        host: Option<crate::assemble::ApplicationAdmission>,
        tree: parrot::thread::system::IngressAdmission,
    ) -> Self {
        Self {
            source: None,
            target,
            admitted: Admission::Inbound { host, tree },
            access: Access::Component,
        }
    }
    fn check(&self) -> ActorResult<()> {
        let open = match &self.admitted {
            Admission::Application(flag) => flag.load(Ordering::Acquire),
            #[cfg(feature = "host")]
            Admission::Inbound { host, tree } => {
                tree.is_open() && host.as_ref().is_none_or(|gate| gate.is_open())
            }
        };
        if open {
            Ok(())
        } else {
            Err(ActorError::Stopped)
        }
    }
}
impl ActorRef for WiredRef {
    fn published_state(&self) -> Option<parrot_api::published_state::StateView> {
        if !matches!(self.access, Access::Component) || self.check().is_err() {
            return None;
        }
        self.target.published_state()
    }
    fn business_drain(&self) -> Option<parrot_api::address::BusinessDrain> {
        match self.access {
            Access::Connection => None,
            Access::Component => self.target.business_drain(),
        }
    }
    fn mailbox_id(&self) -> Option<parrot_api::address::MailboxId> {
        self.target.mailbox_id()
    }
    fn death_watch(&self) -> Option<parrot_api::death_watch::DeathWatch> {
        self.target.death_watch()
    }
    fn retirement_status(&self) -> parrot_api::address::RetirementStatus {
        match self.access {
            Access::Connection => parrot_api::address::RetirementStatus::Unsupported,
            Access::Component => self.target.retirement_status(),
        }
    }
    fn send<'a>(&'a self, message: BoxedMessage) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(parrot_api::trace::capture(async move {
            self.check()?;
            self.target.send(message).await
        }))
    }
    fn send_with_timeout<'a>(
        &'a self,
        message: BoxedMessage,
        timeout: Option<Duration>,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(parrot_api::trace::capture(async move {
            self.check()?;
            self.target.send_with_timeout(message, timeout).await
        }))
    }
    fn deliver<'a>(&'a self, message: BoxedMessage) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(parrot_api::trace::capture(async move {
            self.check()?;
            self.target.deliver(message).await
        }))
    }
    fn send_with_options<'a>(
        &'a self,
        message: BoxedMessage,
        options: parrot_api::message::MessageOptions,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(parrot_api::trace::capture(async move {
            self.check()?;
            self.target.send_with_options(message, options).await
        }))
    }
    fn deliver_with_options<'a>(
        &'a self,
        message: BoxedMessage,
        options: parrot_api::message::MessageOptions,
    ) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(parrot_api::trace::capture(async move {
            self.check()?;
            self.target.deliver_with_options(message, options).await
        }))
    }
    fn stop<'a>(&'a self) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(parrot_api::trace::capture(async move {
            match self.access {
                Access::Connection => Err(ActorError::MessageHandlingError("a wiring connection does not own its target; stop the application through its assembling context".into())),
                Access::Component => {
                    self.check()?;
                    self.target.stop().await
                }
            }
        }))
    }
    fn path(&self) -> String {
        self.source.clone().unwrap_or_else(|| self.target.path())
    }
    fn is_alive<'a>(&'a self) -> BoxedFuture<'a, bool> {
        Box::pin(async move {
            self.check().is_ok() && self.target.is_alive().await && self.check().is_ok()
        })
    }
    fn clone_boxed(&self) -> BoxedActorRef {
        Box::new(Self {
            source: self.source.clone(),
            target: self.target.clone_boxed().into(),
            admitted: self.admitted.clone(),
            access: self.access,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
