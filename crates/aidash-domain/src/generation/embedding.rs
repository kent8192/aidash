//! Generated embedding attempts and input-size estimates.
use crate::{Error, Result, registry::EntityRef};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
	Query(Option<Uuid>),
	Index(Uuid),
	Reference,
	ReferenceQuery(Uuid),
}

/// Durable attempt metadata is independent of its ORM representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
	pub id: Uuid,
	pub thread: Uuid,
	pub origin: Origin,
	pub provider: EntityRef,
	pub request_bytes: i64,
}

pub fn reservation_amount(request_bytes: usize) -> Result<i64> {
	request_bytes
		.checked_add(1024)
		.and_then(|amount| i64::try_from(amount).ok())
		.ok_or_else(|| Error::Invalid("embedding input reservation overflow".into()))
}

#[cfg(test)]
mod tests;
