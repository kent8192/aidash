//! Owned control sessions bind the trusted actor to lifecycle effects and audit.
use super::lifecycle::NativeLifecycle;
use crate::{
	Error,
	authorization::{access::Access, identity::Actor},
	federation::Federation,
};
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	authorization::Snapshot,
	ports::generation::lifecycle::{
		GenerationControlScope, GenerationControls, GenerationLifecycleScope,
	},
};
use aidash_domain::generation::lifecycle::GenerationRequestStatus as GenerationStatus;
use aidash_domain::{
	generation::requests::{Control, Request},
	identity::Principal,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

use uuid::Uuid;
pub(crate) struct NativeControls {
	pub runtime: Federation,
	pub actor: Actor,
	pub principal: Principal,
}
struct Scope<'a> {
	runtime: &'a Federation,
	access: &'a mut Access,
}
impl Scope<'_> {
	fn lifecycle(&mut self) -> NativeLifecycle<'_> {
		NativeLifecycle {
			runtime: self.runtime,
			transaction: &mut self.access.tx,
		}
	}
}
#[async_trait]
impl GenerationControls for NativeControls {
	fn principal(&self) -> &Principal {
		&self.principal
	}
	async fn visible_shared(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> aidash_application::Result<bool> {
		let Actor::Subject(identity) = &self.actor else {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		if identity.tenant != tenant {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		Access::scoped_deciding(outside, &self.runtime.store, identity, async |access| {
			let job = crate::generation::lifecycle::load(&mut access.tx, tenant, id).await?;
			aidash_application::generation::visibility::visible(
				&mut crate::bootstrap::generation_visibility_scope(access),
				&job,
			)
			.await
			.map_err(Error::from)
		})
		.await
		.map_err(aidash_application::Error::from)
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		scope: &'o TenancyScope,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn GenerationControlScope,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<
					's,
					aidash_application::Result<()>,
				> + Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, aidash_application::Result<()>> {
		use aidash_domain::generation::requests::Action;
		let Actor::Subject(identity) = &self.actor else {
			return Box::pin(async {
				Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				))
			});
		};
		match identity.tenancy() {
			Ok(actual) if actual == *scope => {}
			Ok(_) => {
				return Box::pin(async {
					Err(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					))
				});
			}
			Err(error) => return Box::pin(async move { Err(error.into()) }),
		}
		let runtime = &self.runtime;
		let actions =
			[Action::Approve, Action::Stop, Action::Delete].map(|action| action.authorization());
		let fut = Access::scoped_boxed_change(
			outside,
			&runtime.store,
			identity,
			Some(&actions),
			move |access, _within| {
				Box::pin(async move {
					let mut scope = Scope { runtime, access };
					work(&mut scope, std::marker::PhantomData)
						.await
						.map_err(Error::from)
				})
			},
		);
		Box::pin(async move { fut.await.map_err(Into::into) })
	}
	fn notify(&self) {
		self.runtime.notify.notify_waiters();
	}
}
#[async_trait]
impl GenerationControlScope for Scope<'_> {
	async fn visible_row(&mut self, job: &Request) -> aidash_application::Result<bool> {
		aidash_application::generation::visibility::visible_row(
			&mut crate::bootstrap::generation_visibility_scope(self.access),
			job,
		)
		.await
	}
	async fn decide(&mut self, job: &Request, action: &str) -> aidash_application::Result<bool> {
		let resource = self
			.access
			.resource("generation", job.id, job.resource_attributes());
		self.access
			.decide(&resource, action)
			.await
			.map_err(Into::into)
	}
	async fn decide_catalog(&mut self, job: &Request) -> aidash_application::Result<bool> {
		let entry: crate::registry::Entry = serde_json::from_value(job.definition.clone())?;
		let resource = self.access.resource(
			"registry",
			format!("{}/{}@{}", entry.kind, entry.id, entry.version),
			aidash_application::authorization::catalog::attributes(&entry),
		);
		self.access
			.decide(&resource, "catalog.approve")
			.await
			.map_err(Into::into)
	}
}
#[async_trait]
impl GenerationLifecycleScope for Scope<'_> {
	fn node_id(&self) -> &str {
		self.runtime.config.deployment.as_str()
	}
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}
	async fn unused(
		&mut self,
		job: &Request,
	) -> aidash_application::Result<aidash_domain::generation::policy::Allowances> {
		self.lifecycle().unused(job).await
	}
	async fn release_policy(
		&mut self,
		job: &Request,
		unused_calls: &aidash_domain::generation::policy::Allowances,
	) -> aidash_application::Result<()> {
		self.lifecycle().release_policy(job, unused_calls).await
	}
	async fn mark_quota_released(&mut self, job: &Request) -> aidash_application::Result<()> {
		self.lifecycle().mark_quota_released(job).await
	}
	async fn cancel_runs(&mut self, job: &Request) -> aidash_application::Result<()> {
		self.lifecycle().cancel_runs(job).await
	}
	async fn authority(&mut self, tenant: &str) -> aidash_application::Result<Snapshot> {
		self.lifecycle().authority(tenant).await
	}
	async fn save_authority(
		&mut self,
		job: &Request,
		snapshot: &Snapshot,
		actor: &str,
	) -> aidash_application::Result<()> {
		self.lifecycle().save_authority(job, snapshot, actor).await
	}
	async fn retire_catalog(&mut self, job: &Request) -> aidash_application::Result<Option<i64>> {
		self.lifecycle().retire_catalog(job).await
	}
	async fn record_retirement(
		&mut self,
		job: &Request,
		revision: i64,
		actor: &str,
	) -> aidash_application::Result<()> {
		self.lifecycle()
			.record_retirement(job, revision, actor)
			.await
	}
	async fn update_status(
		&mut self,
		job: &Request,
		status: GenerationStatus,
	) -> aidash_application::Result<Request> {
		self.lifecycle().update_status(job, status).await
	}
	async fn history(
		&mut self,
		job: &Request,
		status: GenerationStatus,
		actor: &str,
		reason: &str,
	) -> aidash_application::Result<()> {
		self.lifecycle().history(job, status, actor, reason).await?;
		Ok(())
	}
	async fn event(
		&mut self,
		thread: Uuid,
		kind: &str,
		data: Value,
	) -> aidash_application::Result<()> {
		self.lifecycle().event(thread, kind, data).await
	}
	async fn replay(
		&mut self,
		job: &Request,
		status: GenerationStatus,
		actor: &str,
		input: &Control,
	) -> aidash_application::Result<bool> {
		self.lifecycle().replay(job, status, actor, input).await
	}
	async fn load(&mut self, tenant: &str, id: Uuid) -> aidash_application::Result<Request> {
		self.lifecycle().load(tenant, id).await
	}
}
