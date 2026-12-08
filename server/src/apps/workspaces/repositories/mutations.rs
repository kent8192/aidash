//! Native thread writes keep atomic storage operations in the existing Access transaction.
use crate::{apps::identity::services::access::Access, store::Store};
use aidash_application::{Result, ports::threads::mutations::ThreadMutations};
use aidash_domain::{NewTask, Task, Thread, nodes::NodeName, policy::Resource};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;
pub(crate) struct NativeMutations<'a> {
	pub(crate) access: &'a mut Access,
	pub(crate) store: &'a Store,
	pub(crate) federation: Option<&'a crate::federation::Federation>,
	pub(crate) scratch_policy: Option<&'a crate::config::ScratchOperatorPolicy>,
	pub(crate) requested_scratch: Option<Uuid>,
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
				},
			)
			.await
			.map_err(Into::into)
	}
	async fn update_title(&mut self, id: Uuid, revision: i64, title: &str) -> Result<Thread> {
		self.store
			.update_title_in(&mut self.access.tx, id, revision, title)
			.await
			.map_err(Into::into)
	}
	async fn related_tasks(&mut self, thread: Uuid, input: &NewTask) -> Result<()> {
		self.access
			.related_tasks(thread, input)
			.await
			.map_err(Into::into)
	}
	async fn insert_task(
		&mut self,
		thread: Uuid,
		input: &NewTask,
		created_by: &str,
		key: Option<&str>,
	) -> Result<Task> {
		self.store
			.create_task_in(&mut self.access.tx, thread, input, created_by, key)
			.await
			.map_err(Into::into)
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.access.task_resource(task).await.map_err(Into::into)
	}
	async fn insert_message(
		&mut self,
		thread: Uuid,
		sender: &str,
		content: &str,
		key: &str,
	) -> Result<()> {
		if let Some(f) = self.federation
			&& let Some(root) =
				crate::authorization::execution::conductor::teams::link_root(self.access, thread)
					.await?
		{
			super::conducted::require_open(&mut self.access.tx, thread).await?;
			super::scratch::require_thread_space(&mut **self.access.tx, thread).await?;
			let (message, inserted) = self
				.store
				.message_in_with_attachments(
					&mut self.access.tx,
					thread,
					sender,
					content,
					Some(key),
				)
				.await?;
			if inserted {
				crate::authorization::execution::conductor::teams::requester_note(
					self.access,
					f,
					root,
					&message,
				)
				.await?;
			}
			return Ok(());
		}
		if super::conducted::closed(&mut self.access.tx, thread).await? {
			aidash_domain::nonempty(content, "message")?;
			super::conducted::request_reopen(
				self.store,
				&mut self.access.tx,
				thread,
				sender,
				content,
				key,
			)
			.await?;
			return Ok(());
		}
		super::scratch::require_thread_space(&mut **self.access.tx, thread).await?;
		aidash_domain::nonempty(content, "message")?;
		let (message, inserted) = self
			.store
			.message_in_with_attachments(&mut self.access.tx, thread, sender, content, Some(key))
			.await?;
		if inserted && let Some(f) = self.federation {
			crate::apps::workspaces::posting::deliver_to_running_root(
				f,
				self.access,
				thread,
				&message,
			)
			.await?;
		}
		Ok(())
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
