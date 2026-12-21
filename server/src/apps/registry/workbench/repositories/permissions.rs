//! Native permission inspection retains current identity, effective metadata and shared catalog/thread locks.
use crate::apps::identity::models::{AuthorizationCatalog, AuthorizationThread};
use crate::{
	authorization::{Authorization, identity::Actor},
	federation::Federation,
};
use aidash_application::{
	Result,
	ports::registry::workbench::permissions::{PermissionRepository, PermissionScope},
};
use aidash_domain::{
	identity::Principal,
	policy::{Decision, Evaluation},
	registry::{EntityRef, Entry},
};
use async_trait::async_trait;
use reinhardt::db::backends::TransactionExecutor;
use uuid::Uuid;
pub(crate) struct Repository<'a> {
	pub(crate) runtime: &'a Federation,
	pub(crate) actor: Actor,
}
struct Scope {
	policy: Option<aidash_application::ports::authorization::dashboard::AccountPolicy>,
	node: String,
	tx: Box<dyn TransactionExecutor>,
	actor: Actor,
}
#[async_trait]
impl PermissionRepository for Repository<'_> {
	fn principal(&self) -> Principal {
		super::authority::principal(&self.actor)
	}
	fn node_id(&self) -> &str {
		self.runtime.config.deployment.as_str()
	}
	async fn begin(&self) -> Result<Box<dyn PermissionScope + '_>> {
		Ok(Box::new(Scope {
			policy: self.runtime.config.dashboard_policy(),
			node: self.runtime.config.deployment.to_string(),
			tx: Box::new(
				self.runtime
					.store
					.pool
					.begin(&self.actor.tenancy()?)
					.await?,
			),
			actor: self.actor.clone(),
		}))
	}
}
#[async_trait]
impl PermissionScope for Scope {
	async fn bindings(
		&mut self,
		entry: &aidash_domain::registry::Entry,
	) -> aidash_application::Result<aidash_domain::registry::bindings::BindingSnapshot> {
		let node = self.node.clone();
		aidash_application::registry::bindings::resolve(
			&mut aidash_application::registry::bindings::catalog::LookupCatalog {
				definitions: &mut super::authority::Scope {
					tx: &mut *self.tx,
					actor: &self.actor,
					policy: self.policy.clone(),
				},
				node: &node,
			},
			&crate::bootstrap::registry_validation(),
			aidash_domain::registry::bindings::QualifiedRef {
				registry_deployment: node.clone(),
				id: entry.id.clone(),
				version: entry.version.clone(),
			},
			entry,
			false,
		)
		.await
	}
	async fn require_inspection(&mut self, entry: &EntityRef) -> Result<()> {
		aidash_application::registry::workbench::inspection::require(
			&mut crate::bootstrap::draft_authority_scope(
				self.tx.as_mut(),
				&self.actor,
				self.policy.clone(),
			),
			entry,
		)
		.await
	}
	async fn effective(&mut self, entry: &EntityRef) -> Result<Entry> {
		crate::apps::registry::services::admission::definition(
			self.tx.as_mut(),
			&entry.id,
			&entry.version,
		)
		.await
		.map_err(Into::into)
	}
	async fn catalog_enabled(&mut self, tenant: &str, entry: &EntityRef) -> Result<Option<bool>> {
		if let Some(expected) =
			crate::bootstrap::system_declaration(&self.node, &entry.id, &entry.version)?
			&& crate::apps::identity::repositories::execution_settings::tool_disabled(
				self.tx.as_mut(),
				tenant,
				&expected,
			)
			.await?
		{
			return Ok(Some(false));
		}
		if aidash_application::registry::system::builtin_reference(entry) {
			crate::apps::registry::repositories::bindings::system_definition(
				&mut *self.tx,
				&self.node,
				entry,
			)
			.await?;
			return Ok(Some(true));
		}
		// Workbench permissions are the Tenant's; they read the default Node's approvals.
		let node = crate::apps::identity::repositories::nodes::default_of(self.tx.as_mut(), tenant)
			.await?
			.name;
		AuthorizationCatalog::enabled_in(self.tx.as_mut(), tenant, node.as_str(), entry, true)
			.await
			.map_err(Into::into)
	}
	async fn evaluate(&mut self, tenant: &str, input: &Evaluation) -> Result<Decision> {
		Authorization::evaluate_native(self.tx.as_mut(), tenant, input)
			.await
			.map_err(Into::into)
	}
	async fn thread_owner(
		&mut self,
		thread: Uuid,
		tenant: &str,
	) -> Result<Option<aidash_application::ports::authorization::threads::ThreadOwner>> {
		use reinhardt::query::{
			Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};
		let subject = match &self.actor {
			Actor::Subject(identity) => Some(identity.subject.as_str()),
			Actor::DeploymentAdministrator => None,
		};
		let Some(owner) =
			AuthorizationThread::owner_in(self.tx.as_mut(), thread, tenant, true, subject).await?
		else {
			return Ok(None);
		};
		if owner.conducted {
			let Some(subject) = subject else {
				return Ok(None);
			};
			if subject != owner.owner {
				let sql = Query::select()
					.column(Alias::new("node"))
					.from(Alias::new("threads"))
					.and_where(Expr::col("id").eq(Expr::value(thread)))
					.to_string(PostgresQueryBuilder);
				let name: String = crate::database::native::query_scalar(&sql)
					.scalar_one(self.tx.as_mut())
					.await?;
				let node = crate::apps::identity::repositories::nodes::get_live(
					self.tx.as_mut(),
					tenant,
					&name,
				)
				.await?;
				let check = Evaluation {
					subject: subject.into(),
					action: "node.use".into(),
					resource: aidash_domain::policy::Resource {
						tenant: tenant.into(),
						kind: "node".into(),
						id: name,
						attributes: crate::apps::identity::repositories::nodes::policy_attributes(
							&node.label,
							node.default,
						),
					},
					environment: serde_json::json!({"node_id":self.node,"transport":"api"}),
				};
				if !Authorization::evaluate_native(self.tx.as_mut(), tenant, &check)
					.await?
					.allowed
				{
					return Ok(None);
				}
			}
		}
		Ok(Some(owner))
	}
	async fn commit(self: Box<Self>) -> Result<()> {
		self.tx
			.commit()
			.await
			.map_err(crate::Error::from)
			.map_err(Into::into)
	}
}
