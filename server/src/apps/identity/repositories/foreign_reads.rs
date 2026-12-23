//! Shared row locks and source-authority restoration stay in the native adapter.
use crate::{
	authorization::{access::Access, catalog, identity::SubjectIdentity},
	database::{
		lock_order::{self, GatewayLock},
		native,
	},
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
use reinhardt::query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query};
use serde_json::Value;
use uuid::Uuid;

pub(crate) struct NativeForeignReads<'a>(pub(crate) &'a mut Access);

impl NativeForeignReads<'_> {
	async fn locked_admission(
		&mut self,
		run: &RunMetadata,
		columns: &[&str],
	) -> crate::Result<Option<native::Row>> {
		let query = Query::select()
			.columns(columns.iter().copied().map(Alias::new))
			.from(Alias::new("authorization_remote_admissions"))
			.and_where(Expr::col("id").eq(Expr::value(run.id)))
			.and_where(Expr::col("tenant").eq(self.0.identity.tenant.as_str()))
			.and_where(Expr::col("source_node").eq(run.home_node.as_str()))
			.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
			.to_owned();
		lock_order::queries::gateway_select_optional(
			&mut self.0.tx,
			query,
			GatewayLock::RemoteAdmission {
				run: run.id,
				source: run.home_node.clone(),
				task: run.task_id,
			}
			.late(),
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
		let Some(row) = self
			.locked_admission(run, &["credential_id", "subject_chain", "description"])
			.await?
		else {
			return Ok(None);
		};
		let credential_id: Uuid = row.try_get("credential_id")?;
		let subjects: Vec<String> = row.try_get("subject_chain")?;
		let value: Value = row.try_get("description")?;
		Ok(Some(AdmissionEvidence {
			credential_id,
			subjects,
			description: serde_json::from_value(value)?,
		}))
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
				let Some(row) = self
					.locked_admission(run, &["credential_id", "subject_chain"])
					.await?
				else {
					return Ok(None);
				};
				let credential: Uuid = row.try_get("credential_id")?;
				let subjects: Vec<String> = row.try_get("subject_chain")?;
				return Ok((subjects.first() == Some(&d.source_subject)).then_some(credential));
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
		let row = lock_order::queries::gateway_select_optional(
			&mut self.0.tx,
			query,
			GatewayLock::PeerMapping {
				node: node.to_owned(),
				source: source.to_owned(),
				subject: subject.to_owned(),
			}
			.late(),
		)
		.await?;
		row.map(|row| row.try_get("credential_id"))
			.transpose()
			.map_err(Into::into)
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
		let rows = lock_order::gateway_rows(
			&mut self.0.tx,
			Query::select().to_owned(),
			GatewayLock::RetiredForeignDefinition {
				home: run.home_node.clone(),
				task: run.task_id,
				grant: d.grant_id,
				run: run.id,
				agent: run.agent_id.clone(),
				version: run.agent_version.clone(),
				intent: serde_json::json!(d.inspection.generation),
				credential: credential_id,
				statuses: terminal_statuses.iter().map(|s| (*s).to_owned()).collect(),
			}
			.late(),
			Some("metadata"),
		)
		.await?;
		let value: Option<Value> = rows
			.into_iter()
			.next()
			.map(|row| row.try_get("metadata"))
			.transpose()?;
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
