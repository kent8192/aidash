//! Commit-time verified Conductor waits (ADR 0240 §6).
//!
//! Before a Conductor waits or completes the Card, the Card Writer evaluates a
//! [`ConductorWaitIntent`] against one [`CardWaitSnapshot`]: the Card's
//! Conductor Request ledger and its Card-wide wait graph, read in the same
//! transaction. The answer is either a [`ConductorWaitPermit`] or a
//! [`ConductorWaitDenial`] listing everything that stands in the way.
//!
//! A wait that leaves the Card's work to others ([`AbandoningWait`]), and
//! normal completion, are denied while
//!
//! 1. any Conductor Request on the Card is open,
//! 2. the Conductor waiting on its awaited work would close a wait cycle,
//! 3. an awaited dependency has no progress owner independent of the
//!    Conductor, or nothing awaited makes progress on its own, or
//! 4. a Join anywhere misses a mandatory branch.
//!
//! A [`ResolutionWait`] (a person's approval or answer, an Operation, an owned
//! pause) is how the Conductor resolves an open request, so it is permitted
//! under its own resolver whatever is open.
//!
//! The permit is a judgment about one snapshot. It cannot be cloned,
//! serialized or kept past the snapshot it borrows, and redeeming it consumes
//! it, so it is never reused in another transaction.
mod denial;
mod intent;
mod permit;
mod snapshot;

pub use denial::{ConductorWaitDenial, DeniedWait};
pub use intent::{AbandoningWait, ConductorWaitIntent, ResolutionWait};
pub use permit::{AllowedWait, ConductorWaitPermit};
pub use snapshot::CardWaitSnapshot;

#[cfg(test)]
mod differential;
#[cfg(test)]
mod tests;
