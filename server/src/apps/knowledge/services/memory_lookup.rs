//! ADR 0241. Local calls own independent transactions, including in a Tool
//! Batch. A Remote Grant is served and journaled only by its Home.
use crate::apps::{
	identity::{
		models::AuthorizationThread, repositories::execution_settings, services::execution,
	},
	knowledge::repositories::{
		memory_lookup::{self as db, Reader},
		recovery::object_store::with_step_memo,
	},
};
use crate::{Error, Result, authorization::access::Access, store::Store};
use aidash_domain::{
	Run,
	forbidden::ForbiddenReason,
	memory::{
		documents::{MemoryScope, PersonalOwner},
		ere::Ere,
		lookup::{Data, Entry, Hit, Lookup, PAGE, PAGE_OUTPUT_BYTES, Page, SCAN, Scope},
	},
	nodes::{NodeAddress, NodeName},
	registry::bindings::{AgentBindings, BindingSnapshot, QualifiedRef},
	tool::KnowledgeRefusal,
	tool::preinstalled::MemoryGroup,
};
use chrono::{DateTime, Utc};
use serde_json::json;
use std::time::Instant;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

pub(crate) mod l0;
pub(crate) mod live;

/// The same switches for document reads and L0 injection. The default Conductor
/// removes the legacy recall names and still reads the shared scopes (ADR 0241).
pub(crate) async fn document_lookup_disabled(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	snapshot: Option<&BindingSnapshot>,
) -> Result<bool> {
	let (disabled, agent) = switches(tx, tenant, snapshot).await?;
	Ok(MemoryGroup::Lookup.disabled(&disabled, &[])
		|| agent.is_some_and(|(agent, config)| config.excludes_document_lookup(agent)))
}

async fn switches<'a>(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	snapshot: Option<&'a BindingSnapshot>,
) -> Result<(Vec<String>, Option<(&'a QualifiedRef, AgentBindings)>)> {
	let disabled = execution_settings::get(tx, tenant)
		.await?
		.disabled_preinstalled_tools;
	let agent = match snapshot.and_then(|snapshot| {
		snapshot
			.definitions
			.iter()
			.find(|d| d.identity == snapshot.agent)
	}) {
		Some(entry) => Some((
			&entry.identity,
			AgentBindings::from_stored(entry.definition.config.clone())?,
		)),
		None => None,
	};
	Ok((disabled, agent))
}

pub(crate) async fn local(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: &Run,
	request: Lookup,
	ere: Option<Ere>,
) -> Result<Data> {
	with_step_memo(async {
		let mut access =
			execution::required_access_for_run(outside, store, &run.metadata(), true).await?;
		let result = async {
			execution::memory_run_check(&mut access, &run.metadata()).await?;
			let tenant = access.identity.tenant.clone();
			if document_lookup_disabled(
				&mut **access.tx,
				&tenant,
				run.context.binding_snapshot.as_deref(),
			)
			.await?
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			let personal = if request.target().0 == Scope::Personal {
				Some(owner(&mut access, run.thread_id).await?)
			} else {
				None
			};
			execute(
				&mut access,
				Reader::Run(run.id),
				&run.node,
				personal,
				true,
				request,
				ere,
			)
			.await
		}
		.await;
		access.finish(result).await
	})
	.await
}

async fn owner(access: &mut Access, thread: Uuid) -> Result<PersonalOwner> {
	let account = &access.identity;
	let current = AuthorizationThread::owner_in(
		&mut **access.tx,
		thread,
		&account.tenant,
		true,
		Some(&account.subject),
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	Ok(match current.duty_id {
		// A Duty keeps its own Thread across handover (ADR 0142) and gets a
		// fresh Thread UUID on replacement (ADR 0145), even when individual
		// invocations open separate Card Threads (ADR 0173).
		Some(duty_id) => {
			let duty_thread = db::duty_thread_id(&mut **access.tx, &account.tenant, duty_id)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
			PersonalOwner::Duty {
				duty_id,
				thread_generation: PersonalOwner::duty_thread_generation(duty_thread),
			}
		}
		None => PersonalOwner::Subject(account.subject.clone()),
	})
}

fn participant(bank: &aidash_domain::memory::Bank) -> Result<PersonalOwner> {
	Ok(PersonalOwner::RemoteParticipant {
		home_node: bank.home.clone(),
		participant: bank
			.participant
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			))?
			.to_string(),
	})
}
pub(crate) async fn remote(
	store: &Store,
	access: &mut Access,
	grant: Uuid,
	request: Lookup,
	ere: Option<Ere>,
) -> Result<Data> {
	with_step_memo(async {
		let mut lease = crate::semantic::service::Lease::Inherited(access);
		let binding = super::remote_memory::tools::binding(store, &mut lease, grant).await?;
		let bank = binding.write_bank();
		if !binding
			.read_banks()
			.iter()
			.any(|source| source.bank == *bank)
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
		for action in ["memory.read", "memory.disclose"] {
			crate::apps::knowledge::repositories::units::authorize(&mut lease, bank, action)
				.await?;
		}
		let home = NodeAddress::parse(&bank.home)?;
		execute(
			access,
			Reader::Grant(grant),
			&home.node,
			Some(participant(bank)?),
			reads_shared(&binding),
			request,
			ere,
		)
		.await
	})
	.await
}

/// Whether a grant may read what its Home shares. Its own participant bank gives
/// no authority over that.
fn reads_shared(binding: &aidash_domain::semantic::remote::NativeBinding) -> bool {
	binding
		.read_banks()
		.iter()
		.any(|source| source.bank.participant.is_none())
}

async fn node_allowed(access: &mut Access, node: &NodeName) -> Result<bool> {
	let resource = match access.node_resource(node).await {
		Ok(r) => r,
		Err(Error::NotFound(_)) => return Ok(false),
		Err(e) => return Err(e),
	};
	access
		.decide(
			&resource,
			aidash_domain::identity::tenant_administration::NODE_USE,
		)
		.await
}

pub(crate) async fn scope_allowed(
	access: &mut Access,
	reader: Reader,
	remote: Option<&aidash_domain::memory::Bank>,
	scope: &MemoryScope,
) -> Result<bool> {
	let tenant = access.identity.tenant.clone();
	Ok(match scope {
		MemoryScope::Tenant => true,
		MemoryScope::Node(node) => node_allowed(access, node).await?,
		MemoryScope::Personal(owner_key) => match (owner_key, remote) {
			(_, Some(bank)) => participant(bank)? == *owner_key,
			(PersonalOwner::Subject(subject), None) => {
				matches!(reader, Reader::Run(_)) && subject == &access.identity.subject
			}
			(PersonalOwner::Duty { .. }, None) => {
				let Some(run) = access.read_run else {
					return Ok(false);
				};
				let thread = db::run_thread(&mut **access.tx, &tenant, run).await?;
				owner(access, thread).await? == *owner_key
			}
			_ => false,
		},
	})
}

pub(crate) async fn visible(
	access: &mut Access,
	reader: Reader,
	remote: Option<&aidash_domain::memory::Bank>,
) -> Result<bool> {
	with_step_memo(async {
		let tenant = access.identity.tenant.clone();
		let reads = db::reads(&mut **access.tx, &tenant, reader).await?;
		let mut refs = Vec::new();
		for (scope, id, revision, sources) in &reads {
			let recorded = !sources.is_empty();
			if !scope_allowed(access, reader, remote, scope).await?
				|| !db::active(&mut **access.tx, &tenant, scope, *id, *revision, recorded).await?
			{
				return Ok(false);
			}
			refs.extend(sources.iter().copied());
		}
		let authority = live::LiveSources::default()
			.authority(access, &refs)
			.await?;
		Ok(reads.iter().all(|(scope, _, _, sources)| {
			authority.permits(&access.subjects, Some(scope), sources)
		}))
	})
	.await
}

fn normalize(s: &str, sensitive: bool) -> String {
	let normalized: String = s.nfkc().collect();
	if sensitive {
		normalized
	} else {
		normalized.to_lowercase()
	}
}

fn literal(body: &str, terms: &[String], sensitive: bool) -> Option<Hit> {
	body.split('\n').enumerate().find_map(|(index, line)| {
		let text = normalize(line, sensitive);
		terms.iter().any(|term| text.contains(term)).then(|| Hit {
			path: String::new(),
			revision: 0,
			from_line: index + 1,
			through_line: index + 1,
			snippet: line.chars().take(256).collect(),
		})
	})
}

/// Serialized bytes kept free for the cursor and the names around the items.
const PAGE_ENVELOPE_BYTES: usize = 512;

/// Take the serialized size of `item` and its separator from the page. An item
/// that no longer fits starts the next page. The first one always fits.
fn fits(item: &impl serde::Serialize, room: &mut usize, first: bool) -> Result<bool> {
	let bytes = serde_json::to_vec(item)?.len() + 1;
	if bytes > *room && !first {
		return Ok(false);
	}
	*room = room.saturating_sub(bytes);
	Ok(true)
}

pub(crate) async fn execute(
	access: &mut Access,
	reader: Reader,
	node: &NodeName,
	personal: Option<PersonalOwner>,
	shared: bool,
	mut request: Lookup,
	ere: Option<Ere>,
) -> Result<Data> {
	let tenant = access.identity.tenant.clone();
	let disabled = execution_settings::get(&mut **access.tx, &tenant)
		.await?
		.disabled_preinstalled_tools;
	if MemoryGroup::Lookup.disabled(&disabled, &[]) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	if !shared && request.target().0 != Scope::Personal {
		return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
	}
	let scope = match request.target() {
		(Scope::Tenant, _) => MemoryScope::Tenant,
		(Scope::Node, requested) => {
			let target = match requested {
				Some(value) => aidash_domain::nodes::DeploymentId::parse(&access.node_id)?
					.parse_tool_node(value)?,
				None => node.clone(),
			};
			if !node_allowed(access, &target).await? {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				));
			}
			MemoryScope::Node(target)
		}
		(Scope::Personal, _) => MemoryScope::Personal(personal.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		))?),
	};
	let mut terms = Vec::new();
	let mut patterns = Vec::new();
	let (cursor, limit) = match &mut request {
		Lookup::Read(_) => (None, 1),
		Lookup::List(p) => (p.cursor.take(), PAGE),
		Lookup::Grep(p) => {
			if p.regex != ere.is_some() {
				return Err(Error::Internal(
					"memory grep pattern was not compiled".into(),
				));
			}
			if !p.regex {
				let term = normalize(&p.query, p.case_sensitive);
				let synonyms = db::glossary(&mut **access.tx, &tenant, &term).await?;
				terms.push(term);
				terms.extend(
					synonyms
						.iter()
						.filter(|v| !v.is_empty())
						.map(|v| normalize(v, p.case_sensitive))
						.take(31),
				);
				if !p.query.is_empty() {
					patterns.push(p.query.clone());
				}
				for candidate in terms.iter().chain(synonyms.iter()) {
					if !candidate.is_empty() && !patterns.contains(candidate) && patterns.len() < 32
					{
						patterns.push(candidate.clone());
					}
				}
			}
			(p.cursor.take(), p.limit.unwrap_or(PAGE))
		}
	};
	// The cursor carries no path, subject, term or document text. It is a
	// position, never authority. Changes after the watermark wait for a new scan.
	let fingerprint = |time: DateTime<Utc>, id: Uuid| {
		aidash_domain::registry::rules::digest(&json!([
			"memory-id-asc-v1",
			tenant,
			node,
			scope,
			request,
			terms,
			time,
			id
		]))
	};
	let (generation, after) = if let Some(encoded) = cursor {
		let (time, id, tag): (DateTime<Utc>, Uuid, String) = serde_json::from_str(&encoded)
			.map_err(|_| Error::ToolRefused(KnowledgeRefusal::MemoryCursorInvalid.boxed()))?;
		if fingerprint(time, id) != tag || time > Utc::now() {
			return Err(Error::ToolRefused(
				KnowledgeRefusal::MemoryCursorInvalid.boxed(),
			));
		}
		(time, Some(id))
	} else {
		(Utc::now(), None)
	};
	let docs = db::candidates(
		&mut **access.tx,
		&tenant,
		&scope,
		&request,
		generation,
		after,
		&patterns,
	)
	.await?;
	let mut entries = Vec::new();
	let mut hits = Vec::new();
	let mut remaining = SCAN.max_total_scanned_bytes;
	let mut truncated = false;
	let mut last = None;
	// The rest of the page holds the cursor and the field names around the items.
	let mut room = PAGE_OUTPUT_BYTES - PAGE_ENVELOPE_BYTES;
	let start = Instant::now();
	let revision_of = |doc: &db::Document| match &request {
		Lookup::Read(p) => p.revision.unwrap_or(doc.revision),
		_ => doc.revision,
	};
	let revisions: Vec<_> = docs
		.iter()
		.take(SCAN.max_documents)
		.map(|doc| (doc.id, revision_of(doc)))
		.collect();
	let mut live = live::LiveSources::default();
	let rows = db::provenance_entries(&mut **access.tx, &tenant, &revisions).await?;
	live.check(access, rows.into_values().flatten().map(|(_, r)| r))
		.await?;
	for (index, doc) in docs.iter().enumerate() {
		if entries.len() + hits.len() >= limit || index == SCAN.max_documents {
			truncated = true;
			break;
		}
		let revision = revision_of(doc);
		// Another transaction may publish the next revision between any two
		// statements here. Its body must not pass on the check of the sources
		// that it did not have yet, so only a revision known now is readable.
		if revision > doc.revision {
			last = Some(doc.id);
			continue;
		}
		let sources = db::provenance(&mut **access.tx, &tenant, doc.id, revision).await?;
		let authority = live.authority(access, &sources).await?;
		if !authority.permits(&access.subjects, Some(&scope), &sources) {
			last = Some(doc.id);
			continue;
		}
		match &request {
			Lookup::Read(p) => {
				let body = db::body(&mut **access.tx, &tenant, doc, revision).await?;
				let range = p.range(&body, revision).ok_or_else(|| {
					Error::ToolRefused(KnowledgeRefusal::MemoryReadRangeOutside.boxed())
				})?;
				db::record(
					&mut **access.tx,
					&tenant,
					reader,
					doc.id,
					revision,
					&scope,
					&sources,
				)
				.await?;
				return Ok(Data::Read(range));
			}
			Lookup::List(_) => {
				let entry = Entry {
					path: doc.path.clone(),
					title: doc.title.clone(),
					revision,
				};
				if !fits(&entry, &mut room, entries.is_empty())? {
					truncated = true;
					break;
				}
				entries.push(entry);
			}
			Lookup::Grep(p) => {
				if ere.is_some() {
					if doc.bytes > remaining || start.elapsed() >= SCAN.max_scan_duration {
						truncated = true;
						break;
					}
					remaining -= doc.bytes;
				}
				let body = db::body(&mut **access.tx, &tenant, doc, revision).await?;
				let hit = if let Some(matcher) = &ere {
					let scan = matcher.scan_since([body.as_str()], start);
					if scan.truncated {
						truncated = true;
						break;
					}
					scan.hits.first().map(|hit| Hit {
						path: doc.path.clone(),
						revision,
						from_line: hit.from_line,
						through_line: hit.through_line,
						snippet: hit.snippet.chars().take(256).collect(),
					})
				} else {
					literal(&body, &terms, p.case_sensitive).map(|hit| Hit {
						path: doc.path.clone(),
						revision,
						..hit
					})
				};
				let Some(hit) = hit else {
					last = Some(doc.id);
					continue;
				};
				if !fits(&hit, &mut room, hits.is_empty())? {
					truncated = true;
					break;
				}
				hits.push(hit);
			}
		}
		db::record(
			&mut **access.tx,
			&tenant,
			reader,
			doc.id,
			revision,
			&scope,
			&sources,
		)
		.await?;
		last = Some(doc.id);
	}
	let cursor = last
		.filter(|_| truncated)
		.map(|id| json!([generation, id, fingerprint(generation, id)]).to_string());
	match request {
		Lookup::List(_) => Ok(Data::List(Page {
			entries,
			cursor,
			truncated,
		})),
		Lookup::Grep(_) => Ok(Data::Grep(Page {
			entries: hits,
			cursor,
			truncated,
		})),
		Lookup::Read(_) => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		)),
	}
}
