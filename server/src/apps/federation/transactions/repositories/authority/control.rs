//! Native authority scopes retain the physical transaction across application calls.
use super::super::transport;
use super::{Scope, persistence};
use crate::apps::federation::transactions::{
	models::coordinator_records,
	serializers::authority as dto,
	services::{coordinator, fault, gate},
};
use crate::{authorization::access::Access, federation::Federation};
use aidash_application::{
	Result,
	ports::transactions::{
		TransactionAuthorityScope,
		authority::{AuthorityRepository, ControlScope, SourcePurpose, SubmissionScope},
	},
};
use aidash_domain::transactions::{
	CoordinatorTransition, Manifest,
	authority::{Binding, Origin, Preflight, Status},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct Repository {
	pub(crate) runtime: Federation,
	/// The Node that called, when this serves an inbound request.
	pub(crate) admitted: Option<aidash_application::federation::inbound::Admitted>,
	/// `admitted`'s receiving Node, as text.
	pub(crate) receiver: Option<String>,
}

struct Control<'a> {
	authority: Scope<&'a mut Access>,
	runtime: Federation,
}

impl Repository {
	/// A preflight is sent as the source subject, from the coordinator Node.
	fn source_sender(input: &Preflight) -> Result<aidash_domain::federation::route::Sender> {
		Ok(aidash_domain::federation::route::Sender {
			tenant: aidash_domain::tenancy::TenantName::new(input.origin.tenant.clone())?,
			node: Some(aidash_domain::nodes::NodeAddress::parse(&input.coordinator)?.node),
			subject: Some(input.origin.subject.clone()),
		})
	}
}

#[async_trait]
impl AuthorityRepository for Repository {
	fn node_id(&self) -> &str {
		self.runtime.config.deployment.as_str()
	}
	fn receiver(&self) -> Option<&str> {
		self.receiver.as_deref()
	}
	async fn node_tenant(&self, node: &str) -> Result<Option<String>> {
		// A submission asks this under its source authority, so the lookup runs on
		// a task of its own, like the sends that follow it (ADR 0234).
		let (runtime, node) = (self.runtime.clone(), node.to_owned());
		crate::database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move { runtime.tenant_of_node_address(outside, &node).await })
		})
		.await
		.map_err(|_| crate::Error::Unavailable("Node lookup interrupted".into()))?
		.map_err(Into::into)
	}
	fn validate(&self, manifest: &Manifest) -> Result<()> {
		aidash_application::transactions::validate(manifest)
	}
	fn seed(&self, manifest: &Manifest) -> Result<String> {
		crate::apps::federation::transactions::services::seed(&self.runtime.config, manifest)
	}
	async fn origin(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<Option<Origin>> {
		persistence::binding::<dto::Origin>(outside, &self.runtime, "atomic_subjects", id)
			.await
			.map(|origin| origin.map(|origin| (&origin).into()))
			.map_err(Into::into)
	}
	async fn binding(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<Option<Binding>> {
		persistence::binding::<dto::Binding>(outside, &self.runtime, "atomic_preflights", id)
			.await
			.map(|binding| binding.map(|binding| (&binding).into()))
			.map_err(Into::into)
	}
	async fn with_source(
		&self,
		origin: &Origin,
		purpose: SourcePurpose,
		work: Box<dyn for<'s> FnOnce(&'s mut dyn ControlScope) -> BoxFuture<'s, Result<()>> + Send>,
	) -> Result<()> {
		let origin = dto::Origin::from(origin.clone());
		let runtime = self.runtime.clone();
		let target = match purpose {
			// A submission keeps this lease while a peer preflights in Control.
			SourcePurpose::Submission => self.runtime.clone(),
			SourcePurpose::Protocol => self.runtime.using_control_pool(),
		};
		persistence::with_access_scoped(&target, &origin, move |access| {
			Box::pin(async move {
				let mut control = Control {
					authority: Scope { access },
					runtime,
				};
				work(&mut control).await.map_err(crate::Error::from)
			})
		})
		.await
		.map_err(Into::into)
	}
	async fn with_mapped(
		&self,
		input: &Preflight,
		work: Box<dyn for<'s> FnOnce(&'s mut dyn ControlScope) -> BoxFuture<'s, Result<()>> + Send>,
	) -> Result<()> {
		let input = dto::Preflight::from(input.clone());
		let runtime = self.runtime.clone();
		persistence::with_mapped_scoped(
			&self.runtime,
			self.admitted.as_ref(),
			&input,
			move |access| {
				Box::pin(async move {
					let mut control = Control {
						authority: Scope { access },
						runtime,
					};
					work(&mut control).await.map_err(crate::Error::from)
				})
			},
		)
		.await
		.map_err(Into::into)
	}
	async fn remote_preflight(&self, node: &str, input: &Preflight) -> Result<()> {
		let _: Value = transport::remote(
			&self.runtime,
			Self::source_sender(input)?,
			node,
			"POST",
			"/transactions/preflight",
			Some(&dto::Preflight::from(input.clone())),
		)
		.await?;
		Ok(())
	}
	async fn remote_access(&self, node: &str, input: &Preflight) -> Result<()> {
		let _: Value = transport::remote(
			&self.runtime,
			Self::source_sender(input)?,
			node,
			"POST",
			"/transactions/access",
			Some(&dto::Preflight::from(input.clone())),
		)
		.await?;
		Ok(())
	}
	async fn remote_ticket(&self, node: &str, id: Uuid) -> Result<Preflight> {
		let admitted =
			self.admitted
				.as_ref()
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?;
		let input: dto::Preflight = transport::remote(
			&self.runtime,
			aidash_domain::federation::route::Sender {
				tenant: admitted.tenant.clone(),
				node: Some(admitted.receiver.node.clone()),
				subject: None,
			},
			node,
			"GET",
			&format!("/transactions/{id}/authority"),
			None::<&()>,
		)
		.await?;
		Ok((&input).into())
	}
	async fn fault(&self, id: Uuid, point: &str) -> Result<()> {
		fault::cut(id, point).await.map_err(Into::into)
	}
	fn wake(&self) {
		self.runtime.notify.notify_waiters();
	}
}

#[async_trait]
impl ControlScope for Control<'_> {
	fn authority(&mut self) -> &mut dyn TransactionAuthorityScope {
		&mut self.authority
	}
	fn audit(&mut self, enabled: bool) {
		self.authority.access.audit = enabled;
	}
	async fn gate(&mut self) -> Result<()> {
		gate::read_in(&mut self.authority.access.tx)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn status(&mut self, id: Uuid) -> Result<Status> {
		persistence::status_with(&mut **self.authority.access.tx, id)
			.await
			.map(Into::into)
			.map_err(Into::into)
	}
	async fn match_origin(&mut self, id: Uuid, origin: &Origin) -> Result<()> {
		persistence::match_origin_with(
			&mut **self.authority.access.tx,
			id,
			Some(&dto::Origin::from(origin.clone())),
		)
		.await
		.map_err(Into::into)
	}
	async fn bind(&mut self, id: Uuid, binding: &Binding) -> Result<()> {
		persistence::bind(
			&mut self.authority.access.tx,
			"atomic_preflights",
			id,
			&json!(dto::Binding::from(binding)),
		)
		.await
		.map_err(Into::into)
	}
	async fn trusted(&mut self, node: &str) -> Result<()> {
		persistence::trusted(&self.runtime, self.authority.access, node)
			.await
			.map_err(Into::into)
	}
	async fn insert_attempt(&mut self, id: Uuid, node: &str) -> Result<()> {
		persistence::insert_attempt(self.authority.access, id, node)
			.await
			.map_err(Into::into)
	}
	async fn pending_attempt(&mut self, id: Uuid, node: &str) -> Result<bool> {
		persistence::attempt(self.authority.access, id, node)
			.await
			.map(|attempt| attempt.is_some())
			.map_err(Into::into)
	}
	async fn hold(&mut self, id: Uuid) -> Result<()> {
		coordinator_records::hold_in(self.authority.access.tx.native_mut(), id)
			.await
			.map_err(Into::into)
	}
	fn submission(&mut self) -> Result<&mut dyn SubmissionScope> {
		Ok(self)
	}
}

#[async_trait]
impl SubmissionScope for Control<'_> {
	async fn submit(&mut self, manifest: &Manifest, seed: &str, origin: &Origin) -> Result<Status> {
		coordinator::submit_in(
			&self.runtime,
			manifest,
			Some(seed),
			Some(&dto::Origin::from(origin.clone())),
			self.authority.access.tx.native_mut(),
		)
		.await
		.map(Into::into)
		.map_err(Into::into)
	}
	async fn bind(&mut self, id: Uuid, binding: &Binding) -> Result<()> {
		persistence::bind_native(
			self.authority.access.tx.native_mut(),
			"atomic_preflights",
			id,
			&json!(dto::Binding::from(binding)),
		)
		.await
		.map_err(Into::into)
	}
	async fn transition(
		&mut self,
		id: Uuid,
		change: CoordinatorTransition,
		detail: &str,
	) -> Result<()> {
		coordinator_records::transition_in(
			self.authority.access.tx.native_mut(),
			id,
			change.into(),
			detail,
		)
		.await
		.map(|_| ())
		.map_err(Into::into)
	}
	async fn status(&mut self, id: Uuid) -> Result<Status> {
		coordinator_records::status_in(self.authority.access.tx.native_mut(), id)
			.await
			.map(Into::into)
			.map_err(Into::into)
	}
}
