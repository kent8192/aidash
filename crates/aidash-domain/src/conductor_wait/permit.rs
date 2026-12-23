use super::AbandoningWait;
use crate::{run_state::WaitResolver, topology::team::deadlock::WaitNode};
use std::marker::PhantomData;
use uuid::Uuid;

/// The wait or completion a permit allows.
///
/// Like the permit it comes from, it is not `Clone`: the transition that
/// commits it consumes it.
#[derive(Debug, PartialEq, Eq)]
pub enum AllowedWait {
	Abandon {
		wait: AbandoningWait,
		awaits: Vec<WaitNode>,
	},
	Complete,
	/// A resolution wait under its own resolver.
	Resolve(WaitResolver),
}

/// An in-memory judgment that the Conductor may wait or complete, valid for
/// the [`super::CardWaitSnapshot`] it borrows and nothing else (ADR 0240 §6).
///
/// Only [`super::CardWaitSnapshot::evaluate`] grants one. It is neither
/// `Clone`, `Copy`, `Serialize` nor `Deserialize`, so it cannot be copied,
/// persisted or cached into another transaction, and [`Self::redeem`]
/// consumes it.
#[derive(Debug)]
#[must_use = "a permit is single-use: redeem it in the transaction that evaluated it"]
pub struct ConductorWaitPermit<'snapshot> {
	card: Uuid,
	allowed: AllowedWait,
	snapshot: PhantomData<&'snapshot ()>,
}

impl ConductorWaitPermit<'_> {
	pub(super) fn grant(card: Uuid, allowed: AllowedWait) -> Self {
		Self {
			card,
			allowed,
			snapshot: PhantomData,
		}
	}

	pub fn card(&self) -> Uuid {
		self.card
	}

	pub fn allowed(&self) -> &AllowedWait {
		&self.allowed
	}

	/// Consume the permit for the transition that commits the wait.
	pub fn redeem(self) -> AllowedWait {
		self.allowed
	}
}
