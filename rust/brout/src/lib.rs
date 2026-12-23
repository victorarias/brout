//! brout routes System One decision requests to the providers that answer them.
//!
//! This is the Rust port of brout's Go packages, module for package:
//! [`decision`], [`provider`], [`router`], [`gateway`] and [`server`]. The Go code is
//! the one in use; rust/README.md says how the two are kept equal and what
//! differs.
//!
//! brout starts tasks in one place only, [`server::Server::serve`], and on the
//! tracker its caller passes. The HTTP client of a gateway keeps a task for
//! each pooled connection, and they end when the gateway is dropped.

pub mod decision;
pub mod gateway;
pub mod golang;
pub mod provider;
pub mod router;
pub mod server;

/// A future that a trait object returns.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;
