//! Phase 1 receipts and publication share the worker's fenced transaction.
use super::super::memory_documents::{Address, Audit, phase2, version};
use super::*;
use crate::apps::knowledge::models::memory_documents::{MemoryDocument, MemoryDocumentVersion};
use aidash_domain::memory::{
	documents::{DocumentKind, DocumentPath, MemoryScope, PersonalOwner, ProvenanceRef},
	dreaming::{Episode, Origin, Rationale, destination},
};
use reinhardt::{core::exception::Error as FrameworkError, db::orm::Model};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Source {
	pub id: Uuid,
	pub origin: Origin,
	pub kind: String,
	pub revision: i64,
	pub failed: bool,
	#[serde(default)]
	pub canonical_source_key: Option<String>,
	#[serde(default)]
	pub effective_at: Option<chrono::DateTime<Utc>>,
}

pub(super) async fn describe(
	lease: &mut Lease<'_>,
	bank: &Bank,
	run: Option<Uuid>,
	proof: Option<&Evidence>,
) -> Result<Source> {
	let access = lease.access().ok_or(Error::Forbidden)?;
	let subject = access.identity.subject.clone();
	let node = access.thread_node(bank.thread).await?;
	let mut producer = run.or_else(|| proof.and_then(Evidence::run_id));
	let mut thread = bank.thread;
	let mut private = false;
	let mut public_drive = false;
	let mut canonical_source_key: Option<String> = None;
	let mut effective_at: Option<chrono::DateTime<Utc>> = None;
	let (kind, key, revision) = match proof {
		Some(Evidence::DriveFile { file }) => {
			let (origin, entry) =
				crate::apps::drives::repository::memory_file(access, &node, file).await?;
			producer = origin.run_id;
			private = aidash_domain::drive::private_owner(&entry.path).is_some();
			canonical_source_key = Some(format!("drive:{}:{}", file.drive_id, entry.path));
			effective_at = native::query_scalar::<chrono::DateTime<Utc>>(
				&Query::select()
					.column("created_at")
					.from("drive_versions")
					.and_where(Expr::col("tenant").eq(bank.tenant.as_str()))
					.and_where(Expr::col("drive_id").eq(Expr::value(file.drive_id)))
					.and_where(Expr::col("version").eq(file.version))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *access.tx)
			.await?;
			let closed: bool = native::query_scalar(
				&Query::select()
					.column("closed")
					.from("drives")
					.and_where(Expr::col("id").eq(Expr::value(file.drive_id)))
					.lock(LockType::Share)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut *access.tx)
			.await?;
			public_drive = !private && !closed && producer.is_none();
			("drive", file.entry_id, file.version)
		}
		Some(Evidence::Deliverable { id, .. }) => {
			let row = native::query(
				&Query::select()
					.columns(["run_id", "created_at"])
					.from("messages")
					.and_where(Expr::col("tenant").eq(bank.tenant.as_str()))
					.and_where(Expr::col("id").eq(Expr::value(*id)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(&mut *access.tx)
			.await?;
			producer = row.try_get("run_id")?;
			effective_at = row.try_get("created_at").ok();
			canonical_source_key = Some(format!("deliverable:{id}"));
			("deliverable", *id, 1)
		}
		Some(Evidence::HumanResponse { id, .. }) => {
			canonical_source_key = Some(format!("response:{id}"));
			("response", *id, 1)
		}
		Some(Evidence::Message { id, .. }) => {
			effective_at = native::query_scalar::<chrono::DateTime<Utc>>(
				&Query::select()
					.column("created_at")
					.from("messages")
					.and_where(Expr::col("tenant").eq(bank.tenant.as_str()))
					.and_where(Expr::col("id").eq(Expr::value(*id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *access.tx)
			.await?;
			canonical_source_key = Some(format!("message:{id}"));
			("message", *id, 1)
		}
		Some(Evidence::ExternalCall { key, run_id, .. }) => {
			private = true;
			canonical_source_key = Some(format!("external:{run_id}:{key}"));
			(
				"external",
				crate::semantic::native_memory::request_id(*run_id, key)?,
				1,
			)
		}
		None => {
			let run_id = run.ok_or(Error::Forbidden)?;
			canonical_source_key = Some(format!("run:{run_id}"));
			("run", run_id, 1)
		}
		_ => return Err(Error::Forbidden),
	};
	let mut case = if kind == "drive" { key } else { thread };
	let mut duty = None;
	let mut failed = false;
	let mut revision = revision;
	if let Some(id) = producer {
		let record: aidash_domain::Run = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from("task_executions")
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut *access.tx)
		.await?;
		if !closing::terminal(&record)
			|| record.node != node
			|| !access.run_visible(&record).await?
		{
			return Err(Error::Forbidden);
		}
		if run.is_some() {
			revision = record.revision.max(1);
			if effective_at.is_none() {
				effective_at = Some(record.updated_at);
			}
		}
		failed = matches!(record.state, aidash_domain::run_state::RunState::Failed(_));
		thread = record.thread_id;
		access.require_thread(thread, "thread.read").await?;
		// Unknown cross-Thread dependencies cannot raise the publication ceiling.
		for (table, column) in [
			("authorization_run_reads", "thread_id"),
			("drive_run_reads", "entry_id"),
			("drive_read_dependencies", "id"),
		] {
			let mut q = Query::select();
			q.column(column)
				.from(table)
				.and_where(Expr::col("run_id").eq(Expr::value(id)))
				.limit(1);
			if table == "authorization_run_reads" {
				q.and_where(Expr::col("thread_id").ne(Expr::value(thread)));
			}
			private |= native::query(&q.to_string(PostgresQueryBuilder))
				.fetch_optional(&mut *access.tx)
				.await?
				.is_some();
		}
		duty = super::super::sharing::run_duty(lease, &record.metadata(), &bank.tenant).await?;
	}
	let mut owner = PersonalOwner::Subject(subject.clone());
	let mut shared = kind == "drive" && producer.is_none() && !private;
	if kind != "drive" || producer.is_some() {
		let row = native::query(
			&Query::select()
				.columns([
					"created_by",
					"node_readable",
					"card_thread_id",
					"incoming_admission",
				])
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(thread)))
				.and_where(Expr::col("deleted_at").is_null())
				.lock(LockType::Share)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut **lease.tx())
		.await?;
		case = row
			.try_get::<Option<Uuid>>("card_thread_id")?
			.unwrap_or(thread);
		shared = row.try_get("node_readable")?;
		let other_people = if !shared {
			let access = lease.access().ok_or(Error::Forbidden)?;
			let resource = access.thread(thread).await?;
			access.snapshot.bundle.subjects.iter().any(|(id, person)| {
				id != &subject
					&& person.enabled
					&& person.kind == aidash_domain::policy::SubjectKind::User
					&& access
						.snapshot
						.bundle
						.evaluate(&access.evaluation(id, &resource, "thread.read"))
						.allowed
			})
		} else {
			false
		};
		private |= other_people
			|| !shared
				&& (row.try_get::<String>("created_by")? != subject
					|| row.try_get::<Option<Uuid>>("card_thread_id")?.is_some());
		if let Some(admission) = row.try_get::<Option<Uuid>>("incoming_admission")? {
			private = true;
			owner = PersonalOwner::RemoteParticipant {
				home_node: bank.home.clone(),
				participant: bank.participant.unwrap_or(admission).to_string(),
			};
		} else {
			if duty.is_none() {
				duty = native::query_scalar(
					&Query::select()
						.column("id")
						.from("duties")
						.and_where(Expr::col("thread_id").eq(Expr::value(case)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **lease.tx())
				.await?;
			}
			if let Some(duty_id) = duty {
				// A replacement gets a fresh Thread UUID. Handover preserves it.
				let generation: Uuid = native::query_scalar(
					&Query::select()
						.column("thread_id")
						.from("duties")
						.and_where(Expr::col("id").eq(Expr::value(duty_id)))
						.and_where(Expr::col("requester").eq(subject.as_str()))
						.lock(LockType::Share)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut **lease.tx())
				.await?;
				if generation != case {
					return Err(Error::Forbidden);
				}
				owner = PersonalOwner::Duty {
					duty_id,
					thread_generation: generation.as_u128() as i64 & i64::MAX,
				};
			}
		}
	}
	let (node_enabled, tenant_enabled) =
		memory_learning::dreaming::sharing(lease.access().ok_or(Error::Forbidden)?, &node).await?;
	let scope = destination(
		owner,
		private,
		&node,
		shared && node_enabled,
		public_drive && tenant_enabled,
	);
	let origin = Origin {
		origin_case_id: case,
		origin_run_id: producer,
		third_party_restricted: private,
		scope,
	};
	let id = crate::semantic::native_memory::request_id(
		key,
		&serde_json::to_string(&(&bank.tenant, kind, revision, &origin.scope))?,
	)?;
	let effective_at = effective_at.unwrap_or_else(Utc::now);
	Ok(Source {
		id,
		origin,
		kind: kind.into(),
		revision,
		failed,
		canonical_source_key,
		effective_at: Some(effective_at),
	})
}

impl Source {
	pub fn scope(&self) -> &'static str {
		match self.origin.scope {
			MemoryScope::Personal(_) => "personal",
			MemoryScope::Node(_) => "node",
			MemoryScope::Tenant => "tenant",
		}
	}
	pub async fn pending(
		&self,
		lease: &mut Lease<'_>,
		bank: &Bank,
		proof: Option<&Evidence>,
	) -> Result<bool> {
		let key = self.id.to_string();
		let effective_at = self.effective_at.unwrap_or_else(Utc::now);
		native::query(&Query::insert().into_table("memory_sources")
            .columns(["id","tenant","source_kind","source_key","source_revision","scope_kind","status","do_not_relearn","fence_epoch","canonical_source_key","effective_at","metadata"])
            .from_subquery(Query::select().expr(Expr::value(self.id)).expr(Expr::value(&bank.tenant)).expr(Expr::value(&self.kind)).expr(Expr::value(key)).expr(Expr::value(self.revision)).expr(Expr::value(self.scope())).expr(Expr::value("pending")).expr(Expr::value(false)).expr(Expr::value(0i64))
                .expr(Expr::value(self.canonical_source_key.clone())).expr(Expr::value(effective_at))
                .expr(Expr::value(json!({"origin":self.origin,"third_party_restricted":self.origin.third_party_restricted,"source":proof,"thread_id":bank.thread}))).to_owned())
            .on_conflict(OnConflict::column("id").do_nothing().to_owned()).to_string(PostgresQueryBuilder)).execute(&mut **lease.tx()).await?;
		Ok(self.open(lease).await?.is_some())
	}

	pub async fn open(&self, lease: &mut Lease<'_>) -> Result<Option<Value>> {
		let meta: Option<Value> = native::query_scalar(
			&Query::select()
				.column("metadata")
				.from("memory_sources")
				.and_where(Expr::col("id").eq(Expr::value(self.id)))
				.and_where(Expr::col("source_revision").eq(self.revision))
				.and_where(Expr::col("status").is_in(["pending", "partial"]))
				.and_where(Expr::col("revocation_kind").is_null())
				.and_where(Expr::col("do_not_relearn").eq(false))
				.and_where(Expr::col("fence_epoch").eq(0i64))
				.lock(LockType::Update)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **lease.tx())
		.await?;
		if meta
			.as_ref()
			.is_some_and(|m| m["origin"] != json!(self.origin))
		{
			return Err(Error::Forbidden);
		}
		Ok(meta)
	}

	pub async fn publish(
		&self,
		lease: &mut Lease<'_>,
		bank: &Bank,
		mut episode: Episode,
		part: usize,
		total: usize,
		rationale: &Rationale,
	) -> Result<()> {
		let mut meta = self.open(lease).await?.ok_or(Error::Forbidden)?;
		if total > 1 {
			let mut prior: BTreeMap<usize, (Vec<Content>, bool)> = if meta["parts"].is_null() {
				BTreeMap::new()
			} else {
				serde_json::from_value(meta["parts"].clone())?
			};
			prior.insert(part, (episode.facts, episode.incomplete));
			episode = Episode::default();
			if prior.len() < total {
				meta["parts"] = json!(prior);
				episode.incomplete = true;
			} else {
				meta.as_object_mut().unwrap().remove("parts");
				for (_, (facts, partial)) in prior {
					episode.merge(facts, partial);
				}
			}
		}
		if episode.status() == "complete" {
			let path = DocumentPath::parse(&format!("episodes/{}.md", self.id))?;
			let mut doc = Address {
				tenant: &bank.tenant,
				path: &path,
				scope: &self.origin.scope,
			}
			.row(
				DocumentKind::Episode,
				&format!("{} episode", self.kind),
				&episode.markdown(),
			);
			doc.metadata = episode
				.metadata_with_identity(
					&self.origin,
					&self.kind,
					&bank.home,
					self.failed.then_some("failed"),
					rationale,
					Some(self.id),
					Some(self.revision),
					Some(self.effective_at.unwrap_or_else(Utc::now)),
					self.canonical_source_key.as_deref(),
				)
				.into();
			doc.metadata.0["topic"] = json!(phase2::topic(&doc.metadata.0));
			let mut categories = episode
				.facts
				.iter()
				.map(|f| json!(f.learning))
				.collect::<Vec<_>>();
			categories.sort_by_key(Value::to_string);
			categories.dedup();
			doc.categories = Some(json!(categories).into());
			doc.time_from = episode
				.facts
				.iter()
				.filter_map(|f| f.occurred.as_ref().map(|r| r.start))
				.min();
			doc.time_through = episode
				.facts
				.iter()
				.filter_map(|f| f.occurred.as_ref().map(|r| r.end))
				.max();
			let snapshot = version(
				&doc,
				Audit {
					editor_kind: "dreaming",
					reason: "Phase 1 extraction",
					idempotency_key: &self.id.to_string(),
				},
			);
			let mut refs = if let Some(run) = self.origin.origin_run_id {
				phase2::delivered(lease.tx(), &bank.tenant, run, &self.origin.scope).await?
			} else {
				Default::default()
			};
			refs.insert(ProvenanceRef {
				source_id: self.id,
				source_revision: self.revision,
				grant_id: None,
			});
			let subject = lease
				.access()
				.ok_or(Error::Forbidden)?
				.identity
				.subject
				.clone();
			if !phase2::admit(lease.tx(), &bank.tenant, &refs, Some(&subject), true).await? {
				return Err(Error::Forbidden);
			}
			MemoryDocument::objects()
				.insert_with_executor(&mut **lease.tx(), &doc)
				.await
				.map_err(FrameworkError::from)?;
			MemoryDocumentVersion::objects()
				.insert_with_executor(&mut **lease.tx(), &snapshot)
				.await
				.map_err(FrameworkError::from)?;
			phase2::record(lease.tx(), &doc, None, &refs).await?;
		}
		native::query(
			&Query::update()
				.table("memory_sources")
				.value("status", episode.status())
				.value("metadata", meta)
				.and_where(Expr::col("id").eq(Expr::value(self.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **lease.tx())
		.await?;
		if self.kind == "run" {
			let written = native::query(
				&Query::update()
					.table("run_context_journals")
					.value("extraction_outcome", episode.status())
					.and_where(Expr::col("run_id").eq(Expr::value(
						self.origin.origin_run_id.ok_or(Error::Forbidden)?,
					)))
					.and_where(Expr::col("journal_state").eq("Closed"))
					.and_where(Expr::col("extraction_outcome").is_in(["pending", "partial"]))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?;
			if written.rows_affected() != 1 {
				return Err(Error::Conflict("Closing Journal unavailable".into()));
			}
		}
		Ok(())
	}
}
