// Parrot Actor Framework Implementation
//
// This crate provides an implementation of the Parrot Actor Framework API
// using native Thread and Actix runtimes.

// Initialization and supervision compose deeply nested Send future obligations.
#![recursion_limit = "256"]

/// Run a derived actor on the Actix engine. The synchronous handler receives
/// the request on the actor's mailbox and returns its reply.
///
/// ```
/// use parrot::{actix as __parrot_engine, ParrotActor};
/// use parrot_api::actor::{EmptyConfig, EngineContextHandle};
/// use parrot_api::types::{ActorResult, BoxedMessage};
///
/// #[derive(Debug, ParrotActor)]
/// #[ParrotActor(engine = "actix")]
/// struct Echo;
///
/// impl Echo {
///     async fn handle_message(&mut self, msg: BoxedMessage,
///         _: &mut __parrot_engine::EngineContext<Self>) -> ActorResult<BoxedMessage> {
///         Ok(msg)
///     }
///     fn handle_message_engine(&mut self, msg: BoxedMessage,
///         _: &mut __parrot_engine::EngineContext<Self>, _: EngineContextHandle)
///         -> Option<ActorResult<BoxedMessage>> {
///         Some(Ok(msg))
///     }
/// }
///
/// actix::System::new().block_on(async {
///     let system = __parrot_engine::ActixActorSystem::new().await.unwrap();
///     let actor = system.spawn_root_typed(Echo, EmptyConfig).await.unwrap();
///     let reply = actor.send(Box::new(42_u32)).await.unwrap();
///     assert_eq!(*reply.downcast::<u32>().unwrap(), 42);
///     system.shutdown().await.unwrap();
/// });
/// ```
pub mod actix;
mod broadcast;
mod children;
mod constructor;
mod context_message;
mod context_tasks;
mod error_receipt;
mod io_runtime;
pub mod logging;
pub mod mirror;
#[cfg(test)]
mod operation_timeout_contracts;
mod owned_payload;
mod receive_timeout;
pub mod root_cohort;
mod stop_context;
mod streams;
mod supervision_policy;
pub mod system;
#[cfg(test)]
pub(crate) mod test_support;
/// Run a derived actor on the thread engine. Its asynchronous handler receives
/// the engine context selected by the module binding.
///
/// ```
/// use parrot::{thread as __parrot_engine, ParrotActor};
/// use parrot_api::address::ActorRef;
/// use parrot_api::types::{ActorResult, BoxedMessage};
///
/// #[derive(Debug, ParrotActor)]
/// #[ParrotActor(engine = "thread")]
/// struct Echo;
///
/// impl Echo {
///     async fn handle_message(&mut self, msg: BoxedMessage,
///         _: &mut __parrot_engine::EngineContext<Self>) -> ActorResult<BoxedMessage> {
///         Ok(msg)
///     }
/// }
///
/// # #[tokio::main]
/// # async fn main() {
/// let system = __parrot_engine::ThreadActorSystem::shared(Default::default());
/// let actor = system.spawn_at(Echo, "/echo", None, Default::default()).await.unwrap();
/// let reply = actor.send(Box::new(42_u32)).await.unwrap();
/// assert_eq!(*reply.downcast::<u32>().unwrap(), 42);
/// system.shutdown_internal().await.unwrap();
/// # }
/// ```
pub mod thread;
mod typed_supervision;

// Re-export commonly used types
pub use actix::*;
pub use parrot_api_derive::*;
pub use system::*; // Re-export all macros from parrot-api-derive

pub mod typed_context;

mod escalation_pause;
