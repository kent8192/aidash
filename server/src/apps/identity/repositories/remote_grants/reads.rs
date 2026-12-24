//! Reader statements and producer restoration retain the same native authority transaction.
use crate::{
	Error as NativeError, Result as NativeResult,
	authorization::{
		access::{Access, read_lookups::Passes},
		identity::SubjectIdentity,
	},
};
use aidash_application::{
	Result,
	authorization::{Snapshot, visits::ReadVisit},
	ports::authorization::source::{
		SourceAuthorityScope, SourcePeerScope,
		reads::{ProducerScope, SourceReadScope},
	},
};
use aidash_domain::{
	Task,
	federation::{
		dependencies::Reference,
		execution::home::{Grant, HomeBinding},
	},
	policy::{PolicyBundle, Resource},
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, ColumnRef::Asterisk, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;
pub(crate) struct Scope<'a> {
	pub(crate) access: &'a mut Access,
	pub(crate) owned_frontier: bool,
}
impl Drop for Scope<'_> {
	fn drop(&mut self) {
		if self.owned_frontier {
			self.access.dependency_frontier = None;
		}
	}
}
struct Viewer {
	snapshot: Snapshot,
	identity: SubjectIdentity,
	subjects: Vec<String>,
	context: Value,
	cached_runs: BTreeMap<(Uuid, Uuid), bool>,
	cached_humans: BTreeMap<Uuid, bool>,
	read_verdicts: aidash_application::authorization::visits::ReadVerdicts,
	/// The reader's row outcome before entering the producer's authority.
	row_silence: Option<String>,
	/// The walk's record of what it has visited and passed. It is the viewer's: a
	/// Run it has visited has not been visited under the grant's chain.
	read_passes: Passes,
}
pub(crate) struct Producer<'a> {
	pub(crate) access: &'a mut Access,
	viewer: Option<Viewer>,
}
impl Drop for Producer<'_> {
	fn drop(&mut self) {
		self.restore_viewer();
	}
}
impl<'a> Producer<'a> {
	fn restore_viewer(&mut self) {
		if let Some(viewer) = self.viewer.take() {
			self.access.snapshot = viewer.snapshot;
			self.access.identity = viewer.identity;
			self.access.subjects = viewer.subjects;
			self.access.context = viewer.context;
			self.access.cached_runs = viewer.cached_runs;
			self.access.cached_humans = viewer.cached_humans;
			self.access.read_verdicts = viewer.read_verdicts;
			self.access.row_silence = viewer.row_silence;
			self.access.read_lookups.restore_passes(viewer.read_passes);
		}
	}

	/// Read as the grant's root, under its chain, until the producer drops. What the
	/// viewer's walk has visited and passed belongs to the viewer's chain, so the
	/// producer starts with none of it, as it starts with none of the viewer's verdicts.
	pub(crate) async fn lend(access: &'a mut Access, grant: &Grant) -> Result<Self> {
		let original = SubjectIdentity {
			http_session: None,
			credential_id: grant.credential_id,
			tenant: grant.tenant.clone(),
			subject: grant.root_subject.clone(),
		};
		let snapshot = original.lock_with_mode(&mut access.tx, false).await?;
		let mut viewer = Viewer {
			snapshot: std::mem::replace(&mut access.snapshot, snapshot),
			identity: std::mem::replace(&mut access.identity, original),
			subjects: std::mem::replace(&mut access.subjects, grant.subject_chain.clone()),
			context: access.context.clone(),
			cached_runs: std::mem::take(&mut access.cached_runs),
			cached_humans: std::mem::take(&mut access.cached_humans),
			read_verdicts: std::mem::take(&mut access.read_verdicts),
			read_passes: Passes::default(),
			row_silence: access.row_silence.take(),
		};
		let authority = access.authority_context();
		viewer.read_passes = access.read_lookups.lend_passes(authority);
		Ok(Self {
			access,
			viewer: Some(viewer),
		})
	}
	/// The chain or the context changed: what passed under the old one has not
	/// passed under the new one.
	fn rebind_passes(&mut self) {
		let authority = self.access.authority_context();
		self.access.read_lookups.rebind(authority);
	}
}
#[async_trait]
impl SourceAuthorityScope for Producer<'_> {
	fn source_subjects(&self) -> &[String] {
		&self.access.subjects
	}
	fn source_replace_subjects(&mut self, subjects: Vec<String>) {
		self.access.subjects = subjects;
		self.rebind_passes();
	}
	fn source_bundle(&self) -> &PolicyBundle {
		&self.access.snapshot.bundle
	}
	fn source_context(&mut self, attributes: Value) {
		self.access.context = attributes;
		self.rebind_passes();
	}
	fn source_resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	async fn generation_home(
		&mut self,
		task: &Task,
		node: &str,
		generation: Option<&Value>,
	) -> Result<()> {
		crate::generation::foreign::check_home(self.access, task, node, generation)
			.await
			.map_err(Into::into)
	}
	async fn source_thread(&mut self, id: Uuid) -> Result<Resource> {
		self.access.thread(id).await.map_err(Into::into)
	}
	async fn source_task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.access.task_resource(task).await.map_err(Into::into)
	}
	async fn source_require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
}
#[async_trait]
impl ProducerScope for Producer<'_> {
	async fn finish(mut self: Box<Self>, result: Result<()>) -> Result<()> {
		let silence = self.access.take_row_silence();
		self.restore_viewer();
		// The access already remembers the peer. Attribute the row only after
		// the viewer's own discovery decision, preserving the first silence.
		if result.is_err()
			&& self.access.row_silence.is_none()
			&& let Some(node) = silence
		{
			let resource = self
				.access
				.resource("node", &node, json!({"remote_node":node}));
			if self.access.decide(&resource, "federation.discover").await? {
				self.access.set_row_silence(Some(node));
			}
		}
		result
	}

	async fn producer_semantic_sources(&mut self, id: Uuid) -> Result<()> {
		self.access
			.remote_semantic_sources(id)
			.await
			.map_err(Into::into)
	}
}
#[async_trait]
impl SourcePeerScope for Scope<'_> {
	async fn route(
		&mut self,
		node: &str,
	) -> Result<Option<aidash_domain::federation::route::Route>> {
		self.access.route_to(node).await.map_err(Into::into)
	}
}
#[async_trait]
impl SourceReadScope for Scope<'_> {
	fn output_visit(&self, id: Uuid) -> Option<ReadVisit> {
		self.access.authority_read_visit("grant", id)
	}
	fn protocol_version(&self) -> &str {
		crate::config::PROTOCOL_VERSION
	}
	async fn read_binding(&mut self, id: Uuid) -> Result<Option<HomeBinding>> {
		crate::apps::identity::repositories::home_execution::binding(self.access, id)
			.await
			.map(|r| r.map(Into::into))
			.map_err(Into::into)
	}
	async fn read_task(&mut self, id: Uuid) -> Result<Task> {
		self.access.task_read(id).await.map_err(Into::into)
	}
	async fn grant_reads(&mut self, id: Uuid) -> Result<bool> {
		self.access
			.grant_reads_visible(id)
			.await
			.map_err(Into::into)
	}
	async fn producer<'a>(&'a mut self, grant: &Grant) -> Result<Box<dyn ProducerScope + 'a>> {
		Ok(Box::new(Producer::lend(&mut *self.access, grant).await?))
	}
	fn record_admission(&mut self, node: &str, grant: Uuid, admission: Uuid) -> Result<()> {
		let home_node = self.access.node_reference().to_owned();
		self.access
			.dependency_frontier
			.as_mut()
			.ok_or_else(|| {
				NativeError::Internal("the producer access has no dependency frontier".into())
			})?
			.push(Reference::Admission {
				node_id: node.into(),
				home_node,
				grant_id: grant,
				admission_id: admission,
			});
		Ok(())
	}
	fn collecting_dependencies(&self) -> bool {
		self.access.dependency_frontier.is_some()
	}
	fn start_dependencies(&mut self) {
		self.access.dependency_frontier = Some(vec![]);
		self.owned_frontier = true;
	}
	fn take_dependencies(&mut self) -> Vec<Reference> {
		self.owned_frontier = false;
		self.access.dependency_frontier.take().unwrap_or_default()
	}
	async fn verify_dependencies(&mut self, pending: Vec<Reference>) -> Result<bool> {
		self.access
			.verify_dependencies(pending)
			.await
			.map_err(Into::into)
	}
	async fn reader_grant(&mut self, execution_node: &str, id: Uuid) -> Result<Option<Grant>> {
		let result: NativeResult<Option<super::Grant>> = async {
			use reinhardt::query::ExprTrait;
			let access = &mut *self.access;
			// A walk over reads may hold later locks already (ADR 0256).
			let keys = vec![crate::database::lock_order::LockKey::Uuid(id)];
			let behavior = crate::database::lock_order::late_in(
				&mut **access.tx,
				crate::database::lock_order::LockResource::AuthorizationRemoteGrants,
				&keys,
			)
			.await?;
			crate::database::lock_order::queries::query_optional_as(
				&mut **access.tx,
				crate::database::lock_order::LockResource::AuthorizationRemoteGrants,
				keys,
				crate::database::lock_order::LockMode::Share,
				behavior,
				Query::select()
					.column(Asterisk)
					.from(Alias::new("authorization_remote_grants"))
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.and_where(Expr::col("node_id").eq(Expr::value(execution_node)))
					.and_where(Expr::col("tenant").eq(Expr::value(&access.identity.tenant)))
					.and_where(super::live_condition("authorization_remote_grants"))
					.to_owned(),
			)
			.await
		}
		.await;
		result.map(|r| r.map(Into::into)).map_err(Into::into)
	}
	async fn output_record(&mut self, id: Uuid) -> Result<Option<(String, Value)>> {
		let result: NativeResult<Option<(String, Value)>> = async {
			Ok({
				let query_bind_1 = id;
				crate::database::native::query_as(
					&Query::select()
						.columns(["node_id", "semantic"].map(Alias::new))
						.from(Alias::new("authorization_remote_grants"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(id=?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(PostgresQueryBuilder),
				)
				.columns(&["node_id", "semantic"])
				.fetch_optional(&mut **self.access.tx)
				.await?
			})
		}
		.await;
		result.map_err(Into::into)
	}
}
