//! Reference ports retain current authority transactions, object guards and unchanged queries.
use super::capability_objects::NewObject;
use super::capability_records::{domain, native};
use super::stored_files::StoredReader;
use crate::apps::execution::capabilities::{
	serializers::{contracts::FileEntry, references::Reference as NativeReference},
	services::{
		operations,
		records::{self, Record as NativeRecord},
		sessions,
	},
};
use crate::{
	Error as NativeError, Result as NativeResult,
	authorization::{access::Access, identity::SubjectIdentity},
	store::Store,
};
use aidash_application::{
	OutsideTx, Result,
	capabilities::references::{StoredText, check_current, get, record_extraction},
	ports::capabilities::{
		files::StoredFiles as _,
		references::{Limits, ReferenceRepository, ReferenceScope, StagedText},
	},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::capabilities::{
	operations::MountedFile, records::Record, references::lifecycle::Reference,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

fn reference_resource(access: &Access, id: Uuid, owner: &str) -> aidash_domain::policy::Resource {
	access.resource("reference", id, json!({"owner": owner}))
}

/// Read the current revisions for display. The revoke request locks the record
/// and checks both the policy and the revision again.
pub(crate) async fn revocation_revisions(
	access: &mut Access,
	ids: &[Uuid],
) -> NativeResult<BTreeMap<Uuid, i64>> {
	if ids.is_empty() {
		return Ok(BTreeMap::new());
	}
	let rows: Vec<(Uuid, String, i64)> = crate::database::native::query_as(
		&Query::select()
			.columns(["id", "owner", "revision"].map(Alias::new))
			.from(Alias::new("core_records"))
			.and_where(Expr::col("tenant").eq(Expr::value(&access.identity.tenant)))
			.and_where(Expr::col("kind").eq("reference"))
			.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
			.and_where(Expr::col("state").is_not_in(["revoked", "expired"]))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["id", "owner", "revision"])
	.fetch_all(&mut **access.tx)
	.await?;
	let mut revisions = BTreeMap::new();
	for (id, owner, revision) in rows {
		let resource = reference_resource(access, id, &owner);
		if access.decide_hint(&resource, "reference.delete").await? {
			revisions.insert(id, revision);
		}
	}
	Ok(revisions)
}

/// Reconciling references reaches every Tenant's capability records.
const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
pub(crate) struct Repository<'a> {
	pub(crate) store: &'a Store,
}
pub(crate) enum Authority<'a> {
	Borrowed(&'a mut Access),
}
impl Authority<'_> {
	fn get(&self) -> &Access {
		match self {
			Self::Borrowed(access) => access,
		}
	}
	fn get_mut(&mut self) -> &mut Access {
		match self {
			Self::Borrowed(access) => access,
		}
	}
}
pub(crate) struct Scope<'a> {
	pub(crate) store: Option<&'a Store>,
	pub(crate) authority: Authority<'a>,
}
fn missing() -> aidash_application::Error {
	aidash_application::Error::Internal("reference repository scope invariant".into())
}
fn identity_for(record: &Record) -> NativeResult<SubjectIdentity> {
	Ok(SubjectIdentity {
		http_session: None,
		credential_id: serde_json::from_value(record.data["identity"]["credential_id"].clone())?,
		tenant: record.tenant.clone(),
		subject: record.owner.clone(),
	})
}
impl From<Reference> for NativeReference {
	fn from(value: Reference) -> Self {
		Self {
			reference_id: value.reference_id,
			revision: value.revision,
			state: value.state,
			name: value.name,
			media_type: value.media_type,
			size: value.size,
			digest: value.digest,
			uploaded_bytes: value.uploaded_bytes,
			original: value.original.map(Into::into),
			extraction: value.extraction.map(Into::into),
			extraction_state: value.extraction_state,
			extraction_reason: value.extraction_reason,
			extraction_attempt: value.extraction_attempt,
			pages_without_text: value.pages_without_text,
			skipped_pages: value.skipped_pages,
			page_count: value.page_count,
		}
	}
}
impl From<aidash_domain::capabilities::references::lifecycle::Added>
	for crate::apps::execution::capabilities::serializers::references::Added
{
	fn from(value: aidash_domain::capabilities::references::lifecycle::Added) -> Self {
		Self {
			reference: value.reference.into(),
			reused: value.reused,
			attachment: value.attachment,
		}
	}
}
impl<'a> Repository<'a> {
	fn scope<'s>(&self, access: &'s mut Access) -> Scope<'s>
	where
		'a: 's,
	{
		Scope {
			store: Some(self.store),
			authority: Authority::Borrowed(access),
		}
	}
}
#[async_trait]
impl ReferenceRepository for Repository<'_> {
	fn stage_text(&self) -> Result<Box<dyn StagedText>> {
		Ok(Box::new(
			crate::apps::execution::capabilities::services::extraction::StagedText::new()?,
		))
	}
	async fn verified_health(&self, outside: &mut aidash_application::OutsideTx) -> Result<Value> {
		operations::verified_health(self.store, outside, false)
			.await
			.map_err(Into::into)
	}
	async fn snapshot(&self, id: Uuid) -> Result<Record> {
		let result: NativeResult<Record> = async {
			let snapshot: NativeRecord = {
				let query_bind_1 = id;
				crate::database::native::query_as(
					&sessions::select("core_records")
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_one(self.store.pool.in_scope(&MAINTENANCE))
				.await?
			};
			Ok(domain(snapshot))
		}
		.await;
		result.map_err(Into::into)
	}
	async fn read_for_drive(
		&self,
		outside: &mut OutsideTx,
		snapshot: &Record,
		id: Uuid,
	) -> Result<(Limits, Record)> {
		let identity = identity_for(snapshot)?;
		Access::scoped(outside, self.store, &identity, async |access| {
			let mut scope = self.scope(access);
			let limits = scope.limits().map_err(NativeError::from)?;
			let record = get(&mut scope, id, "reference.upload")
				.await
				.map_err(NativeError::from)?;
			Ok((limits, record))
		})
		.await
		.map_err(Into::into)
	}
	async fn read_checked_chunk(
		&self,
		outside: &mut OutsideTx,
		expected: &Record,
		file: &MountedFile,
		offset: u64,
	) -> Result<Vec<u8>> {
		let identity = identity_for(expected)?;
		Access::scoped(outside, self.store, &identity, async |access| {
			check_current(&mut self.scope(access), expected)
				.await
				.map_err(NativeError::from)
		})
		.await?;
		StoredReader::new(self.store, outside, &identity.tenant)
			.read_range(file, offset, 4 << 20)
			.await
	}
	async fn update_checked(
		&self,
		outside: &mut OutsideTx,
		expected: &Record,
		record: &mut Record,
		output: Option<(Box<dyn StagedText>, u64, String)>,
	) -> Result<()> {
		let identity = identity_for(expected)?;
		let stored = match output {
			None => None,
			Some((mut text, size, digest)) => {
				// Store nothing for a Reference that no longer waits for it.
				Access::scoped(outside, self.store, &identity, async |access| {
					check_current(&mut self.scope(access), expected)
						.await
						.map_err(NativeError::from)
				})
				.await?;
				let mut object = self
					.store
					.capabilities
					.stage_object(
						outside,
						&self.store.pool,
						&identity.tenant,
						NewObject {
							area: None,
							kind: "reference_extraction",
							size,
							grandfather_existing: false,
						},
					)
					.await?;
				let mut offset = 0;
				while offset < size {
					let part = text.read_part(outside, offset).await?;
					if part.is_empty() {
						return Err(aidash_application::Error::Conflict(
							"EXTRACTION_OUTPUT_CHANGED".into(),
						));
					}
					object.write_block(&part).await?;
					offset += part.len() as u64;
				}
				Some((object.seal(outside, Some(&digest)).await?, size))
			}
		};
		Access::scoped(outside, self.store, &identity, async |access| {
			check_current(&mut self.scope(access), expected)
				.await
				.map_err(NativeError::from)?;
			let text = match stored {
				Some((object, size)) => {
					let (file_id, digest) = object.publish(access).await?;
					Some(StoredText {
						file_id,
						size,
						digest,
					})
				}
				None => None,
			};
			record_extraction(&mut self.scope(access), record, text)
				.await
				.map_err(NativeError::from)
		})
		.await
		.map_err(Into::into)
	}
	async fn active(&self, after: Uuid) -> Result<Vec<Uuid>> {
		let result: NativeResult<Vec<Uuid>> = async {
			let ids: Vec<Uuid> = {
				let query_bind_1 = after;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("core_records"))
						.and_where(
							Expr::col(Alias::new("kind"))
								.eq(reinhardt::query::Expr::value("reference")),
						)
						.and_where(
							Expr::col(Alias::new("state"))
								.eq(reinhardt::query::Expr::value("extracting")),
						)
						.and_where(
							Expr::col(Alias::new("id")).gt(Expr::value(query_bind_1.to_owned())),
						)
						.order_by(Alias::new("id"), Order::Asc)
						.limit(8)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_all(self.store.pool.in_scope(&MAINTENANCE))
				.await?
			};
			Ok(ids)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn receipts(&self, after: Uuid) -> Result<Vec<(Uuid, Value)>> {
		let result: NativeResult<Vec<(Uuid, Value)>> = async {
			let receipts: Vec<(Uuid, Value)> = {
				let query_bind_1 = after;
				crate::database::native::query_as(
					&Query::select()
						.columns(["id", "data"].map(Alias::new))
						.from(Alias::new("core_records"))
						.and_where(
							Expr::col(Alias::new("kind"))
								.eq(reinhardt::query::Expr::value("reference")),
						)
						.and_where(Expr::cust("data->'receipt_pending' = 'true'::jsonb"))
						.and_where(
							Expr::col(Alias::new("id")).gt(Expr::value(query_bind_1.to_owned())),
						)
						.order_by(Alias::new("id"), Order::Asc)
						.limit(8)
						.to_string(PostgresQueryBuilder),
				)
				.columns(&["id", "data"])
				.fetch_all(self.store.pool.in_scope(&MAINTENANCE))
				.await?
			};
			Ok(receipts)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn acknowledge(&self, id: Uuid) -> Result<()> {
		let result: NativeResult<()> = async {
			{
				let query_bind_1 = id;
				crate::database::native::query(
					&Query::update()
						.table(Alias::new("core_records"))
						.value_expr(
							Alias::new("data"),
							Expr::cust("jsonb_set(data,'{receipt_pending}','false'::jsonb)"),
						)
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.execute(self.store.pool.in_scope(&MAINTENANCE))
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		method: &str,
		path: &str,
		body: Option<Value>,
	) -> Result<Value> {
		use aidash_application::ports::capabilities::runner::RunnerTransport as _;
		crate::bootstrap::operation_runner(self.store)?
			.request(outside, method, path, body.as_ref())
			.await
	}
}
#[async_trait]
impl ReferenceScope for Scope<'_> {
	fn principal(&self) -> &str {
		&self.authority.get().identity.subject
	}
	fn identity(&self) -> Value {
		let identity = &self.authority.get().identity;
		json!({"credential_id":identity.credential_id,"tenant":identity.tenant,"subject":identity.subject})
	}
	fn limits(&self) -> Result<Limits> {
		let profile = &self.store.ok_or_else(missing)?.capabilities.0;
		Ok(Limits {
			admission: profile.admission,
			staging_seconds: profile.staging_seconds,
			runner_image: profile.runner.as_ref().map(|runner| runner.image.clone()),
		})
	}
	async fn load(&mut self, id: Uuid) -> Result<Record> {
		records::get(self.authority.get_mut(), id, "reference")
			.await
			.map(domain)
			.map_err(Into::into)
	}
	async fn load_many(&mut self, ids: &[Uuid]) -> Result<Vec<Record>> {
		records::get_many(self.authority.get_mut(), ids, "reference")
			.await
			.map(|records| records.into_iter().map(domain).collect())
			.map_err(Into::into)
	}
	async fn find_existing(&mut self, digest: &str) -> Result<Option<Record>> {
		records::existing_reference(self.authority.get_mut(), digest)
			.await
			.map(|record| record.map(domain))
			.map_err(Into::into)
	}
	async fn require(&mut self, id: Uuid, owner: &str, action: &str) -> Result<()> {
		let access = self.authority.get_mut();
		access
			.require(&reference_resource(access, id, owner), action)
			.await
			.map_err(Into::into)
	}
	async fn require_upload(&mut self) -> Result<()> {
		let access = self.authority.get_mut();
		access
			.require(
				&access.resource("reference", "new", json!({})),
				"reference.upload",
			)
			.await
			.map_err(Into::into)
	}
	async fn uploaded(
		&mut self,
		upload: Uuid,
	) -> Result<aidash_application::ports::uploads::UploadedFile> {
		crate::apps::uploads::service::uploaded(
			self.store.ok_or_else(missing)?,
			self.authority.get_mut(),
			upload,
		)
		.await
		.map_err(Into::into)
	}
	async fn claim_upload(&mut self, upload: Uuid, claim: &Value) -> Result<()> {
		crate::apps::uploads::service::claim(self.authority.get_mut(), upload, claim)
			.await
			.map_err(Into::into)
	}
	async fn adopt_upload(&mut self, upload: Uuid, claim: &Value) -> Result<(Uuid, String)> {
		crate::apps::uploads::service::adopt(
			self.store.ok_or_else(missing)?,
			self.authority.get_mut(),
			upload,
			"reference_original",
			claim,
		)
		.await
		.map_err(Into::into)
	}
	async fn insert(
		&mut self,
		id: Uuid,
		state: &str,
		data: Value,
		expires: Option<DateTime<Utc>>,
	) -> Result<Record> {
		records::insert(
			self.authority.get_mut(),
			id,
			None,
			"reference",
			state,
			data,
			expires,
		)
		.await
		.map(domain)
		.map_err(Into::into)
	}
	async fn update(&mut self, record: &mut Record) -> Result<()> {
		let mut current = native(record);
		records::update(self.authority.get_mut(), &mut current).await?;
		record.revision = current.revision;
		Ok(())
	}
	async fn read(&mut self, file: &MountedFile) -> Result<Vec<u8>> {
		self.store
			.ok_or_else(missing)?
			.capabilities
			.read(self.authority.get_mut(), &FileEntry::from(file.clone()))
			.await
			.map_err(Into::into)
	}
	async fn read_chunk(&mut self, file: &MountedFile, offset: u64) -> Result<Vec<u8>> {
		self.store
			.ok_or_else(missing)?
			.capabilities
			.read_chunk(
				self.authority.get_mut(),
				&FileEntry::from(file.clone()),
				offset,
			)
			.await
			.map_err(Into::into)
	}
	async fn finish(self: Box<Self>, _result: Result<()>) -> Result<()> {
		Err(missing())
	}
}
