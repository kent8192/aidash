//! Transactional primitives for authorized document scopes. Callers supply
//! an admitted scope and commit provenance in the same Tenant transaction.
//! During shadow coexistence, no Hindsight path reads or writes these rows.
use crate::apps::knowledge::models::memory_documents::{
	MemoryDocument as Document, MemoryDocumentVersion as Version,
};
use crate::{Error, Result};
use aidash_domain::memory::documents::{DocumentKind, DocumentPath, MemoryScope, PersonalOwner};
use chrono::Utc;
use reinhardt::db::{
	associations::ForeignKeyField,
	orm::{AtomicTransaction, Model, query::FieldAssignment},
};
use uuid::Uuid;

pub(crate) struct Address<'a> {
	pub tenant: &'a str,
	pub scope: &'a MemoryScope,
	pub path: &'a DocumentPath,
}

impl Address<'_> {
	/// All dimensions of the active path key, including Home and Duty generation.
	pub async fn load(&self, tx: &mut AtomicTransaction) -> Result<Option<Document>> {
		let query = Document::objects()
			.filter(Document::field_tenant().eq(self.tenant))
			.filter(Document::field_virtual_path().eq(self.path.as_str()))
			.filter(Document::field_revoked().eq(false));
		let query = match self.scope {
			MemoryScope::Tenant => query.filter(Document::field_scope_kind().eq("tenant")),
			MemoryScope::Node(node) => query
				.filter(Document::field_scope_kind().eq("node"))
				.filter(Document::field_node().eq(Some(node.as_str().to_owned()))),
			MemoryScope::Personal(owner) => {
				let personal = query.filter(Document::field_scope_kind().eq("personal"));
				match owner {
					PersonalOwner::Subject(id) => personal
						.filter(Document::field_owner_kind().eq(Some("subject".to_owned())))
						.filter(Document::field_owner_id().eq(Some(id.clone()))),
					PersonalOwner::Duty {
						duty_id,
						thread_generation,
					} => personal
						.filter(Document::field_owner_kind().eq(Some("duty".to_owned())))
						.filter(Document::field_owner_id().eq(Some(duty_id.to_string())))
						.filter(Document::field_thread_generation().eq(Some(*thread_generation))),
					PersonalOwner::RemoteParticipant {
						home_node,
						participant,
					} => personal
						.filter(
							Document::field_owner_kind().eq(Some("remote_participant".to_owned())),
						)
						.filter(Document::field_home_node().eq(Some(home_node.clone())))
						.filter(Document::field_owner_id().eq(Some(participant.clone()))),
				}
			}
		};
		Ok(query.all_with_db(tx).await?.pop())
	}

	/// Start unverified. Confirmation belongs to the separate amendment path.
	pub async fn create(
		&self,
		tx: &mut AtomicTransaction,
		kind: DocumentKind,
		title: &str,
		body: &str,
		audit: Audit<'_>,
	) -> Result<Document> {
		let row = self.row(kind, title, body);
		Document::objects().create_with_conn(tx, &row).await?;
		snapshot(tx, &row, audit).await?;
		Ok(row)
	}
	pub(crate) fn row(&self, kind: DocumentKind, title: &str, body: &str) -> Document {
		let now = Utc::now();
		let mut row = Document {
			id: Uuid::new_v4(),
			tenant: self.tenant.into(),
			scope_kind: "tenant".into(),
			node: None,
			owner_kind: None,
			owner_id: None,
			thread_generation: None,
			home_node: None,
			virtual_path: self.path.as_str().into(),
			doc_kind: match kind {
				DocumentKind::Index => "index",
				DocumentKind::Topic => "topic",
				DocumentKind::Episode => "episode",
			}
			.into(),
			title: title.into(),
			body: body.into(),
			categories: None,
			time_from: None,
			time_through: None,
			maturity: "episode".into(),
			verification: "unverified".into(),
			revision: 1,
			revoked: false,
			metadata: serde_json::json!({}).into(),
			created_at: now,
			updated_at: now,
		};
		match self.scope {
			MemoryScope::Tenant => {}
			MemoryScope::Node(node) => {
				row.scope_kind = "node".into();
				row.node = Some(node.as_str().into());
			}
			MemoryScope::Personal(owner) => {
				row.scope_kind = "personal".into();
				let (kind, id) = match owner {
					PersonalOwner::Subject(id) => ("subject", id.clone()),
					PersonalOwner::Duty {
						duty_id,
						thread_generation,
					} => {
						row.thread_generation = Some(*thread_generation);
						("duty", duty_id.to_string())
					}
					PersonalOwner::RemoteParticipant {
						home_node,
						participant,
					} => {
						row.home_node = Some(home_node.clone());
						("remote_participant", participant.clone())
					}
				};
				row.owner_kind = Some(kind.into());
				row.owner_id = Some(id);
			}
		}
		row
	}
}

#[derive(Clone, Copy)]
pub(crate) struct Audit<'a> {
	pub editor_kind: &'a str,
	pub reason: &'a str,
	pub idempotency_key: &'a str,
}

/// Keep at most the latest 32 consecutive revisions. Retention never touches
/// provenance or confirmed amendments, which have independent lifetimes.
pub(crate) async fn snapshot(
	tx: &mut AtomicTransaction,
	row: &Document,
	audit: Audit<'_>,
) -> Result<()> {
	const SNAPSHOTS: i64 = 32;
	let version = version(row, audit);
	Version::objects().create_with_conn(tx, &version).await?;
	if row.revision > SNAPSHOTS {
		Version::objects()
			.filter(Version::field_tenant().eq(&row.tenant))
			.filter(Version::field_document_id().eq(row.id))
			.filter(Version::field_revision().lte(row.revision - SNAPSHOTS))
			.delete_with_conn(tx)
			.await?;
	}
	Ok(())
}

/// Hide a loaded document without deleting its history or affecting a new
/// document at the same path. A concurrent revision change requires a retry.
pub(crate) async fn revoke(tx: &mut AtomicTransaction, row: &Document) -> Result<()> {
	let changed = Document::objects()
		.filter(Document::field_tenant().eq(&row.tenant))
		.filter(Document::field_id().eq(row.id))
		.filter(Document::field_revision().eq(row.revision))
		.filter(Document::field_revoked().eq(false))
		.update_fields_with_conn::<_, _, FieldAssignment>(
			tx,
			vec![
				(Document::field_revoked(), true).into(),
				(Document::field_updated_at(), Utc::now()).into(),
			],
		)
		.await?;
	if changed != 1 {
		return Err(Error::Conflict("memory revision unavailable".into()));
	}
	Ok(())
}

#[cfg(test)]
mod tests;

pub(crate) fn version(row: &Document, audit: Audit<'_>) -> Version {
	Version {
		id: Uuid::new_v4(),
		tenant: row.tenant.clone(),
		document: ForeignKeyField::new(),
		document_id: row.id,
		revision: row.revision,
		body: row.body.clone(),
		metadata: row.metadata.clone(),
		editor_kind: audit.editor_kind.into(),
		reason: audit.reason.into(),
		idempotency_key: audit.idempotency_key.into(),
		created_at: row.updated_at,
	}
}
pub(crate) mod phase2;
