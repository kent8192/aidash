//! Journal selection and enabled peer locks borrow the original reader transaction.
use super::{NativeReads, Reads};
use crate::{Result as NativeResult, apps::identity::services::access::Access};
use aidash_application::{
	Result,
	ports::federation::registry_reads::{
		RegistryJournalRow, RegistryReadScope, RegistryVerificationScope, RemoteReads,
	},
};
use aidash_domain::{
	federation::dependencies::Reference as Dependency,
	policy::Resource,
	registry::{EntityRef, Entry},
};
use async_trait::async_trait;
use reinhardt::query::{Expr, ExprTrait as _, QueryStatementBuilder as _, SimpleExpr};
use serde_json::Value;
use uuid::Uuid;
#[async_trait]
impl RegistryReadScope for Reads<'_> {
	fn identity(&self) -> (&str, &str) {
		(&self.access.identity.tenant, &self.access.identity.subject)
	}
	fn cached(&self, run: Uuid) -> Option<RemoteReads> {
		self.access
			.dependency_frontier
			.is_none()
			.then(|| self.access.cached_remote_read(run))
			.flatten()
	}
	fn remember(&mut self, run: Uuid, reads: RemoteReads) {
		if self.access.dependency_frontier.is_none() {
			self.access.remember_remote_read(run, reads);
		}
	}
	fn frontier(&mut self) -> Option<&mut Vec<Dependency>> {
		self.access.dependency_frontier.as_mut()
	}
	fn unavailable(&self, node: &str) -> bool {
		self.access.peer_unavailable(node)
	}
	fn mark_unavailable(&mut self, node: &str) {
		self.access.mark_peer_unavailable(node);
	}
	fn skipped(&mut self, node: &str) {
		self.access.skip_peer(node);
	}
	fn answered(&mut self, node: &str) {
		self.access.peer_answered(node);
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	fn catalog_resource(&self, entry: &Entry) -> Resource {
		crate::authorization::catalog::resource(self.access, entry)
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.access
			.decide(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn dependencies(&mut self, run: Uuid) -> Result<Vec<RegistryJournalRow>> {
		if let Some(rows) = self.access.state_remote_reads(run) {
			return Ok(rows);
		}
		let result: NativeResult<Vec<RegistryJournalRow>> = async {
			let rows: Vec<RegistryJournalRow> = {
				let query_bind_1 = run;
				crate::database::native::query_as(
					&reinhardt::query::Query::select()
						.expr(reinhardt::query::SimpleExpr::from(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new("node_id")),
						))
						.expr(reinhardt::query::SimpleExpr::from(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new("entry_id")),
						))
						.expr(reinhardt::query::SimpleExpr::from(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new(
								"entry_version",
							)),
						))
						.expr(reinhardt::query::SimpleExpr::from(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new("digest")),
						))
						.expr(reinhardt::query::SimpleExpr::from(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new("metadata")),
						))
						.expr(reinhardt::query::SimpleExpr::from(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new(
								"same_tenant",
							)),
						))
						.from(reinhardt::query::Alias::new(
							"authorization_run_remote_reads",
						))
						.and_where(SimpleExpr::CustomWithExpr(
							"(run_id = ?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.and_where(
							Expr::col("run_only")
								.eq(false)
								.or(Expr::value(self.access.checks_own_discovery(run))),
						)
						.order_by_expr(
							reinhardt::query::SimpleExpr::from(reinhardt::query::Expr::col(
								reinhardt::query::Alias::new("node_id"),
							)),
							reinhardt::query::Order::Asc,
						)
						.order_by_expr(
							reinhardt::query::SimpleExpr::from(reinhardt::query::Expr::col(
								reinhardt::query::Alias::new("entry_id"),
							)),
							reinhardt::query::Order::Asc,
						)
						.order_by_expr(
							reinhardt::query::SimpleExpr::from(reinhardt::query::Expr::col(
								reinhardt::query::Alias::new("entry_version"),
							)),
							reinhardt::query::Order::Asc,
						)
						.order_by_expr(
							reinhardt::query::SimpleExpr::from(reinhardt::query::Expr::col(
								reinhardt::query::Alias::new("digest"),
							)),
							reinhardt::query::Order::Asc,
						)
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.columns(&[
					"node_id",
					"entry_id",
					"entry_version",
					"digest",
					"metadata",
					"same_tenant",
				])
				.fetch_all(&mut **self.access.tx)
				.await?
			};
			Ok(rows)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn route(
		&mut self,
		node: &str,
	) -> Result<Option<aidash_domain::federation::route::Route>> {
		self.access.route_to(node).await.map_err(Into::into)
	}
}

#[async_trait]
impl RegistryReadScope for NativeReads<'_> {
	fn identity(&self) -> (&str, &str) {
		self.access.remote_identity()
	}
	fn cached(&self, run: Uuid) -> Option<RemoteReads> {
		self.access.cached_remote_read(run)
	}
	fn remember(&mut self, run: Uuid, reads: RemoteReads) {
		self.access.remember_remote_read(run, reads);
	}
	fn frontier(&mut self) -> Option<&mut Vec<Dependency>> {
		None
	}
	fn unavailable(&self, node: &str) -> bool {
		self.access.peer_unavailable(node)
	}
	fn mark_unavailable(&mut self, node: &str) {
		self.access.mark_peer_unavailable(node);
	}
	fn skipped(&mut self, node: &str) {
		self.access.skip_peer(node);
	}
	fn answered(&mut self, node: &str) {
		self.access.peer_answered(node);
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	fn catalog_resource(&self, entry: &Entry) -> Resource {
		self.access.resource(
			&entry.kind,
			&entry.id,
			aidash_application::authorization::catalog::attributes(entry),
		)
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.access
			.decide(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn dependencies(&mut self, run: Uuid) -> Result<Vec<RegistryJournalRow>> {
		let include_run_only = self.access.checks_own_discovery(run);
		crate::apps::identity::models::AuthorizationRunRemoteRead::for_run(
			self.access.tx.as_mut(),
			run,
			include_run_only,
		)
		.await
		.map_err(Into::into)
	}
	async fn route(
		&mut self,
		node: &str,
	) -> Result<Option<aidash_domain::federation::route::Route>> {
		self.access.route_to(node).await.map_err(Into::into)
	}
}
pub(crate) struct VerificationScope<'a> {
	pub access: &'a mut Access,
	pub node: &'a aidash_domain::nodes::NodeName,
}
#[async_trait]
impl RegistryVerificationScope for VerificationScope<'_> {
	async fn node_resource(&mut self) -> Result<Resource> {
		self.access
			.node_resource(self.node)
			.await
			.map_err(Into::into)
	}
	fn catalog_resource(&self, entry: &Entry) -> Resource {
		crate::authorization::catalog::resource(self.access, entry)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.access
			.decide(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn entry(&mut self, reference: &EntityRef) -> Result<Entry> {
		crate::authorization::catalog::readable(self.access, reference)
			.await
			.map_err(Into::into)
	}
}
