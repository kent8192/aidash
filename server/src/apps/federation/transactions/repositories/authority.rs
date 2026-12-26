//! Native authority adapter retains the borrowed Access and its SHARE locks.
use crate::authorization::access::Access;
use aidash_application::{Result, ports::transactions::TransactionAuthorityScope};
use aidash_domain::{
	RunMetadata, Task, identity::execution::ExecutionPrincipal, policy::Resource,
	transactions::authority::SourceAdmission,
};
use async_trait::async_trait;
use reinhardt::query::{Alias, Expr, Query, SimpleExpr};
use serde_json::Value;
use uuid::Uuid;
pub(crate) struct Scope<A> {
	pub(crate) access: A,
}
#[async_trait]
impl<A> TransactionAuthorityScope for Scope<A>
where
	A: std::ops::DerefMut<Target = Access> + Send,
{
	fn identity(&self) -> ExecutionPrincipal {
		ExecutionPrincipal {
			tenant: self.access.identity.tenant.clone(),
			subject: self.access.identity.subject.clone(),
			credential_id: self.access.identity.credential_id,
		}
	}
	fn source_node(&self) -> Option<&str> {
		self.access.context["source_node"].as_str()
	}
	fn subjects(&self) -> &[String] {
		&self.access.subjects
	}
	fn set_subjects(&mut self, subjects: Vec<String>) {
		self.access.subjects = subjects;
	}
	fn resource(&self, kind: &str, id: Uuid, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	fn qualified_resource(&self, kind: &str, node: &str, id: Uuid) -> Resource {
		self.access.resource(
			kind,
			format!("{node}:{id}"),
			serde_json::json!({"node_id":node}),
		)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn hold_targets(
		&mut self,
		node: &str,
		targets: &[aidash_domain::transactions::authority::Target],
		write: bool,
	) -> Result<()> {
		let targets: Vec<_> = targets
			.iter()
			.map(|target| (target.kind.as_str(), target.id))
			.collect();
		let hold = if write {
			super::mutation::TargetHold::Authorize
		} else {
			super::mutation::TargetHold::Read
		};
		super::mutation::hold_targets(&mut **self.access.tx, node, &targets, hold).await
	}
	async fn inherit_task(&mut self, task: Uuid) -> Result<()> {
		crate::authorization::execution::inherit_task_origin(&mut self.access, task)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn inherit_local_run(&mut self, run: &RunMetadata) -> Result<()> {
		aidash_application::authorization::execution::inherit_run(
			&mut crate::bootstrap::execution_grant_scope(&mut self.access),
			run,
		)
		.await
	}
	async fn source_admission(
		&mut self,
		run: &RunMetadata,
		coordinator: &str,
	) -> Result<Option<SourceAdmission>> {
		let record: Option<(String, Uuid, Vec<String>, Value)> = {
			let query_bind_1 = run.id;
			let query_bind_2 = coordinator;
			let query_bind_3 = run.task_id;
			// Another target of the transaction may have been checked before.
			let keys = vec![crate::database::lock_order::LockKey::Uuid(query_bind_1)];
			let behavior = crate::database::lock_order::late_in(
				&mut **self.access.tx,
				crate::database::lock_order::LockResource::AuthorizationRemoteAdmissions,
				&keys,
			)
			.await?;
			crate::database::lock_order::queries::query_optional_columns(
				&mut **self.access.tx,
				crate::database::lock_order::LockResource::AuthorizationRemoteAdmissions,
				keys,
				crate::database::lock_order::LockMode::Share,
				behavior,
				Query::select()
					.columns([
						Alias::new("tenant"),
						Alias::new("credential_id"),
						Alias::new("subject_chain"),
						Alias::new("description"),
					])
					.from(Alias::new("authorization_remote_admissions"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=? AND source_node=? AND task_id=?)".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
							Expr::value(query_bind_3.to_owned()).into(),
						],
					))
					.to_owned(),
				&["tenant", "credential_id", "subject_chain", "description"],
			)
			.await?
		};

		let Some((tenant, credential_id, subject_chain, description)) = record else {
			return Ok(None);
		};
		let description: crate::authorization::remote::Description =
			serde_json::from_value(description)?;
		Ok(Some(SourceAdmission {
			tenant,
			credential_id,
			subject_chain,
			source_tenant: description.source_tenant,
			source_subject: description.source_subject,
			thread_id: description.task.thread_id,
			agent_id: description.inspection.agent.id,
			agent_version: description.inspection.agent.version,
		}))
	}
	async fn run(&mut self, id: Uuid) -> Result<RunMetadata> {
		persistence::run(&mut self.access, id)
			.await
			.map(|run| run.metadata())
			.map_err(Into::into)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.access.thread(id).await.map_err(Into::into)
	}
	async fn task(&mut self, id: Uuid) -> Result<Task> {
		self.access.task_read(id).await.map_err(Into::into)
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.access.task_resource(task).await.map_err(Into::into)
	}
}

pub(in crate::apps::federation::transactions) mod persistence;

pub(crate) mod control;
