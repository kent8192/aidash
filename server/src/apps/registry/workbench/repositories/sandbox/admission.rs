//! Session admission reuses the native expiry, concurrency count and active-slot insert on one scope.
use super::{Repository, Scope};
use crate::apps::registry::workbench::models::AgentTestSession;
use aidash_application::{
	OutsideTx, Result,
	outside_tx::Within,
	ports::registry::workbench::sandbox::admission::{AdmissionRepository, AdmissionScope},
};
use aidash_domain::registry::workbench::{
	Draft,
	sandbox::{TestLimits, TestSession},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde_json::Value;
use uuid::Uuid;
impl AdmissionRepository for Repository {
	fn with_admission<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn AdmissionScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		self.with_session_scope(outside, move |scope, within| work(scope, within))
	}
}
#[async_trait]
impl AdmissionScope for Scope<'_> {
	async fn complete_listing(&mut self, id: Uuid, mut scenario: Value) -> Result<TestSession> {
		scenario["starter_identity"] = starter(&self.actor);
		scenario["starter_subject"] = starter_subject(&self.actor);
		AgentTestSession::complete_listing(self.tx, id, scenario)
			.await
			.map_err(Into::into)
	}
	async fn admit(
		&mut self,
		draft: &Draft,
		limits: &TestLimits,
		mut scenario: Value,
		conversation: Value,
	) -> Result<TestSession> {
		scenario["starter_identity"] = starter(&self.actor);
		scenario["starter_subject"] = starter_subject(&self.actor);
		AgentTestSession::admit(
			self.tx,
			&draft.clone().into(),
			&limits.clone().into(),
			scenario,
			conversation,
		)
		.await
		.map_err(Into::into)
	}
}

fn starter(actor: &crate::authorization::identity::Actor) -> Value {
	match actor {
		crate::authorization::identity::Actor::Subject(identity) => identity
			.http_session
			.as_ref()
			.map(|session| serde_json::json!(session.identity_id))
			.unwrap_or(Value::Null),
		_ => Value::Null,
	}
}

fn starter_subject(actor: &crate::authorization::identity::Actor) -> Value {
	match actor {
		crate::authorization::identity::Actor::Subject(identity)
			if identity.http_session.is_some() =>
		{
			serde_json::json!(identity.subject)
		}
		_ => Value::Null,
	}
}
