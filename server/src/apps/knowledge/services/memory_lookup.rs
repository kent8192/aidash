//! ADR 0217. Local calls own independent transactions, including in a Tool
//! Batch. A Remote Grant is served and journaled only by its Home.
use crate::apps::{
	identity::{
		models::AuthorizationThread, repositories::execution_settings, services::execution,
	},
	knowledge::repositories::memory_lookup::{self as db, Reader},
};
use crate::{Error, Result, authorization::access::Access, store::Store};
use aidash_domain::{
	Run,
	memory::{
		documents::{MemoryScope, PersonalOwner},
		ere::Ere,
		lookup::{Data, Entry, Hit, Lookup, PAGE, Page, SCAN, Scope},
	},
	nodes::{NodeAddress, NodeName},
	registry::bindings::{AgentBindings, BindingSnapshot},
	tool::preinstalled::MemoryGroup,
};
use chrono::{DateTime, Utc};
use serde_json::json;
use std::time::Instant;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

pub(crate) mod l0;

/// Live check covering both Tenant `disabled_preinstalled_tools` and Agent
/// `remove_default` exclusions for Internal Preinstalled `Memory Lookup`
/// (which also gates L0 auto-injection and optional `Memory Semantic Search`).
pub(crate) async fn lookup_disabled(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	snapshot: Option<&BindingSnapshot>,
) -> Result<bool> {
	let disabled = execution_settings::get(tx, tenant)
		.await?
		.disabled_preinstalled_tools;
	if MemoryGroup::Lookup.disabled(&disabled, &[]) {
		return Ok(true);
	}
	if let Some(snapshot) = snapshot
		&& let Some(agent) = snapshot
			.definitions
			.iter()
			.find(|d| d.identity == snapshot.agent)
	{
		let config: AgentBindings = serde_json::from_value(agent.definition.config.clone())?;
		if config.memory_lookup_disabled(&disabled) {
			return Ok(true);
		}
	}
	Ok(false)
}

pub(crate) async fn local(
	store: &Store,
	run: &Run,
	request: Lookup,
	ere: Option<Ere>,
) -> Result<Data> {
	let mut access = execution::access_for_run(store, &run.metadata(), true)
		.await?
		.ok_or(Error::Forbidden)?;
	let result = async {
		execution::memory_run_check(&mut access, &run.metadata()).await?;
		if lookup_disabled(
			&mut **access.tx,
			&access.identity.tenant,
			run.context.binding_snapshot.as_deref(),
		)
		.await?
		{
			return Err(Error::Forbidden);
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
			request,
			ere,
		)
		.await
	}
	.await;
	access.finish(result).await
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
	.ok_or(Error::Forbidden)?;
	Ok(match current.duty_id {
		// A Duty keeps its own Thread across handover (ADR 0142) and gets a
		// fresh Thread UUID on replacement (ADR 0145), even when individual
		// invocations open separate Card Threads (ADR 0173).
		Some(duty_id) => {
			let duty_thread = db::duty_thread_id(&mut **access.tx, &account.tenant, duty_id)
				.await?
				.ok_or(Error::Forbidden)?;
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
		participant: bank.participant.ok_or(Error::Forbidden)?.to_string(),
	})
}
pub(crate) async fn remote(
	store: &Store,
	access: &mut Access,
	grant: Uuid,
	request: Lookup,
	ere: Option<Ere>,
) -> Result<Data> {
	let mut lease = crate::semantic::service::Lease::Inherited(access);
	let binding = super::remote_memory::tools::binding(store, &mut lease, grant).await?;
	let bank = binding.write_bank();
	if !binding
		.read_banks()
		.iter()
		.any(|source| source.bank == *bank)
	{
		return Err(Error::Forbidden);
	}
	for action in ["memory.read", "memory.disclose"] {
		crate::apps::knowledge::repositories::units::authorize(&mut lease, bank, action).await?;
	}
	let home = NodeAddress::parse(&bank.home)?;
	execute(
		access,
		Reader::Grant(grant),
		&home.node,
		Some(participant(bank)?),
		request,
		ere,
	)
	.await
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
	let tenant = access.identity.tenant.clone();
	let recovery = access.tx.try_native_mut()?.pool().memory_recovery();
	for (scope, id, revision, sources) in db::reads(&mut **access.tx, &tenant, reader).await? {
		if !scope_allowed(access, reader, remote, &scope).await?
			|| !db::active(
				&mut **access.tx,
				&tenant,
				&scope,
				id,
				revision,
				!sources.is_empty(),
			)
			.await? || !db::authorized(
			&mut **access.tx,
			&tenant,
			&access.subjects,
			&scope,
			&sources,
			recovery.as_deref(),
		)
		.await?
		{
			return Ok(false);
		}
	}
	Ok(true)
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

pub(crate) async fn execute(
	access: &mut Access,
	reader: Reader,
	node: &NodeName,
	personal: Option<PersonalOwner>,
	mut request: Lookup,
	ere: Option<Ere>,
) -> Result<Data> {
	let tenant = access.identity.tenant.clone();
	let disabled = execution_settings::get(&mut **access.tx, &tenant)
		.await?
		.disabled_preinstalled_tools;
	if MemoryGroup::Lookup.disabled(&disabled, &[]) {
		return Err(Error::Forbidden);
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
				return Err(Error::Forbidden);
			}
			MemoryScope::Node(target)
		}
		(Scope::Personal, _) => MemoryScope::Personal(personal.ok_or(Error::Forbidden)?),
	};
	let mut terms = Vec::new();
	let mut expanded = None;
	let (cursor, limit) = match &mut request {
		Lookup::Read(_) => (None, 1),
		Lookup::List(p) => (p.cursor.take(), PAGE),
		Lookup::Grep(p) => {
			if p.regex != ere.is_some() {
				return Err(Error::Forbidden);
			}
			if !p.regex {
				let term = normalize(&p.query, p.case_sensitive);
				let (synonyms, query) = db::glossary(&mut **access.tx, &tenant, &term).await?;
				terms.push(term);
				terms.extend(
					synonyms
						.iter()
						.filter(|v| !v.is_empty())
						.map(|v| normalize(v, p.case_sensitive)),
				);
				expanded = query;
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
		let (time, id, tag): (DateTime<Utc>, Uuid, String) = serde_json::from_str(&encoded)?;
		if fingerprint(time, id) != tag || time > Utc::now() {
			return Err(Error::Forbidden);
		}
		(time, Some(id))
	} else {
		(Utc::now(), None)
	};
	let recovery = access.tx.try_native_mut()?.pool().memory_recovery();
	let tx = &mut **access.tx;
	let docs = db::candidates(
		tx,
		&tenant,
		&scope,
		&request,
		generation,
		after,
		expanded.as_deref(),
	)
	.await?;
	let mut entries = Vec::new();
	let mut hits = Vec::new();
	let mut remaining = SCAN.max_total_scanned_bytes;
	let mut truncated = false;
	let mut last = None;
	let start = Instant::now();
	for (index, doc) in docs.iter().enumerate() {
		if entries.len() + hits.len() >= limit || index == SCAN.max_documents {
			truncated = true;
			break;
		}
		let revision = match &request {
			Lookup::Read(p) => p.revision.unwrap_or(doc.revision),
			_ => doc.revision,
		};
		let sources = db::provenance(tx, &tenant, doc.id, revision).await?;
		if !db::authorized(
			tx,
			&tenant,
			&access.subjects,
			&scope,
			&sources,
			recovery.as_deref(),
		)
		.await?
		{
			last = Some(doc.id);
			continue;
		}
		match &request {
			Lookup::Read(p) => {
				let body = db::body(tx, &tenant, doc, revision).await?;
				let range = p.range(&body, revision).ok_or(Error::Forbidden)?;
				db::record(tx, &tenant, reader, doc.id, revision, &scope, &sources).await?;
				return Ok(Data::Read(range));
			}
			Lookup::List(_) => entries.push(Entry {
				path: doc.path.clone(),
				title: doc.title.clone(),
				revision,
			}),
			Lookup::Grep(p) => {
				if ere.is_some() {
					if doc.bytes > remaining || start.elapsed() >= SCAN.max_scan_duration {
						truncated = true;
						break;
					}
					remaining -= doc.bytes;
				}
				let body = db::body(tx, &tenant, doc, revision).await?;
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
				hits.push(hit);
			}
		}
		db::record(tx, &tenant, reader, doc.id, revision, &scope, &sources).await?;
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
		Lookup::Read(_) => Err(Error::Forbidden),
	}
}
