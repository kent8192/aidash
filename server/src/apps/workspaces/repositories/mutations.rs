//! Native thread writes keep atomic storage operations in the existing Access transaction.
use crate::{apps::identity::services::access::Access, store::Store};
use aidash_application::{Result, ports::threads::mutations::ThreadMutations};
use aidash_domain::{
	NewTask, Task, Thread,
	deliverable::{Correction, ExternalAgentFindingsRequest},
	nodes::NodeName,
	policy::Resource,
};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;
pub(crate) struct NativeMutations<'a> {
	pub(crate) access: &'a mut Access,
	pub(crate) store: &'a Store,
	pub(crate) scratch_policy: Option<&'a crate::config::ScratchOperatorPolicy>,
	pub(crate) requested_scratch: Option<Uuid>,
	pub(crate) requested_completion_review: Option<bool>,
}
#[async_trait]
impl ThreadMutations for NativeMutations<'_> {
	fn identity(&self) -> (&str, &str) {
		(&self.access.identity.tenant, &self.access.identity.subject)
	}
	fn resource(&self, kind: &str, id: Uuid, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn require_thread(&mut self, id: Uuid, action: &str) -> Result<()> {
		self.access
			.require_thread(id, action)
			.await
			.map_err(Into::into)
	}
	async fn use_node(&mut self, requested: Option<&NodeName>) -> Result<NodeName> {
		let tenant = self.access.identity.tenant.clone();
		let node = match requested {
			Some(name) => {
				crate::apps::identity::repositories::nodes::get_live(
					&mut **self.access.tx,
					&tenant,
					name.as_str(),
				)
				.await?
			}
			None => {
				crate::apps::identity::repositories::nodes::default_of(
					&mut **self.access.tx,
					&tenant,
				)
				.await?
			}
		};
		let resource = self.access.resource(
			"node",
			node.name.as_str(),
			serde_json::json!({"label": node.label, "default": node.default}),
		);
		self.access.require(&resource, "node.use").await?;
		self.access.set_node(node.name.clone());
		Ok(node.name)
	}
	async fn insert_thread(&mut self, id: Uuid, node: &NodeName, title: &str) -> Result<Thread> {
		let policy = self.scratch_policy.ok_or_else(|| {
			aidash_application::Error::Invalid("Scratch policy required for Thread creation".into())
		})?;
		let mut services = super::scratch::NativeScratchServices { policy };
		let mut scratch = super::scratch::ScratchAdapter {
			access: self.access,
			services: &mut services,
			person_override: None,
		};
		let scratch_id = aidash_application::scratch::select_for_thread(
			&mut scratch,
			node,
			self.requested_scratch,
			chrono::Utc::now(),
		)
		.await?;
		let creator = self.access.identity.subject.clone();
		self.store
			.create_thread_in(
				&mut self.access.tx,
				crate::store::ThreadInsert {
					card_thread_id: None,
					id,
					tenant: &self.access.identity.tenant,
					node,
					title,
					scratch_space_id: scratch_id,
					created_by: &creator,
					completion_review: self.requested_completion_review,
				},
			)
			.await
			.map_err(Into::into)
	}
	async fn update_thread(
		&mut self,
		id: Uuid,
		revision: i64,
		title: &str,
		completion_review: Option<Option<bool>>,
	) -> Result<Thread> {
		self.store
			.update_thread_in(&mut self.access.tx, id, revision, title, completion_review)
			.await
			.map_err(Into::into)
	}
	async fn related_tasks(&mut self, thread: Uuid, input: &NewTask) -> Result<()> {
		self.access.related_tasks(thread, input).await?;
		let correction = Correction::from_requirements(&input.requirements)?;
		let extraction = ExternalAgentFindingsRequest::from_requirements(&input.requirements)?;
		if (correction.is_some() || extraction.is_some())
			&& (self.access.read_run.is_some()
				|| self.access.read_grant.is_some()
				|| !crate::apps::identity::repositories::approval_preferences::is_person(
					&self.access.snapshot.bundle,
					&self.access.identity.subject,
				)) {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		if let Some(correction) = correction {
			super::corrections::admit(self.access, thread, input, &correction).await?;
		}
		if let Some(extraction) = extraction {
			crate::apps::execution::services::external_agent_history::findings_source(
				self.access,
				thread,
				extraction,
			)
			.await?;
		}
		Ok(())
	}
	async fn insert_task(
		&mut self,
		thread: Uuid,
		input: &NewTask,
		created_by: &str,
		key: Option<&str>,
	) -> Result<Task> {
		if let Some(correction) = Correction::from_requirements(&input.requirements)? {
			let task = self
				.store
				.create_cited_task_in(&mut self.access.tx, thread, input, created_by, key)
				.await?;
			super::corrections::record_taint(self.access, self.store, &task, &correction).await?;
			return Ok(task);
		}
		if ExternalAgentFindingsRequest::from_requirements(&input.requirements)?.is_some() {
			return self
				.store
				.create_cited_task_in(&mut self.access.tx, thread, input, created_by, key)
				.await
				.map_err(Into::into);
		}
		self.store
			.create_task_in(&mut self.access.tx, thread, input, created_by, key)
			.await
			.map_err(Into::into)
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.access.task_resource(task).await.map_err(Into::into)
	}
	/// Only a Duty writes through here: the first message of the Card Thread
	/// it has just created, before that Thread has a Run. People post through
	/// the composer path, which also delivers to a running Root Run (#1406).
	async fn insert_message(
		&mut self,
		thread: Uuid,
		sender: &str,
		content: &str,
		key: &str,
	) -> Result<()> {
		super::scratch::require_thread_space(&mut **self.access.tx, thread).await?;
		self.store
			.message_in(&mut self.access.tx, thread, sender, content, Some(key))
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn record_owner(&mut self, id: Uuid) -> Result<()> {
		self.store
			.record_thread_tenant_in(
				&mut self.access.tx,
				id,
				&self.access.identity.tenant,
				&self.access.identity.subject,
			)
			.await
			.map_err(Into::into)
	}
}
