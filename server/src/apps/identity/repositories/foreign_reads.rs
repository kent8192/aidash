//! Shared row locks and source-authority restoration stay in the native adapter.
use crate::{
	authorization::{access::Access, catalog, identity::SubjectIdentity},
	database::{gateway_locks, native, text_array},
};
use aidash_application::{
	Result,
	authorization::Snapshot,
	ports::federation::foreign_reads::{
		AdmissionEvidence, ForeignRunReadScope, ForeignSourceAuthority,
	},
};
use aidash_domain::{
	RunMetadata,
	federation::execution::Description,
	policy::Resource,
	registry::{EntityRef, Entry},
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockType, PostgresQueryBuilder, Query, SelectStatement,
};
use serde_json::Value;
use uuid::Uuid;

pub(crate) struct NativeForeignReads<'a>(pub(crate) &'a mut Access);

impl NativeForeignReads<'_> {
	async fn locked_admission(&mut self, run: &RunMetadata) -> crate::Result<SelectStatement> {
		let query = Query::select()
			.from(Alias::new("authorization_remote_admissions"))
			.and_where(Expr::col("id").eq(Expr::value(run.id)))
			.and_where(Expr::col("tenant").eq(self.0.identity.tenant.as_str()))
			.and_where(Expr::col("source_node").eq(run.home_node.as_str()))
			.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
			.to_owned();
		gateway_locks::select(
			&mut self.0.tx,
			query,
			LockType::Share,
			"public.aidash_lock_remote_admission(?, ?, ?)",
			vec![
				Expr::value(run.id).into(),
				Expr::value(run.home_node.as_str()).into(),
				Expr::value(run.task_id).into(),
			],
		)
		.await
	}
}

#[async_trait]
impl ForeignRunReadScope for NativeForeignReads<'_> {
	fn node(&self) -> &str {
		&self.0.node_id
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.0.resource(kind, id, attributes)
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.0.decide(resource, action).await.map_err(Into::into)
	}
	async fn admission(&mut self, run: &RunMetadata) -> Result<Option<AdmissionEvidence>> {
		let mut query = self.locked_admission(run).await?;
		query.columns(["credential_id", "subject_chain", "description"].map(Alias::new));
		let record: Option<(Uuid, Vec<String>, Value)> =
			native::query_as(&query.to_string(PostgresQueryBuilder))
				.columns(&["credential_id", "subject_chain", "description"])
				.fetch_optional(&mut **self.0.tx)
				.await?;

		record
			.map(|(credential_id, subjects, value)| {
				Ok(AdmissionEvidence {
					credential_id,
					subjects,
					description: serde_json::from_value(value)?,
				})
			})
			.transpose()
	}
	async fn mapped_credential(
		&mut self,
		run: &RunMetadata,
		d: &Description,
	) -> Result<Option<Uuid>> {
		// Nodes of the same Tenant use subject authority without a Peer Mapping.
		// Recheck the source Node and bind the authority to this exact admission.
		if let Ok(source) = aidash_domain::nodes::NodeAddress::parse(&run.home_node)
			&& source.deployment.as_str() == self.0.node_id
		{
			let same_tenant: bool = crate::database::native::query_scalar(
				&Query::select()
					.expr(
						crate::apps::identity::repositories::nodes::live_node_condition(
							Expr::value(self.0.identity.tenant.clone()).into(),
							Expr::value(source.node.to_string()).into(),
						),
					)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **self.0.tx)
			.await?;
			if same_tenant {
				let mut query = self.locked_admission(run).await?;
				query.columns(["credential_id", "subject_chain"].map(Alias::new));
				let admission: Option<(Uuid, Vec<String>)> =
					native::query_as(&query.to_string(PostgresQueryBuilder))
						.columns(&["credential_id", "subject_chain"])
						.fetch_optional(&mut **self.0.tx)
						.await?;
				return Ok(admission.and_then(|(credential, subjects)| {
					(subjects.first() == Some(&d.source_subject)).then_some(credential)
				}));
			}
		}
		let node = run.node.as_str();
		let source = run.home_node.as_str();
		let subject = d.source_subject.as_str();
		let query = Query::select()
			.column(Alias::new("credential_id"))
			.from(Alias::new("authorization_peer_mappings"))
			.and_where(Expr::col("tenant").eq(self.0.identity.tenant.clone()))
			.and_where(Expr::col("node").eq(node))
			.and_where(Expr::col("source_node").eq(source))
			.and_where(Expr::col("source_subject").eq(subject))
			.and_where(Expr::col("enabled").eq(true))
			.to_owned();
		let query = gateway_locks::select(
			&mut self.0.tx,
			query,
			LockType::Share,
			"public.aidash_lock_peer_mapping(?, ?, ?)",
			vec![
				Expr::value(node).into(),
				Expr::value(source).into(),
				Expr::value(subject).into(),
			],
		)
		.await?;
		Ok(native::query_scalar(&query.to_string(PostgresQueryBuilder))
			.scalar_optional(&mut **self.0.tx)
			.await?)
	}
	async fn source_snapshot(&mut self, credential_id: Uuid, root: &str) -> Result<Snapshot> {
		if credential_id.is_nil() {
			// A same-Tenant admission is intentionally credentialless. The
			// mapped_credential check above establishes its source boundary.
			let snapshot = self.0.snapshot.clone();
			crate::authorization::identity::require_live_subject(&mut **self.0.tx, &snapshot, root)
				.await
				.map_err(aidash_application::Error::from)?;
			return Ok(snapshot);
		}
		SubjectIdentity {
			http_session: None,
			credential_id,
			tenant: self.0.identity.tenant.clone(),
			subject: root.into(),
		}
		.lock_with_mode(&mut self.0.tx, false)
		.await
		.map_err(Into::into)
	}
	async fn retired_definition(
		&mut self,
		run: &RunMetadata,
		d: &Description,
		credential_id: Uuid,
		terminal_statuses: &[&str],
	) -> Result<Option<Entry>> {
		let sql = gateway_locks::locked_rows(
			"public.aidash_lock_retired_foreign_definition(?, ?, ?, ?, ?, ?, ?, ?, ?)",
			vec![
				Expr::value(run.home_node.as_str()).into(),
				Expr::value(run.task_id).into(),
				Expr::value(d.grant_id).into(),
				Expr::value(run.id).into(),
				Expr::value(run.agent_id.as_str()).into(),
				Expr::value(run.agent_version.as_str()).into(),
				Expr::value(d.inspection.generation.clone()).into(),
				Expr::value(credential_id).into(),
				text_array(terminal_statuses.iter().copied()),
			],
			Some("metadata"),
		);
		let value: Option<Value> = native::query_scalar(&sql)
			.scalar_optional(&mut **self.0.tx)
			.await?;
		Ok(value.map(serde_json::from_value).transpose()?)
	}
	fn source_authority(
		&mut self,
		snapshot: Snapshot,
		subjects: Vec<String>,
	) -> Box<dyn ForeignSourceAuthority + '_> {
		let viewer_snapshot = std::mem::replace(&mut self.0.snapshot, snapshot);
		let viewer_subjects = std::mem::replace(&mut self.0.subjects, subjects);
		Box::new(NativeForeignAuthority {
			access: self.0,
			viewer_snapshot: Some(viewer_snapshot),
			viewer_subjects: Some(viewer_subjects),
		})
	}
}

struct NativeForeignAuthority<'a> {
	access: &'a mut Access,
	viewer_snapshot: Option<Snapshot>,
	viewer_subjects: Option<Vec<String>>,
}
impl Drop for NativeForeignAuthority<'_> {
	fn drop(&mut self) {
		if let Some(snapshot) = self.viewer_snapshot.take() {
			self.access.snapshot = snapshot;
		}
		if let Some(subjects) = self.viewer_subjects.take() {
			self.access.subjects = subjects;
		}
	}
}
#[async_trait]
impl ForeignSourceAuthority for NativeForeignAuthority<'_> {
	fn catalog_resource(&self, entry: &Entry) -> Resource {
		catalog::resource(self.access, entry)
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.access
			.decide(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn catalog_entry(&mut self, reference: &EntityRef, action: &str) -> Result<Entry> {
		catalog::entry(self.access, reference, action)
			.await
			.map_err(Into::into)
	}
	async fn metadata(&mut self, reference: &EntityRef) -> Result<Entry> {
		catalog::metadata(self.access, reference)
			.await
			.map_err(Into::into)
	}
}

use reinhardt::query::QueryStatementBuilder;
