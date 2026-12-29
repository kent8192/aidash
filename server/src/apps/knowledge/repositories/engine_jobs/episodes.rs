//! Phase 1 receipts and publication share the worker's fenced transaction.
use super::super::{
	memory_documents::{Address, Audit, snapshot},
	memory_lookup,
};
use super::*;
use crate::apps::{
	drives::models::DriveVersionsRow,
	execution::models::{HumanRequest, Invocation},
	identity::models::AuthorizationRunRead,
	knowledge::models::memory_documents::MemoryDocument,
	workspaces::models::Message,
};
use crate::semantic::services::memory_models::Models;
use aidash_domain::forbidden::ForbiddenReason;
use aidash_domain::memory::{
	documents::{DocumentKind, DocumentPath, MemoryScope, PersonalOwner, ProvenanceRef},
	dreaming::{Episode, Origin, Rationale, destination},
	synthesis::Sources,
};
use reinhardt::{core::exception::Error as FrameworkError, db::orm::Model};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Topic slug, title and summary of one stored part.
type PartMeta = (Option<String>, Option<String>, Option<String>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Source {
	pub id: Uuid,
	pub origin: Origin,
	pub kind: String,
	pub revision: i64,
	pub failed: bool,
	#[serde(default)]
	pub canonical_source_key: Option<String>,
	/// When the source itself took effect. It must not depend on the moment of
	/// the description, because a job compares its source with a new one.
	#[serde(default)]
	pub effective_at: Option<chrono::DateTime<Utc>>,
}

/// When a person answered. The request itself keeps only the time of the question.
async fn answered_at(
	tx: &mut native::Transaction,
	tenant: &str,
	request: Uuid,
) -> Result<Option<chrono::DateTime<Utc>>> {
	let asked = HumanRequest::objects()
		.filter(HumanRequest::field_tenant().eq(tenant))
		.filter(HumanRequest::field_id().eq(request))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop();
	let Some(asked) = asked else {
		return Ok(None);
	};
	let answered = native::query_scalar(
		&Query::select()
			.column("created_at")
			.from("events")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("thread_id").eq(Expr::value(asked.thread_id)))
			.and_where(Expr::col("kind").eq("human.answered"))
			.and_where(Expr::cust_with_values(
				"data @> ?",
				[Expr::value(json!({"id": request}))],
			))
			.order_by("sequence", Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(Some(answered.unwrap_or(asked.created_at)))
}

async fn message(tx: &mut native::Transaction, tenant: &str, id: Uuid) -> Result<Option<Message>> {
	Ok(Message::objects()
		.filter(Message::field_tenant().eq(tenant))
		.filter(Message::field_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop())
}

pub(super) async fn describe(
	lease: &mut Lease<'_>,
	bank: &Bank,
	run: Option<Uuid>,
	proof: Option<&Evidence>,
) -> Result<Source> {
	let access = lease.require_access()?;
	let subject = access.identity.subject.clone();
	let node = access.thread_node(bank.thread).await?;
	let mut producer = run.or_else(|| proof.and_then(Evidence::run_id));
	let mut thread = bank.thread;
	let mut private = false;
	let mut public_drive = false;
	let canonical_source_key: Option<String>;
	let mut effective_at: Option<chrono::DateTime<Utc>> = None;
	let (kind, key, revision) = match proof {
		Some(Evidence::DriveFile { file }) => {
			let (origin, entry) =
				crate::apps::drives::repository::memory_file(access, &node, file).await?;
			producer = origin.run_id;
			private = aidash_domain::drive::private_owner(&entry.path).is_some();
			canonical_source_key = Some(format!("drive:{}:{}", file.drive_id, entry.path));
			effective_at = DriveVersionsRow::objects()
				.filter(DriveVersionsRow::field_tenant().eq(bank.tenant.as_str()))
				.filter(DriveVersionsRow::field_drive_id().eq(file.drive_id))
				.filter(DriveVersionsRow::field_version().eq(file.version))
				.all_with_executor(&mut **access.tx.native_mut())
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.map(|version| version.created_at);
			let closed: bool = crate::database::lock_order::late::scalar_one(
				&mut *access.tx,
				crate::database::lock_order::LockResource::Drives,
				vec![crate::database::lock_order::LockKey::Uuid(file.drive_id)],
				crate::database::lock_order::LockMode::Share,
				Query::select()
					.column("closed")
					.from("drives")
					.and_where(Expr::col("id").eq(Expr::value(file.drive_id)))
					.to_owned(),
			)
			.await?;
			public_drive = !private && !closed && producer.is_none();
			("drive", file.entry_id, file.version)
		}
		Some(Evidence::Deliverable { id, .. }) => {
			let message = message(access.tx.native_mut(), &bank.tenant, *id)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))?;
			producer = message.run_id;
			effective_at = Some(message.created_at);
			canonical_source_key = Some(format!("deliverable:{id}"));
			("deliverable", *id, 1)
		}
		Some(Evidence::HumanResponse { id, .. }) => {
			effective_at = answered_at(access.tx.native_mut(), &bank.tenant, *id).await?;
			canonical_source_key = Some(format!("response:{id}"));
			("response", *id, 1)
		}
		Some(Evidence::Message { id, .. }) => {
			effective_at = message(access.tx.native_mut(), &bank.tenant, *id)
				.await?
				.map(|message| message.created_at);
			canonical_source_key = Some(format!("message:{id}"));
			("message", *id, 1)
		}
		Some(Evidence::ExternalCall { key, run_id, .. }) => {
			private = true;
			effective_at = Invocation::objects()
				.filter(Invocation::field_tenant().eq(bank.tenant.as_str()))
				.filter(Invocation::field_run_id().eq(*run_id))
				.filter(Invocation::field_idempotency_key().eq(key.as_str()))
				.all_with_executor(&mut **access.tx.native_mut())
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.map(|call| call.created_at);
			canonical_source_key = Some(format!("external:{run_id}:{key}"));
			(
				"external",
				crate::semantic::native_memory::request_id(*run_id, key)?,
				1,
			)
		}
		None => {
			let run_id = run.ok_or_else(|| Error::Internal("memory episode has no Run".into()))?;
			canonical_source_key = Some(format!("run:{run_id}"));
			("run", run_id, 1)
		}
		_ => return Err(Error::Internal("evidence is not a memory episode".into())),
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
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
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
		let row = crate::database::lock_order::late::query_one(
			&mut **lease.tx(),
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(thread)],
			crate::database::lock_order::LockMode::Share,
			Query::select()
				.columns([
					"created_by",
					"node_readable",
					"card_thread_id",
					"incoming_admission",
				])
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(thread)))
				.and_where(Expr::col("deleted_at").is_null())
				.to_owned(),
		)
		.await?;
		case = row
			.try_get::<Option<Uuid>>("card_thread_id")?
			.unwrap_or(thread);
		shared = row.try_get("node_readable")?;
		let other_people = if !shared {
			let access = lease.require_access()?;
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
				let generation: Uuid = crate::database::lock_order::late::scalar_one(
					&mut **lease.tx(),
					crate::database::lock_order::LockResource::Duties,
					vec![crate::database::lock_order::LockKey::Uuid(duty_id)],
					crate::database::lock_order::LockMode::Share,
					Query::select()
						.column("thread_id")
						.from("duties")
						.and_where(Expr::col("id").eq(Expr::value(duty_id)))
						.and_where(Expr::col("requester").eq(subject.as_str()))
						.to_owned(),
				)
				.await?;
				if generation != case {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::AuthorityChanged,
					));
				}
				owner = PersonalOwner::Duty {
					duty_id,
					thread_generation: PersonalOwner::duty_thread_generation(generation),
				};
			}
		}
	}
	let (node_enabled, tenant_enabled) =
		memory_learning::dreaming::sharing(lease.require_access()?, &node).await?;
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
	Ok(Source {
		id,
		origin,
		kind: kind.into(),
		revision,
		failed,
		canonical_source_key,
		effective_at,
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
	/// The owner of the Dreaming route that pays for work on this source.
	/// `subject` is the person in whose name the work runs.
	pub fn route_owner(&self, subject: &str) -> String {
		match &self.origin.scope {
			MemoryScope::Personal(_) => format!("subject:{subject}"),
			MemoryScope::Node(node) => format!("node:{node}"),
			MemoryScope::Tenant => "tenant".into(),
		}
	}
	/// The Threads that a person has to be able to open to keep reading what is
	/// learned from this source, if it is theirs alone and rests on what others
	/// control (ADR 0242).
	///
	/// A Duty's memory passes to whoever takes the Duty over (ADR 0142), and a
	/// participant's is bound to its grant, so neither rests on one person's view
	/// of a Thread. A Drive file that no Run wrote is restricted only as its
	/// reader's own private file, whatever Thread it was read in.
	async fn restricted_threads(
		&self,
		lease: &mut Lease<'_>,
		bank: &Bank,
	) -> Result<Option<BTreeSet<Uuid>>> {
		let run = self.origin.origin_run_id;
		if !self.origin.third_party_restricted
			|| !matches!(
				self.origin.scope,
				MemoryScope::Personal(PersonalOwner::Subject(_))
			) || (self.kind == "drive" && run.is_none())
		{
			return Ok(None);
		}
		let mut threads = BTreeSet::from([bank.thread]);
		if let Some(run) = run {
			threads.insert(memory_lookup::run_thread(&mut **lease.tx(), &bank.tenant, run).await?);
			// The Run can repeat what it read in other Threads. What a Thread
			// itself took from elsewhere stays readable there.
			let read = AuthorizationRunRead::for_run(&mut **lease.tx(), run).await?;
			threads.extend(read.into_iter().map(|(thread, ..)| thread));
		}
		Ok(Some(threads))
	}

	pub async fn pending(
		&self,
		lease: &mut Lease<'_>,
		bank: &Bank,
		proof: Option<&Evidence>,
	) -> Result<bool> {
		let key = self.id.to_string();
		let restricted_threads = self.restricted_threads(lease, bank).await?;
		native::query(&Query::insert().into_table("memory_sources")
            .columns(["id","tenant","source_kind","source_key","source_revision","scope_kind","status","do_not_relearn","fence_epoch","canonical_source_key","effective_at","metadata"])
            .from_subquery(Query::select().expr(Expr::value(self.id)).expr(Expr::value(&bank.tenant)).expr(Expr::value(&self.kind)).expr(Expr::value(key)).expr(Expr::value(self.revision)).expr(Expr::value(self.scope())).expr(Expr::value("pending")).expr(Expr::value(false)).expr(Expr::value(0i64))
                .expr(Expr::value(self.canonical_source_key.clone())).expr(Expr::value(self.effective_at))
                .expr(Expr::value(json!({"origin":self.origin,"third_party_restricted":self.origin.third_party_restricted,"source":proof,"thread_id":bank.thread,"restricted_threads":restricted_threads}))).to_owned())
            .on_conflict(OnConflict::column("id").do_nothing().to_owned()).to_string(PostgresQueryBuilder)).execute(&mut **lease.tx()).await?;
		Ok(self.open(lease).await?.is_some())
	}

	/// The sources of the published document: this one, and whatever its Run had
	/// read from memory.
	async fn inherited(&self, lease: &mut Lease<'_>, bank: &Bank) -> Result<Sources> {
		let mut refs = if let Some(run) = self.origin.origin_run_id {
			phase2::delivered(lease.tx(), &bank.tenant, run, &self.origin.scope).await?
		} else {
			Sources::new()
		};
		refs.insert(ProvenanceRef {
			source_id: self.id,
			source_revision: self.revision,
			grant_id: None,
		});
		Ok(refs)
	}

	/// Refuse the answer at hand if it saw a hint withdrawn since, like
	/// [`require_hints`], and name the stored parts whose answers did. All of
	/// these sources and `refs` are locked at once, because taking them in more
	/// than one step could deadlock with a deletion that withdraws several.
	async fn check_hints(
		&self,
		lease: &mut Lease<'_>,
		models: &Models,
		refs: &Sources,
		parts: &BTreeMap<usize, Sources>,
	) -> Result<Vec<usize>> {
		let subjects = lease.require_access()?.subjects.clone();
		let audience = phase2::Audience::new(&self.origin.scope, &subjects);
		let seen: Vec<_> = models
			.hints_seen()
			.map(|(_, seen)| seen.into_iter().collect())
			.unwrap_or_default();
		let all: Sources = parts
			.values()
			.flatten()
			.chain(refs)
			.chain(&seen)
			.copied()
			.collect();
		let all: Vec<_> = all.into_iter().collect();
		let authority = LiveSources::default()
			.authority(lease.require_access()?, &all)
			.await?;
		if !audience.may_read(&authority, &seen) {
			return Err(Error::Conflict(CHANGED_DURING_CALL.into()));
		}
		Ok(parts
			.iter()
			.filter(|(_, seen)| {
				let seen: Vec<_> = seen.iter().copied().collect();
				!audience.may_read(&authority, &seen)
			})
			.map(|(part, _)| *part)
			.collect())
	}

	/// Let the finished job of one part of this source run again.
	async fn repeat(&self, lease: &mut Lease<'_>, bank: &Bank, part: usize) -> Result<()> {
		let jobs = native::query(
			&Query::select()
				.columns(["id", "input"])
				.from("memory_engine_jobs")
				.and_where(Expr::col("tenant").eq(bank.tenant.as_str()))
				.and_where(Expr::col("state").eq("complete"))
				.and_where(Expr::cust_with_values(
					"input @> ?",
					[Expr::value(json!({"episode":{"id":self.id}}))],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **lease.tx())
		.await?;
		for row in jobs {
			let input: Input = row.try_get("input")?;
			if !matches!(input, Input::VersionedSource { part: of, .. } if of == part) {
				continue;
			}
			native::query(
				&Query::update()
					.table("memory_engine_jobs")
					.value("state", "pending")
					.value("attempts", 0)
					.value("next_attempt", Utc::now())
					.value("updated_at", Utc::now())
					.and_where(Expr::col("id").eq(Expr::value(row.try_get::<Uuid>("id")?)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?;
		}
		Ok(())
	}

	pub async fn open(&self, lease: &mut Lease<'_>) -> Result<Option<Value>> {
		let meta: Option<Value> = crate::database::lock_order::late::scalar_optional(
			&mut **lease.tx(),
			crate::database::lock_order::LockResource::MemorySources,
			vec![crate::database::lock_order::LockKey::Uuid(self.id)],
			crate::database::lock_order::LockMode::Update,
			Query::select()
				.column("metadata")
				.from("memory_sources")
				.and_where(Expr::col("id").eq(Expr::value(self.id)))
				.and_where(Expr::col("source_revision").eq(self.revision))
				.and_where(Expr::col("status").is_in(["pending", "partial"]))
				.and_where(Expr::col("revocation_kind").is_null())
				.and_where(Expr::col("do_not_relearn").eq(false))
				.and_where(Expr::col("fence_epoch").eq(0i64))
				.to_owned(),
		)
		.await?;
		if meta
			.as_ref()
			.is_some_and(|m| m["origin"] != json!(self.origin))
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		Ok(meta)
	}

	/// Store the answer for one of `total` parts, and the document once every part
	/// has one. A source whose extraction dropped a fact stays `partial`, and its
	/// document holds the facts that were admitted. Returns the facts of each part as soon as all answers are
	/// authorized. Nothing may be derived from them before.
	pub async fn publish(
		&self,
		lease: &mut Lease<'_>,
		models: &Models,
		mut episode: Episode,
		(part, total): (usize, usize),
		rationale: &Rationale,
	) -> Result<BTreeMap<usize, Vec<Content>>> {
		fn stored<T: Default + serde::de::DeserializeOwned>(value: &Value) -> Result<T> {
			if value.is_null() {
				return Ok(T::default());
			}
			Ok(serde_json::from_value(value.clone())?)
		}
		let bank = &models.bank;
		let mut meta = self.open(lease).await?.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
		let mut refs = Sources::new();
		let mut authorized = BTreeMap::new();
		if total == 1 {
			if !episode.facts.is_empty() {
				refs = self.inherited(lease, bank).await?;
			}
			self.check_hints(lease, models, &refs, &BTreeMap::new())
				.await?;
			authorized.insert(part, episode.facts.clone());
		} else {
			let mut prior: BTreeMap<usize, (Vec<Content>, bool)> = stored(&meta["parts"])?;
			let mut prior_meta: BTreeMap<usize, PartMeta> = stored(&meta["part_meta"])?;
			// The hints that the answer for each stored part had seen.
			let mut prior_hints: BTreeMap<usize, Sources> = stored(&meta["part_hints"])?;
			prior_hints.remove(&part);
			prior.insert(part, (episode.facts, episode.incomplete));
			prior_meta.insert(part, (episode.topic_slug, episode.title, episode.summary));
			let finishes = prior.len() == total;
			if finishes && prior.values().any(|(facts, _)| !facts.is_empty()) {
				refs = self.inherited(lease, bank).await?;
			}
			let checked = if finishes {
				&prior_hints
			} else {
				&BTreeMap::new()
			};
			// A part that was stored earlier can rest on a hint withdrawn since.
			// Nothing of it may be published, so its job has to answer again.
			for stale in self.check_hints(lease, models, &refs, checked).await? {
				prior.remove(&stale);
				prior_meta.remove(&stale);
				prior_hints.remove(&stale);
				self.repeat(lease, bank, stale).await?;
			}
			episode = Episode::default();
			if prior.len() < total {
				if let Some((_, seen)) = models.hints_seen() {
					prior_hints.insert(part, seen);
				}
				meta["parts"] = json!(prior);
				meta["part_meta"] = json!(prior_meta);
				meta["part_hints"] = json!(prior_hints);
				episode.incomplete = true;
			} else {
				for key in ["parts", "part_meta", "part_hints"] {
					meta.as_object_mut().unwrap().remove(key);
				}
				for (idx, (facts, partial)) in prior {
					authorized.insert(idx, facts.clone());
					episode.merge(facts, partial);
					if let Some((slug, title, summary)) = prior_meta.remove(&idx) {
						episode.merge_meta(slug, title, summary);
					}
				}
			}
		}
		// The merged facts stay empty until every part has answered.
		if !episode.facts.is_empty() {
			let path = DocumentPath::parse(&format!("episodes/{}.md", self.id))?;
			let default_title = format!("{} episode", self.kind);
			let address = Address {
				tenant: &bank.tenant,
				path: &path,
				scope: &self.origin.scope,
			};
			let mut doc = address.row(
				DocumentKind::Episode,
				episode.title.as_deref().unwrap_or(&default_title),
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
					self.effective_at,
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
			let subject = lease.require_access()?.identity.subject.clone();
			if !phase2::admit(lease.tx(), &bank.tenant, &refs, Some(&subject), true).await? {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			// A `partial` source can be extracted again. Its next answer replaces
			// the document, in the topic that already used the first one.
			if let Some(known) = address.find(&mut **lease.tx(), true).await? {
				doc.id = known.id;
				doc.revision = known.revision + 1;
				doc.created_at = known.created_at;
				doc.metadata.0["topic"] = known.metadata.0["topic"].clone();
				MemoryDocument::objects()
					.save_with_executor(&mut **lease.tx(), &doc)
					.await
					.map_err(FrameworkError::from)?;
			} else {
				MemoryDocument::objects()
					.insert_with_executor(&mut **lease.tx(), &doc)
					.await
					.map_err(FrameworkError::from)?;
			}
			let audit = Audit {
				editor_kind: "dreaming",
				reason: "Phase 1 extraction",
				idempotency_key: &format!("{}:{}", self.id, doc.revision),
			};
			snapshot(&mut **lease.tx(), &doc, audit).await?;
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
				// orm-query-exception: the row count of the guarded UPDATE reports a Journal that moved on.
				&Query::update()
					.table("run_context_journals")
					.value("extraction_outcome", episode.status())
					.and_where(Expr::col("run_id").eq(Expr::value(
						self.origin.origin_run_id.ok_or_else(|| {
							Error::Internal("Run episode has no origin Run".into())
						})?,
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
		Ok(authorized)
	}
}
