//! Host-owned opt-in Episode Promotion and deterministic Unshare service (ADR 0242).
use crate::{
	Error, Result,
	apps::{
		identity::repositories::approval_preferences::is_person,
		knowledge::repositories::{memory_documents::phase2, memory_promotion as repo},
	},
	authorization::{access::Access, identity::Actor},
	store::Store,
};
use aidash_domain::{
	identity::tenant_administration::{NODE_ADMINISTER, NODE_USE, configurator_administrator},
	memory::{
		documents::MemoryScope,
		promotion::{
			PromotionBlockReason, PromotionSource, PromotionTarget, format_blocked_error,
			validate_episode_markdown,
		},
	},
	nodes::NodeName,
	policy::SubjectKind,
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PromotionPreviewRequest {
	pub source: PromotionSource,
	#[serde(default)]
	pub target: PromotionTarget,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PromotionPreview {
	pub source: PromotionSource,
	pub source_id: Uuid,
	pub source_revision: i64,
	pub target: PromotionTarget,
	pub target_node: Option<NodeName>,
	pub title: String,
	pub markdown: String,
	pub topic: String,
	pub phase1_ready: bool,
	pub promotable: bool,
	pub blocked_reasons: Vec<PromotionBlockReason>,
	pub blocked_messages: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PromoteRequest {
	pub source: PromotionSource,
	#[serde(default)]
	pub target: PromotionTarget,
	pub title: Option<String>,
	pub markdown: String,
	pub topic: Option<String>,
	pub expected_source_revision: Option<i64>,
	pub idempotency_key: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PromotionResult {
	pub grant_id: Uuid,
	pub source_id: Uuid,
	pub source_revision: i64,
	pub document_id: Option<Uuid>,
	pub virtual_path: String,
	pub topic: String,
	pub target: PromotionTarget,
	pub target_node: Option<NodeName>,
	pub granted_by: String,
	pub granted_at: DateTime<Utc>,
	pub reused: bool,
	pub synthesized_topics: usize,
	pub synthesis_status: &'static str,
}

#[derive(Debug, Deserialize, JsonSchema, Default)]
pub(crate) struct ListGrantsQuery {
	pub thread_id: Option<Uuid>,
	pub run_id: Option<Uuid>,
	#[serde(default)]
	pub include_revoked: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SharingGrantView {
	pub grant_id: Uuid,
	pub source_id: Uuid,
	pub source_revision: i64,
	pub source_kind: Option<String>,
	pub origin_run_id: Option<Uuid>,
	pub thread_id: Option<Uuid>,
	pub scope_kind: String,
	pub node: Option<String>,
	pub document_id: Option<Uuid>,
	pub title: Option<String>,
	pub granted_by: String,
	pub granted_at: DateTime<Utc>,
	pub revoked_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct GrantListResponse {
	pub grants: Vec<SharingGrantView>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct UnshareResult {
	pub grant_id: Uuid,
	pub source_id: Uuid,
	pub source_revision: i64,
	pub scope_kind: String,
	pub node: Option<String>,
	pub revoked_at: DateTime<Utc>,
	pub rebuilt_topics: usize,
	pub rebuild_status: &'static str,
}

fn require_person(actor: Actor) -> Result<crate::authorization::identity::SubjectIdentity> {
	match actor {
		Actor::Subject(person) => Ok(person),
		_ => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		)),
	}
}

async fn authorize_target(
	access: &mut Access,
	store: &Store,
	target_scope: &MemoryScope,
) -> Result<()> {
	match target_scope {
		MemoryScope::Node(node) => {
			let resource = access
				.node_resource(node)
				.await
				.map_err(|error| match error {
					Error::NotFound(_) => {
						Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible)
					}
					other => other,
				})?;
			access.require(&resource, NODE_USE).await?;
			Ok(())
		}
		MemoryScope::Tenant => {
			if configurator_administrator(
				&access.snapshot.bundle,
				&access.identity.subject,
				store.deployment.as_str(),
			) {
				Ok(())
			} else {
				Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				))
			}
		}
		MemoryScope::Personal(_) => Err(Error::Invalid(
			"episode promotion target must be node or tenant".into(),
		)),
	}
}

async fn authorize_grant_action(
	access: &mut Access,
	store: &Store,
	grant_by: &str,
	scope_kind: &str,
	node: Option<&str>,
) -> Result<bool> {
	if grant_by == access.identity.subject {
		return Ok(true);
	}
	if configurator_administrator(
		&access.snapshot.bundle,
		&access.identity.subject,
		store.deployment.as_str(),
	) {
		return Ok(true);
	}
	if scope_kind == "node"
		&& let Some(node_str) = node
		&& let Ok(name) = NodeName::parse(node_str)
		&& let Ok(resource) = access.node_resource(&name).await
	{
		return access.decide(&resource, NODE_ADMINISTER).await;
	}
	Ok(false)
}

async fn collect_all_blocks(
	access: &mut Access,
	ctx: &repo::SourceContext,
	target_scope: &MemoryScope,
) -> Result<(
	BTreeSet<PromotionBlockReason>,
	aidash_domain::memory::synthesis::Sources,
)> {
	let mut blocks = ctx.thread_blocks.clone();
	if ctx.other_people_blocked {
		let resource = access.thread(ctx.thread_resource_id).await?;
		let subject = access.identity.subject.clone();
		let other_people = access.snapshot.bundle.subjects.iter().any(|(id, person)| {
			id != &subject
				&& person.enabled
				&& person.kind == SubjectKind::User
				&& access
					.snapshot
					.bundle
					.evaluate(&access.evaluation(id, &resource, "thread.read"))
					.allowed
		});
		if other_people {
			blocks.insert(PromotionBlockReason::SharedOrMultiPartyThread);
		}
	}
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	// Check live Thread access for restricted Personal sources (rank 1560)
	// before inspect_run_dependencies locks memory_documents / memory_sources.
	let source_ids = {
		let tx = access.tx.native_mut();
		repo::collect_run_source_ids(tx, &tenant, ctx.run.id, ctx.canonical_source_id).await?
	};
	let mut live = super::memory_lookup::live::LiveSources::default();
	live.check_ids(access, source_ids).await?;
	if live.lost().contains(&ctx.canonical_source_id) {
		blocks.insert(PromotionBlockReason::SourceRevokedOrRestricted);
	}
	let tx = access.tx.native_mut();
	let dep = repo::inspect_run_dependencies(
		tx,
		&tenant,
		&subject,
		ctx.thread_id,
		ctx.run.id,
		target_scope,
		live.lost(),
	)
	.await?;
	blocks.extend(dep.blocked_reasons);
	Ok((blocks, dep.inherited_provenance))
}

pub(crate) async fn preview(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: Actor,
	thread_id: Uuid,
	input: PromotionPreviewRequest,
) -> Result<PromotionPreview> {
	let person = require_person(actor)?;
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		Access::open(&opening, store, &person).await
	})
	.await?;
	let result = async {
		if !is_person(&access.snapshot.bundle, &access.identity.subject) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		access.require_thread(thread_id, "thread.read").await?;
		let tenant = access.identity.tenant.clone();
		let subject = access.identity.subject.clone();
		let ctx = {
			let tx = access.tx.native_mut();
			repo::load_source_context(tx, &tenant, &subject, thread_id, input.source).await?
		};
		if !access.run_visible(ctx.run.metadata()).await? {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		let target_scope = input.target.resolve_scope(&ctx.node);
		authorize_target(&mut access, store, &target_scope).await?;
		let (blocks, _) = collect_all_blocks(&mut access, &ctx, &target_scope).await?;
		let target_node = match &target_scope {
			MemoryScope::Node(n) => Some(n.clone()),
			_ => None,
		};
		let blocked_reasons: Vec<PromotionBlockReason> = blocks.into_iter().collect();
		let blocked_messages: Vec<String> = blocked_reasons
			.iter()
			.map(|r| r.message().to_owned())
			.collect();
		Ok(PromotionPreview {
			source: input.source,
			source_id: ctx.canonical_source_id,
			source_revision: ctx.source_revision,
			target: input.target,
			target_node,
			title: ctx.candidate_title,
			markdown: ctx.candidate_markdown,
			topic: ctx.topic_domain,
			phase1_ready: ctx.existing_episode.is_some(),
			promotable: blocked_reasons.is_empty(),
			blocked_reasons,
			blocked_messages,
		})
	}
	.await;
	access.finish(result).await
}

pub(crate) async fn promote(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: Actor,
	thread_id: Uuid,
	input: PromoteRequest,
) -> Result<PromotionResult> {
	let person = require_person(actor)?;
	let (title, markdown) = validate_episode_markdown(input.title.as_deref(), &input.markdown)?;
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		Access::open(&opening, store, &person).await
	})
	.await?;
	let tenant = access.identity.tenant.clone();
	let result = async {
		if !is_person(&access.snapshot.bundle, &access.identity.subject) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		access.require_thread(thread_id, "thread.read").await?;
		let subject = access.identity.subject.clone();
		let ctx = {
			let tx = access.tx.native_mut();
			repo::load_source_context(tx, &tenant, &subject, thread_id, input.source).await?
		};
		if !access.run_visible(ctx.run.metadata()).await? {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		let target_scope = input.target.resolve_scope(&ctx.node);
		authorize_target(&mut access, store, &target_scope).await?;
		// Host Non-Escalation Guard (ADR 0242 P0): unconditionally reject on any
		// restricted/cross-scope/unverifiable read dependency. No confirmation bypass.
		let (blocks, inherited) = collect_all_blocks(&mut access, &ctx, &target_scope).await?;
		if !blocks.is_empty() {
			return Err(Error::Invalid(format_blocked_error(&blocks)));
		}
		let domain = input
			.topic
			.as_deref()
			.map(str::trim)
			.filter(|s| !s.is_empty() && s.len() <= 256)
			.unwrap_or(&title);
		let outcome = {
			let tx = access.tx.native_mut();
			repo::write_promotion(
				tx,
				repo::PromotionWrite {
					tenant: &tenant,
					actor_subject: &subject,
					ctx: &ctx,
					target_scope: &target_scope,
					title: &title,
					markdown: &markdown,
					topic_domain: domain,
					inherited_provenance: &inherited,
					idempotency_key: input.idempotency_key.as_deref(),
					expected_source_revision: input.expected_source_revision,
				},
			)
			.await?
		};
		let target_node = match &target_scope {
			MemoryScope::Node(n) => Some(n.clone()),
			_ => None,
		};
		Ok((outcome, target_node))
	}
	.await;
	let (outcome, target_node) = access.finish(result).await?;
	let (synthesized_topics, synthesis_status) = match phase2::sweep_tenant(
		outside,
		&store.pool,
		&tenant,
	)
	.await
	{
		Ok(count) => (count, "completed"),
		Err(error) => {
			tracing::warn!(%error, %tenant, grant_id = %outcome.grant.id, "deferred Phase 2 synthesis after Episode Promotion");
			(0, "scheduled")
		}
	};
	Ok(PromotionResult {
		grant_id: outcome.grant.id,
		source_id: outcome.grant.source_id,
		source_revision: outcome.grant.source_revision,
		document_id: outcome.document_id,
		virtual_path: outcome.virtual_path,
		topic: outcome.topic,
		target: input.target,
		target_node,
		granted_by: outcome.grant.granted_by,
		granted_at: outcome.grant.granted_at,
		reused: outcome.reused,
		synthesized_topics,
		synthesis_status,
	})
}

pub(crate) async fn list_grants(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: Actor,
	query: ListGrantsQuery,
) -> Result<GrantListResponse> {
	let person = require_person(actor)?;
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		Access::open(&opening, store, &person).await
	})
	.await?;
	let result = async {
		if !is_person(&access.snapshot.bundle, &access.identity.subject) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let tenant = access.identity.tenant.clone();
		let rows = {
			let tx = access.tx.native_mut();
			repo::list_grants(
				tx,
				&tenant,
				query.thread_id,
				query.run_id,
				query.include_revoked,
			)
			.await?
		};
		let mut grants = Vec::new();
		for item in rows {
			let allowed = authorize_grant_action(
				&mut access,
				store,
				&item.grant.granted_by,
				&item.grant.scope_kind,
				item.grant.node.as_deref(),
			)
			.await?;
			if !allowed {
				continue;
			}
			grants.push(SharingGrantView {
				grant_id: item.grant.id,
				source_id: item.grant.source_id,
				source_revision: item.grant.source_revision,
				source_kind: item.source_kind,
				origin_run_id: item.origin_run_id,
				thread_id: item.thread_id,
				scope_kind: item.grant.scope_kind,
				node: item.grant.node,
				document_id: item.document_id,
				title: item.title,
				granted_by: item.grant.granted_by,
				granted_at: item.grant.granted_at,
				revoked_at: item.grant.revoked_at,
			});
		}
		Ok(GrantListResponse { grants })
	}
	.await;
	access.finish(result).await
}

pub(crate) async fn unshare(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: Actor,
	grant_id: Uuid,
) -> Result<UnshareResult> {
	let person = require_person(actor)?;
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		Access::open(&opening, store, &person).await
	})
	.await?;
	let tenant = access.identity.tenant.clone();
	let result = async {
		if !is_person(&access.snapshot.bundle, &access.identity.subject) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let grant = {
			let tx = access.tx.native_mut();
			repo::load_grant_for_update(tx, &tenant, grant_id).await?
		};
		let allowed = authorize_grant_action(
			&mut access,
			store,
			&grant.granted_by,
			&grant.scope_kind,
			grant.node.as_deref(),
		)
		.await?;
		if !allowed {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let revoked_at = {
			let tx = access.tx.native_mut();
			repo::unshare_in_tx(tx, &tenant, &grant).await?
		};
		Ok((grant, revoked_at))
	}
	.await;
	let (grant, revoked_at) = access.finish(result).await?;
	let (rebuilt_topics, rebuild_status) =
		match phase2::sweep_tenant(outside, &store.pool, &tenant).await {
			Ok(count) => (count, "completed"),
			Err(error) => {
				tracing::warn!(%error, %tenant, %grant_id, "deferred parallel topic rebuild after Unshare");
				(0, "scheduled")
			}
		};
	Ok(UnshareResult {
		grant_id: grant.id,
		source_id: grant.source_id,
		source_revision: grant.source_revision,
		scope_kind: grant.scope_kind,
		node: grant.node,
		revoked_at,
		rebuilt_topics,
		rebuild_status,
	})
}

#[cfg(test)]
mod tests;
