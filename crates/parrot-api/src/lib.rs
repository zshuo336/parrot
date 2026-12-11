//! # Parrot Actor Framework API
//!
//! Parrot is a language-agnostic Actor framework API specification that provides a unified interface
//! for building distributed, concurrent, and fault-tolerant applications using the Actor model.
//!
//! ## Design Principles
//!
//! - **Language Agnostic**: The API is designed to be implemented in any programming language while
//!   maintaining consistent behavior and semantics.
//! - **Type Safety**: Strong typing ensures compile-time correctness of actor interactions.
//! - **Fault Tolerance**: Built-in supervision strategies and error handling mechanisms.
//! - **Scalability**: Support for distributed systems and concurrent processing.
//! - **Flexibility**: Extensible design allowing custom implementations while maintaining core guarantees.
//!
//! ## Core Components
//!
//! The framework consists of several core components:
//!
//! - **Actor System**: The top-level container that manages actor lifecycle and resources
//! - **Actors**: Basic units of computation that process messages
//! - **Messages**: Typed communication protocol between actors
//! - **Supervision**: Hierarchical error handling and recovery strategies
//! - **Streams**: Support for reactive stream processing
//!
//! ## Usage Example
//!
//! ```rust
//! use parrot_api::{actor::{Actor, ActorState, EmptyConfig}, context::ActorContext, message::Message, types::{ActorResult, BoxedFuture, BoxedMessage}};
//!
//! // Define a message
//! struct Ping;
//! impl Message for Ping { type Result = (); }
//!
//! // Define an actor (illustrative minimal implementation)
//! struct PingActor;
//!
//! impl Actor for PingActor {
//!     type Config = EmptyConfig;
//!     type Context = dyn ActorContext;
//!
//!     fn init<'a>(&'a mut self, _ctx: &'a mut Self::Context) -> BoxedFuture<'a, ActorResult<()>> {
//!         Box::pin(async { Ok(()) })
//!     }
//!
//!     fn receive_message<'a>(&'a mut self, msg: BoxedMessage, _ctx: &'a mut Self::Context) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
//!         Box::pin(async move { Ok(msg) })
//!     }
//!
//!     fn state(&self) -> ActorState {
//!         ActorState::Running
//!     }
//! }
//!
//! # async fn example() {
//! // Spawn through a concrete actor system implementation; see the
//! // engine crates (e.g. `parrot::thread::ThreadActorSystem`).
//! # let _ = PingActor;
//! # }
//! ```
//!
//! ## Module Organization
//!
//! - [`actor`]: Core actor traits and implementations
//! - [`address`]: Actor addressing and location transparency
//! - [`context`]: Actor execution context and lifecycle management
//! - [`message`]: Message definitions and handling
//! - [`supervisor`]: Supervision strategies and fault tolerance
//! - [`system`]: Actor system management and configuration
//! - [`runtime`]: Runtime configuration and execution environment
//! - [`errors`]: Error types and handling
//! - [`stream`]: Stream processing capabilities
//! - [`types`]: Common type definitions
//! - [`priority`]: Priority constants

extern crate self as parrot_api;

pub mod actor;
pub mod address;
#[doc(hidden)]
pub mod batch_dispatch;
pub mod context;
pub mod death_watch;
pub mod engine;
pub mod errors;
pub mod local_typed;
pub mod macros;
pub mod message;
mod owned_input;
pub mod priority;
pub mod published_state;
pub mod receptionist;
mod receptionist_scope;
#[cfg(feature = "remote")]
mod remote_decode;
pub mod runtime;
pub mod sender;
pub mod stream;
mod stream_dispatch;
pub mod supervisor;
pub mod system;
pub mod trace;
pub mod typed;
pub mod typed_channel;
pub mod types;
mod watch_input;

pub use actor::{
    ActixEngineExt, Actor, ActorConfig, ActorFactory, ActorState, EngineContextHandle,
};
pub use address::{ActorPath, ActorRef};
pub use context::ActorContext;
pub use engine::{ActorRefErased, BoxedActorRefErased, BoxedResult, EngineRuntime, ErasedActor};
pub use engine::{
    AsyncEngineCatalog, AsyncEngineRegistration, AsyncEngineRuntime, RuntimeActor, SpawnOptions,
};
pub use message::{Message, MessageEnvelope, MessageOptions, MessagePriority};
pub use runtime::TokioActorRuntime;
pub use stream::{ActorStreamHandler, StreamHandler, StreamRegistry, StreamRegistryExt};
pub use supervisor::{DeathReason, SupervisionDecision, SupervisorStrategy};
pub use system::{ActorSystem, ActorSystemConfig, SystemError};
pub use typed::{ParrotMsgVariant, ParrotTypedDispatch, TypedAskRef, TypedReceive};

// Re-export priority constants for convenience
pub use priority::{BACKGROUND, CRITICAL, HIGH, LOW, NORMAL};

// Re-export derive macros for convenience. `Message` is also a trait name, so
// the macro is exposed under an explicit alias to avoid a name clash.
pub use parrot_api_derive::Message as MessageDerive;
pub use parrot_api_derive::ParrotActor;
pub use parrot_api_derive::ParrotTypedActor;

pub mod typed_context;
