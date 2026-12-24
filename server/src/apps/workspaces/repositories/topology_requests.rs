//! A Graph View edit is a person-authored message, serialized with replacement.
use super::{channels, conducted};
use crate::apps::workspaces::{access::Lease, posting, serializers::ChannelMessageInput};
use crate::{
	Error, Result,
	authorization::{access::Access, identity::Actor},
	federation::Federation,
};
use aidash_domain::coordination::migration::MigrationRefusal;
use aidash_domain::{
	policy::SubjectKind,
	topology::migration::{Mode, Plan},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, QueryStatementBuilder,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const MIGRATION_MODE_EVENT_KIND: &str = "topology.migration_mode";
pub(super) const PROPOSED_MIGRATION_MARKER: &str = "\nProposed migration:\n";

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditChange {
	path: String,
	#[serde(
		default,
		deserialize_with = "present_value",
		skip_serializing_if = "Option::is_none"
	)]
	before: Option<Value>,
	#[serde(
		default,
		deserialize_with = "present_value",
		skip_serializing_if = "Option::is_none"
	)]
	after: Option<Value>,
}

fn present_value<'de, D: serde::Deserializer<'de>>(
	source: D,
) -> std::result::Result<Option<Value>, D::Error> {
	Value::deserialize(source).map(Some)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditRequest {
	expected_revision: i64,
	#[serde(default)]
	task_plan: bool,
	document: Value,
	changes: Vec<EditChange>,
	reason: String,
	summary: String,
	#[serde(default)]
	migration: Option<Plan>,
	#[serde(default)]
	migration_mode: Option<Mode>,
	#[serde(default)]
	approve_migration: bool,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct PostedRequest {
	pub message_id: Uuid,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub plan_review: Option<Value>,
}

pub(crate) async fn post(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	actor: Actor,
	thread: Uuid,
	key: Uuid,
	edit: EditRequest,
) -> Result<PostedRequest> {
	let posted = crate::apps::execution::models::subnode_journal::batch::retry!(outside; async {
		Lease::scoped_message_create(outside, &f.store, actor.clone(), thread, async |lease| {
			post_locked(f, lease, thread, key, &edit).await
		})
		.await
	})
	.await?;
	f.notify.notify_waiters();
	Ok(posted)
}

async fn post_locked(
	f: &Federation,
	lease: &mut Lease<'_>,
	thread: Uuid,
	key: Uuid,
	edit: &EditRequest,
) -> Result<PostedRequest> {
	aidash_domain::nonempty(&edit.reason, "reason")?;
	let document = serde_json::to_string(&edit.document)?;
	if document.len() > aidash_domain::topology::MAX_DOCUMENT_BYTES {
		return Err(Error::Invalid("Topology document exceeds 256 KiB.".into()));
	}
	use crate::authorization::execution::conductor::requests;
	// The Card's head comes before the Conductor's Run row, which
	// `root_execution` and the admission below take, and before the Conductor
	// or its ending state is read (ADR 0240 §6, invariants 1 & 4). A wait
	// being saved holds the head and then wants that same Run row.
	requests::lock(&mut **lease.tx(), thread)
		.await?
		.ok_or_else(|| Error::Conflict("The Card is closed or unavailable.".into()))?;
	if conducted::closed(lease.tx(), thread).await? {
		return Err(Error::Conflict("The Thread is closed.".into()));
	}
	let (run, _) = channels::root_execution(lease, thread)
		.await?
		.filter(|(r, _)| r.agent_id == aidash_domain::tool::conductor::ID)
		.ok_or(Error::Conflict("this Thread has no Conductor Run".into()))?;
	authorize_migration_controls(lease.access_mut(), thread, edit).await?;
	// An admitted Graph View edit opens a Conductor Request under the
	// contract (ADR 0240 §1).
	let admission = format!("graph-view:{key}");
	let conductor = requests::contract(&f.store, &mut **lease.tx(), thread).await?;
	if let Some(conductor) = &conductor {
		requests::refuse_if_ending(&mut **lease.tx(), conductor).await?;
	}
	let contract = conductor.is_some();
	if edit.task_plan {
		use crate::authorization::execution::conductor::plan;
		if let Some(withdraw) = edit.document.get("withdraw") {
			let id: Uuid = serde_json::from_value(withdraw.clone())?;
			plan::withdraw(lease.access_mut(), &f.store, thread, id).await?;
			return Ok(PostedRequest {
				message_id: id,
				plan_review: Some(json!({"status":"withdrawn"})),
			});
		}
		let sender = lease.access_mut().identity.subject.clone();
		let request = contract.then(|| {
			aidash_domain::conductor_request::ConductorRequestId::mint(thread, &admission)
		});
		// A conflicting edit stays an unadmitted Draft without a Message and
		// opens no request until it is admitted for review.
		let review = plan::propose(
			lease.access_mut(),
			thread,
			key,
			&sender,
			run.id,
			edit.document.clone(),
			&edit.reason,
			request,
			plan::ProposalConflict::Draft,
		)
		.await?;
		if review["status"] != "reviewing" {
			return Ok(PostedRequest {
				message_id: key,
				plan_review: Some(review),
			});
		}
		let text = format!(
			"Task Plan proposal {key} from the Graph View. Read task_plan_read to review it.\n\n{}",
			edit.reason
		);
		let (message, _) = posting::post(
			&f.store,
			Some(f),
			lease,
			thread,
			ChannelMessageInput {
				content: text,
				idempotency_key: key,
				attachment_ids: vec![],
				file_versions: vec![],
			},
		)
		.await?;
		let limit = f.message_limit_in(&mut **lease.tx(), &run).await?;
		crate::apps::execution::models::RunInput::admit_channel_message(
			&mut **lease.tx(),
			f.config.deployment.as_str(),
			&run,
			&message.message,
			(false, false),
			limit,
		)
		.await?;
		if review["request_id"].is_string() {
			open_person_request(
				f,
				lease,
				thread,
				&admission,
				message.message.id,
				Some(key),
				&edit.reason,
			)
			.await?;
		}
		return Ok(PostedRequest {
			message_id: message.message.id,
			plan_review: Some(review),
		});
	}
	let revision = crate::authorization::execution::conductor::saved(lease.access_mut(), thread)
		.await?
		.map_or(0, |s| s.revision);
	if edit.expected_revision != revision {
		return Err(Error::Conflict("The Topology revision changed.".into()));
	}
	let changes = edit
		.changes
		.iter()
		.map(serde_json::to_string)
		.collect::<std::result::Result<Vec<_>, _>>()?
		.join("\n");
	let tenant = lease.access_mut().identity.tenant.clone();
	let max_rounds = crate::apps::identity::repositories::execution_settings::topology_max_rounds(
		lease.tx(),
		&tenant,
	)
	.await? as u64;
	let support = aidash_domain::topology::Support {
		max_rounds,
		..crate::authorization::execution::conductor::SUPPORTED
	};
	let violations = aidash_domain::topology::parse(&document, &support).err();
	let findings = violations
		.map(|v| serde_json::to_string(&v))
		.transpose()?
		.unwrap_or_else(|| "nothing".into());
	let mut content = format!(
		"The person edited the team in the Graph View and sent it to you.\n\nRevision they started from: {revision}\nWhat they changed:\n{}\n{changes}\nThe structure they want:\n{document}\nTheir reason: {}\nWhat the editor's check found: {findings}",
		edit.summary, edit.reason
	);
	if let Some(mode) = edit.migration_mode {
		content.push_str(&format!(
			"\nMigration mode: {}",
			serde_json::to_string(&mode)?
		));
	}
	if edit.approve_migration {
		content.push_str("\nMigration approved: true");
	}
	if let Some(plan) = &edit.migration {
		content.push_str(&format!(
			"{PROPOSED_MIGRATION_MARKER}{}",
			serde_json::to_string(plan)?
		));
	}
	let (message, inserted) = posting::post(
		&f.store,
		Some(f),
		lease,
		thread,
		ChannelMessageInput {
			content,
			idempotency_key: key,
			attachment_ids: vec![],
			file_versions: vec![],
		},
	)
	.await?;
	if inserted {
		// The Card selects its own Conductor. Writing here does not grant this
		// person permission to message a Run of their choosing or see its inputs.
		let limit = f.message_limit_in(&mut **lease.tx(), &run).await?;
		crate::apps::execution::models::RunInput::admit_topology_request(
			&mut **lease.tx(),
			f.config.deployment.as_str(),
			&run,
			&message.message,
			limit,
		)
		.await?;
		if contract {
			open_person_request(
				f,
				lease,
				thread,
				&admission,
				message.message.id,
				None,
				&edit.reason,
			)
			.await?;
		}
		// Events come last in the transaction (ADR 0240 §6, invariant 5).
		let sender = lease.sender();
		record_topology_request_events(
			&f.store,
			lease.tx(),
			thread,
			&sender,
			message.message.id,
			revision,
			edit,
		)
		.await?;
	}
	Ok(PostedRequest {
		message_id: message.message.id,
		plan_review: None,
	})
}

/// Open the Conductor Request of an admitted Graph View edit: a person's
/// Topology Request, linked to its Task Plan proposal when it is one.
async fn open_person_request(
	f: &Federation,
	lease: &mut Lease<'_>,
	card: Uuid,
	admission: &str,
	message: Uuid,
	proposal: Option<Uuid>,
	reason: &str,
) -> Result<()> {
	use crate::authorization::execution::conductor::requests;
	use aidash_domain::conductor_request::{
		ConductorRequestKind, LedgerCommand, OpenRequest, RequestOrigin,
	};
	let mut ledger = requests::lock(&mut **lease.tx(), card)
		.await?
		.ok_or_else(|| Error::Conflict("The Card is closed or unavailable.".into()))?;
	requests::decide(
		&f.store,
		&mut **lease.tx(),
		&mut ledger,
		LedgerCommand::Open(OpenRequest {
			admission_key: admission.into(),
			kind: ConductorRequestKind::TopologyRequest,
			origin: RequestOrigin::Person { message },
			proposal,
			text: reason.into(),
			journal: None,
		}),
		None,
		None,
	)
	.await?;
	Ok(())
}

async fn authorize_migration_controls(
	access: &mut Access,
	thread: Uuid,
	edit: &EditRequest,
) -> Result<()> {
	if edit.task_plan {
		if edit.migration.is_some() || edit.migration_mode.is_some() || edit.approve_migration {
			return Err(Error::Invalid(
				"Migration fields apply only to Topology edits.".into(),
			));
		}
		return Ok(());
	}
	if edit.migration_mode.is_some() || edit.approve_migration {
		super::topology::require_hold_person(access).await?;
		let card = access.thread(thread).await?;
		if card.attributes["owner"].as_str() != Some(access.identity.subject.as_str()) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
	}
	if let Some(plan) = &edit.migration {
		if serde_json::to_vec(plan)?.len() > aidash_domain::topology::MAX_DOCUMENT_BYTES {
			return Err(Error::Invalid("Topology migration exceeds 256 KiB.".into()));
		}
		if edit.approve_migration
			&& plan
				.mappings
				.iter()
				.any(|mapping| mapping.select_holder.is_some())
		{
			return Err(Error::Invalid(
				"Resolve select_holder to concrete piece IDs before approving a migration.".into(),
			));
		}
	}
	Ok(())
}

async fn record_topology_request_events(
	store: &crate::store::Store,
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
	sender: &str,
	message_id: Uuid,
	revision: i64,
	edit: &EditRequest,
) -> Result<()> {
	if let Some(mode) = edit.migration_mode {
		store
			.event(
				tx,
				Some(thread),
				MIGRATION_MODE_EVENT_KIND,
				json!({
					"mode": mode,
					"by": sender,
					"message_id": message_id,
				}),
			)
			.await?;
	}
	let mut requested = json!({
		"message_id": message_id,
		"summary": edit.summary,
		"reason": edit.reason,
		"expected_revision": revision,
		"document": edit.document,
		"changes": edit.changes,
	});
	if let Some(plan) = &edit.migration {
		requested["migration"] = serde_json::to_value(plan)?;
	}
	if let Some(mode) = edit.migration_mode {
		requested["migration_mode"] = serde_json::to_value(mode)?;
	}
	if edit.approve_migration {
		requested["approve_migration"] = json!(true);
	}
	store
		.event(tx, Some(thread), "topology.requested", requested)
		.await?;
	Ok(())
}

/// Read the latest durable requester-chosen migration mode up to `sequence`.
pub(crate) async fn migration_mode_at(
	access: &mut Access,
	thread: Uuid,
	sequence: Option<i64>,
) -> Result<Mode> {
	let mut query =
		crate::apps::execution::models::event_records::readable(&mut **access.tx).await?;
	query
		.column(Alias::new("data"))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
		.and_where(Expr::col("kind").eq(MIGRATION_MODE_EVENT_KIND));
	if let Some(seq) = sequence {
		query.and_where(Expr::col("sequence").lte(seq));
	}
	query
		.order_by("sequence", Order::Desc)
		.order_by("ordinal", Order::Desc)
		.limit(1);
	let data: Option<Value> =
		crate::database::native::query_scalar(&query.to_string(PostgresQueryBuilder))
			.scalar_optional(&mut **access.tx)
			.await?;
	let Some(data) = data else {
		return Ok(Mode::default());
	};
	Ok(serde_json::from_value(data["mode"].clone())?)
}

/// Read the durable requester-chosen migration mode for a Card.
pub(crate) async fn migration_mode(access: &mut Access, thread: Uuid) -> Result<Mode> {
	migration_mode_at(access, thread, None).await
}

fn from_is_previous(input: &Value) -> bool {
	match input.get("from") {
		None | Some(Value::Null) => true,
		Some(Value::String(value)) => value == "previous",
		Some(_) => false,
	}
}

fn is_user_subject(access: &Access, subject: &str) -> bool {
	access
		.snapshot
		.bundle
		.subjects
		.get(subject)
		.is_some_and(|entry| entry.kind == SubjectKind::User)
}

async fn requested_event_data(
	access: &mut Access,
	thread: Uuid,
	request: Uuid,
) -> Result<Option<Value>> {
	crate::database::native::query_scalar(
		&crate::apps::execution::models::event_records::readable(&mut **access.tx)
			.await?
			.column(Alias::new("data"))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("kind").eq("topology.requested"))
			.and_where(Expr::cust("data ->> 'message_id'").eq(request.to_string()))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await
}

fn parse_plan_value(value: Option<&Value>) -> std::result::Result<Option<Plan>, ()> {
	let Some(value) = value.filter(|v| !v.is_null()) else {
		return Ok(None);
	};
	serde_json::from_value(value.clone())
		.map(Some)
		.map_err(|_| ())
}

/// Verify explicit person approval of the exact Card, revision, Topology
/// document, and migration mappings (rejecting Participant requests and
/// `from: "fresh"`).
pub(crate) async fn migration_approved(
	access: &mut Access,
	run: &aidash_domain::RunMetadata,
	input: &Value,
) -> Result<bool> {
	if !from_is_previous(input) {
		return Ok(false);
	}
	let Some(request) = input
		.get("request")
		.and_then(Value::as_str)
		.and_then(|s| s.parse::<Uuid>().ok())
	else {
		return Ok(false);
	};
	let Some(text) = input.get("document").and_then(Value::as_str) else {
		return Ok(false);
	};
	let Ok(document) = aidash_domain::topology::decode(text) else {
		return Ok(false);
	};
	let Some(input_revision) = input.get("revision").and_then(Value::as_i64) else {
		return Ok(false);
	};
	let Ok(input_plan) = parse_plan_value(input.get("migration")) else {
		return Ok(false);
	};
	let Some(message) = crate::authorization::execution::conductor::teams::request_message(
		access,
		run.thread_id,
		request,
	)
	.await?
	else {
		return Ok(false);
	};
	if message.run_id.is_some()
		|| message.thread_id != run.thread_id
		|| message.sender != access.identity.subject
		|| !is_user_subject(access, &message.sender)
	{
		return Ok(false);
	}
	let Some(data) = requested_event_data(access, run.thread_id, request).await? else {
		return Ok(false);
	};
	if data["approve_migration"].as_bool() != Some(true) {
		return Ok(false);
	}
	if data["expected_revision"].as_i64() != Some(input_revision) {
		return Ok(false);
	}
	let Ok(proposed_doc) =
		serde_json::from_value::<aidash_domain::topology::Topology>(data["document"].clone())
	else {
		return Ok(false);
	};
	if serde_json::to_value(proposed_doc)? != serde_json::to_value(document)? {
		return Ok(false);
	}
	let Ok(proposed_plan) = parse_plan_value(data.get("migration")) else {
		return Ok(false);
	};
	let proposed_mappings = proposed_plan.map(|plan| plan.mappings).unwrap_or_default();
	let input_mappings = input_plan.map(|plan| plan.mappings).unwrap_or_default();
	if proposed_mappings
		.iter()
		.any(|mapping| mapping.select_holder.is_some())
		|| input_mappings
			.iter()
			.any(|mapping| mapping.select_holder.is_some())
	{
		return Ok(false);
	}
	Ok(proposed_mappings == input_mappings)
}

/// Prevent the Conductor from dropping or altering explicit mappings proposed by
/// a person in Graph View.
pub(crate) async fn require_proposed_mappings(
	access: &mut Access,
	run: &aidash_domain::RunMetadata,
	input: &Value,
) -> Result<()> {
	let Some(request) = input
		.get("request")
		.and_then(Value::as_str)
		.and_then(|s| s.parse::<Uuid>().ok())
	else {
		return Ok(());
	};
	let Some(message) = crate::authorization::execution::conductor::teams::request_message(
		access,
		run.thread_id,
		request,
	)
	.await?
	else {
		return Ok(());
	};
	if message.run_id.is_some() || message.thread_id != run.thread_id {
		return Ok(());
	}
	let Some(data) = requested_event_data(access, run.thread_id, request).await? else {
		return Ok(());
	};
	let Ok(Some(mut proposed)) = parse_plan_value(data.get("migration")) else {
		return Ok(());
	};
	if proposed.mappings.is_empty() {
		return Ok(());
	}
	if !from_is_previous(input) {
		return Err(Error::ToolRefused(
			MigrationRefusal::FreshWithMappings.refused(),
		));
	}
	let actual = parse_plan_value(input.get("migration"))
		.map_err(|()| Error::ToolRefused(MigrationRefusal::PlanInvalid.refused()))?
		.ok_or_else(|| Error::ToolRefused(MigrationRefusal::MappingsNotPreserved.refused()))?;
	if proposed
		.mappings
		.iter()
		.any(|mapping| mapping.select_holder.is_some())
	{
		let saved = crate::authorization::execution::conductor::saved(access, run.thread_id)
			.await?
			.ok_or_else(|| Error::ToolRefused(MigrationRefusal::WithoutTopology.refused()))?;
		let pieces = saved.runtime.work.pieces();
		for mapping in &mut proposed.mappings {
			if let Some(holder) = mapping.select_holder.take() {
				if !mapping.sources.is_empty() {
					return Err(Error::ToolRefused(
						MigrationRefusal::SourcesOrHolder.refused(),
					));
				}
				mapping.sources = pieces
					.iter()
					.filter(|piece| piece.holder == holder)
					.map(|piece| piece.id.clone())
					.collect();
			}
		}
	}
	if proposed
		.mappings
		.iter()
		.any(|mapping| !actual.mappings.contains(mapping))
	{
		return Err(Error::ToolRefused(
			MigrationRefusal::MappingsNotPreserved.refused(),
		));
	}
	Ok(())
}

/// Restrict a person's confirmation to the exact proposal, Card and base revision.
/// A Participant request or another writer's edit still takes the ordinary approval path.
pub(crate) async fn confirmed(
	access: &mut Access,
	run: &aidash_domain::RunMetadata,
	input: &Value,
) -> Result<bool> {
	if !from_is_previous(input) {
		return Ok(false);
	}
	let Some(text) = input["document"].as_str() else {
		return Ok(false);
	};
	let Ok(document) = aidash_domain::topology::decode(text) else {
		return Ok(false);
	};
	let Ok(input_plan) = parse_plan_value(input.get("migration")) else {
		return Ok(false);
	};
	// A self-initiated change must stay within existing authority. The host
	// still checks every receiving Run before handing over the selected work.
	if input["request"].is_null() {
		let Some(plan) = input_plan else {
			return Ok(false);
		};
		let Some(saved) =
			crate::authorization::execution::conductor::saved(access, run.thread_id).await?
		else {
			return Ok(false);
		};
		if let Some(prior) = saved.migration_signature(&plan.id) {
			return Ok(prior == crate::registry::digest(input));
		}
		return Ok(input["revision"].as_i64() == Some(saved.revision)
			&& !plan.requires_approval(migration_mode(access, run.thread_id).await?)
			&& !adds_authority(&saved.document, &document));
	}
	let Some(request) = input["request"]
		.as_str()
		.and_then(|s| s.parse::<Uuid>().ok())
	else {
		return Ok(false);
	};
	let Some(message) = crate::authorization::execution::conductor::teams::request_message(
		access,
		run.thread_id,
		request,
	)
	.await?
	else {
		return Ok(false);
	};
	let saved = crate::authorization::execution::conductor::saved(access, run.thread_id).await?;
	let mode = migration_mode(access, run.thread_id).await?;
	let same_document = match &saved {
		Some(old) => serde_json::to_value(&old.document)? == serde_json::to_value(&document)?,
		None => false,
	};
	let requires_migration_approval = match &input_plan {
		Some(plan) => plan.requires_approval(mode),
		None => mode != Mode::Automatic && !same_document,
	};
	// A Participant asks for a structural change. It needs the requester when it
	// adds another kind of Participant, widens a Thread's writers, proposes
	// migration mappings, or changes a mode-gated Topology; a change that only
	// removes or rearranges existing authority proceeds to the team check.
	if message.run_id.is_some() {
		let Some(saved) = saved else {
			return Ok(false);
		};
		if input_plan.is_some() {
			return Ok(false);
		}
		return Ok(!adds_authority(&saved.document, &document) && !requires_migration_approval);
	}
	if message.thread_id != run.thread_id
		|| message.sender != access.identity.subject
		|| !is_user_subject(access, &message.sender)
	{
		return Ok(false);
	}
	let Some(data) = requested_event_data(access, run.thread_id, request).await? else {
		return Ok(false);
	};
	if data["expected_revision"].as_i64()
		!= Some(input.get("revision").and_then(Value::as_i64).unwrap_or(0))
	{
		return Ok(false);
	}
	let Ok(proposed) =
		serde_json::from_value::<aidash_domain::topology::Topology>(data["document"].clone())
	else {
		return Ok(false);
	};
	if serde_json::to_value(proposed)? != serde_json::to_value(&document)? {
		return Ok(false);
	}
	if requires_migration_approval {
		return migration_approved(access, run, input).await;
	}
	if let Ok(Some(proposed_plan)) = parse_plan_value(data.get("migration"))
		&& !proposed_plan.mappings.is_empty()
	{
		return Ok(require_proposed_mappings(access, run, input).await.is_ok());
	}
	if input_plan
		.as_ref()
		.is_some_and(|plan| !plan.mappings.is_empty())
		&& saved
			.as_ref()
			.is_none_or(|old| adds_authority(&old.document, &document))
	{
		return Ok(false);
	}
	Ok(true)
}

fn adds_authority(
	old: &aidash_domain::topology::Topology,
	new: &aidash_domain::topology::Topology,
) -> bool {
	use aidash_domain::topology::{Participant, ParticipantKind};
	// A writer added to a Thread is a new writing right, exactly like another
	// kind of Participant seat: the requester approves it (ADR 0193).
	if !aidash_domain::topology::team::widened_writers(old, new).is_empty() {
		return true;
	}
	new.participants.iter().any(|participant| {
		matches!(
			participant.kind(),
			ParticipantKind::Node | ParticipantKind::ExternalAgent | ParticipantKind::Person
		) && !old
			.participants
			.iter()
			.any(|previous| match (previous, participant) {
				(
					Participant::Node {
						id, node, agent, ..
					},
					Participant::Node {
						id: next,
						node: target,
						agent: next_agent,
						..
					},
				) => id == next && node == target && agent == next_agent,
				(
					Participant::ExternalAgent {
						id, external_agent, ..
					},
					Participant::ExternalAgent {
						id: next,
						external_agent: target,
						..
					},
				) => id == next && external_agent == target,
				// A seat that names another person asks someone else, which is
				// the same widening as naming another Node.
				(
					Participant::Person { id, person, .. },
					Participant::Person {
						id: next,
						person: target,
						..
					},
				) => id == next && person == target,
				_ => previous.id() == participant.id() && previous.kind() == participant.kind(),
			})
	})
}

#[cfg(test)]
mod tests {
	use super::{
		super::topology::test_fixtures::{FixtureEnv, doc_agents},
		*,
	};
	use crate::database::fixture::AccessFixture as _;
	use crate::{
		apps::execution::test_database::{DatabaseFuture, database},
		authorization::identity::SubjectIdentity,
		database::native,
	};
	use aidash_domain::topology::migration::{PieceRef, Record as MigrationRecord};
	use reinhardt::query::Query;
	use rstest::rstest;

	fn sample_move_plan(id: &str, source: &str, holder: &str) -> Value {
		json!({
			"id": id,
			"reason": "Balance load",
			"evidence": "Queue backed up",
			"mappings": [{
				"sources": [source],
				"destinations": [{"holder": holder, "instruction": "Continue"}]
			}]
		})
	}

	fn sample_retire_plan(id: &str, source: &str) -> Value {
		json!({
			"id": id,
			"reason": "Drop obsolete work",
			"evidence": "Superseded",
			"mappings": [{
				"sources": [source],
				"destinations": [],
				"retire_reason": "No longer needed"
			}]
		})
	}

	#[test]
	fn edit_request_parses_migration_fields_and_rejects_unknown_fields() {
		let parsed: EditRequest = serde_json::from_value(json!({
			"expected_revision": 1,
			"document": {"participants": []},
			"changes": [],
			"reason": "Move piece",
			"summary": "Reassign",
			"migration": sample_move_plan("m1", "p1", "b"),
			"migration_mode": "approval_required",
			"approve_migration": true
		}))
		.unwrap();
		assert_eq!(parsed.migration_mode, Some(Mode::ApprovalRequired));
		assert!(parsed.approve_migration);
		assert_eq!(parsed.migration.as_ref().unwrap().id, "m1");

		let err = serde_json::from_value::<EditRequest>(json!({
			"expected_revision": 1,
			"document": {},
			"changes": [],
			"reason": "r",
			"summary": "s",
			"unexpected": true
		}))
		.err()
		.unwrap();
		assert!(err.to_string().contains("unknown field"));
	}

	#[test]
	fn adds_authority_detects_new_external_or_widened_seats_only() {
		let base = aidash_domain::topology::decode(&doc_agents(&["a"], false).to_string()).unwrap();
		let same_kind =
			aidash_domain::topology::decode(&doc_agents(&["a", "b"], false).to_string()).unwrap();
		let with_node =
			aidash_domain::topology::decode(&doc_agents(&["a", "b"], true).to_string()).unwrap();
		let with_person = aidash_domain::topology::decode(
			&json!({
				"participants": [
					{"id": "a", "agent": "writer@1.0.0", "why": "Works"},
					{"id": "reviewer", "person": "bob", "why": "Approves"}
				],
				"threads": [],
				"entry_points": ["a"],
				"exit_points": ["a"],
				"why_entry_exit": "Flow"
			})
			.to_string(),
		)
		.unwrap();
		let narrow_writers = aidash_domain::topology::decode(
			&json!({
				"participants": [
					{"id": "a", "agent": "writer@1.0.0", "why": "Works"},
					{"id": "b", "agent": "writer@1.0.0", "why": "Works"}
				],
				"threads": [{
					"id": "t1",
					"participants": ["a", "b"],
					"writers": ["a"],
					"ask": [],
					"pass": [],
					"why": "Collab"
				}],
				"entry_points": ["a"],
				"exit_points": ["b"],
				"why_entry_exit": "Flow"
			})
			.to_string(),
		)
		.unwrap();
		let wide_writers = aidash_domain::topology::decode(
			&json!({
				"participants": [
					{"id": "a", "agent": "writer@1.0.0", "why": "Works"},
					{"id": "b", "agent": "writer@1.0.0", "why": "Works"}
				],
				"threads": [{
					"id": "t1",
					"participants": ["a", "b"],
					"writers": ["a", "b"],
					"ask": [],
					"pass": [],
					"why": "Collab"
				}],
				"entry_points": ["a"],
				"exit_points": ["b"],
				"why_entry_exit": "Flow"
			})
			.to_string(),
		)
		.unwrap();

		assert!(!adds_authority(&base, &same_kind));
		assert!(adds_authority(&base, &with_node));
		assert!(adds_authority(&base, &with_person));
		assert!(adds_authority(&narrow_writers, &wide_writers));
		assert!(!adds_authority(&wide_writers, &narrow_writers));
	}

	#[rstest]
	#[tokio::test]
	async fn human_permissions_gate_migration_controls_and_persist_mode(
		#[from(database)] database: DatabaseFuture,
	) {
		let database = database.await;
		let env = FixtureEnv::new(&database, "req-mode-only").await;

		let (card_id, _) = env
			.with_tx(async |tx| Ok(env.seed_conducted_card(tx, "Mode Gate Card").await))
			.await;

		let mut alice_access = Access::begin(&env.store, &env.alice).await.unwrap();
		assert_eq!(
			migration_mode(&mut alice_access, card_id).await.unwrap(),
			Mode::Automatic
		);
		alice_access.finish(Ok::<_, Error>(())).await.unwrap();

		let mode_edit: EditRequest = serde_json::from_value(json!({
			"expected_revision": 0,
			"document": doc_agents(&["a"], false),
			"changes": [],
			"reason": "Lock structure",
			"summary": "Fixed mode",
			"migration_mode": "fixed"
		}))
		.unwrap();

		// Non-owner bob is forbidden.
		let mut bob_access = Access::begin(&env.store, &env.bob).await.unwrap();
		assert!(
			matches!(&authorize_migration_controls(&mut bob_access, card_id, &mode_edit).await, Err(error) if error.is_forbidden())
		);
		bob_access.finish(Ok::<_, Error>(())).await.unwrap();

		// Child Run credential (parent_id IS NOT NULL) is forbidden even for alice.
		let child_cred = crate::database::test_root(async |outside| {
			env.authorization
				.issue_credential(outside, &env.tenant, "alice", 3600, "fixture")
				.await
		})
		.await
		.unwrap();
		env.with_tx(async |tx| {
			native::query(
				&Query::update()
					.table(Alias::new("authorization_credentials"))
					.value(Alias::new("parent_id"), env.alice.credential_id)
					.and_where(Expr::col("id").eq(Expr::value(child_cred.credential.id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await
			.unwrap();
			Ok(())
		})
		.await;
		let child_alice = SubjectIdentity {
			http_session: None,
			credential_id: child_cred.credential.id,
			tenant: env.tenant.clone(),
			subject: "alice".into(),
		};
		let mut child_access = Access::begin(&env.store, &child_alice).await.unwrap();
		assert!(
			matches!(&authorize_migration_controls(&mut child_access, card_id, &mode_edit).await, Err(error) if error.is_forbidden())
		);
		child_access.finish(Ok::<_, Error>(())).await.unwrap();

		// Owner alice authorizes and persists mode; selector approval and mixed task_plan fail.
		let mut alice_access = Access::begin(&env.store, &env.alice).await.unwrap();
		authorize_migration_controls(&mut alice_access, card_id, &mode_edit)
			.await
			.unwrap();
		record_topology_request_events(
			&env.store,
			&mut alice_access.tx,
			card_id,
			"alice",
			Uuid::new_v4(),
			0,
			&mode_edit,
		)
		.await
		.unwrap();
		let selector_approval: EditRequest = serde_json::from_value(json!({
			"expected_revision": 1,
			"document": doc_agents(&["a"], false),
			"changes": [],
			"reason": "Approve",
			"summary": "Approve",
			"migration": {
				"id": "m1",
				"reason": "r",
				"evidence": "e",
				"mappings": [{
					"select_holder": "a",
					"destinations": [{"holder": "b", "instruction": "do"}]
				}]
			},
			"approve_migration": true
		}))
		.unwrap();
		assert!(matches!(
			authorize_migration_controls(&mut alice_access, card_id, &selector_approval).await,
			Err(Error::Invalid(_))
		));
		let task_plan_mixed: EditRequest = serde_json::from_value(json!({
			"expected_revision": 1,
			"task_plan": true,
			"document": {},
			"changes": [],
			"reason": "r",
			"summary": "s",
			"migration_mode": "automatic"
		}))
		.unwrap();
		assert!(matches!(
			authorize_migration_controls(&mut alice_access, card_id, &task_plan_mixed).await,
			Err(Error::Invalid(_))
		));
		alice_access.finish(Ok::<_, Error>(())).await.unwrap();

		let mut bob_reader = Access::begin(&env.store, &env.bob).await.unwrap();
		assert_eq!(
			migration_mode(&mut bob_reader, card_id).await.unwrap(),
			Mode::Fixed
		);
		bob_reader.finish(Ok::<_, Error>(())).await.unwrap();
	}

	#[rstest]
	#[tokio::test]
	async fn approval_specificity_enforces_person_revision_document_and_mappings(
		#[from(database)] database: DatabaseFuture,
	) {
		let database = database.await;
		let env = FixtureEnv::new(&database, "req-approval-gate").await;
		let doc_v1 = doc_agents(&["a"], false);
		let doc_v2 = doc_agents(&["a", "b"], false);
		let plan = sample_move_plan("m-approved", "piece-2-0", "b");

		let (card_id, run, approved_msg, approved_edit, unapproved_msg, participant_msg) = env
			.with_tx(async |tx| {
				let (card_id, run) = env.seed_conducted_card(tx, "Approval Gate Card").await;
				env.seed_saved_topology(tx, card_id, run.id, &doc_v1, Some("Init"))
					.await;

				let approved_msg = env
					.append_message(tx, card_id, "alice", "Approved edit", None)
					.await;
				let approved_edit: EditRequest = serde_json::from_value(json!({
					"expected_revision": 1,
					"document": doc_v2,
					"changes": [],
					"reason": "Move piece",
					"summary": "Move",
					"migration": plan,
					"approve_migration": true
				}))
				.unwrap();
				record_topology_request_events(
					&env.store,
					tx,
					card_id,
					"alice",
					approved_msg.id,
					1,
					&approved_edit,
				)
				.await
				.unwrap();

				let unapproved_msg = env
					.append_message(tx, card_id, "alice", "Proposal only", None)
					.await;
				let proposal_only: EditRequest = serde_json::from_value(json!({
					"expected_revision": 1,
					"document": doc_v2,
					"changes": [],
					"reason": "Proposal",
					"summary": "Proposal",
					"migration": approved_edit.migration,
					"approve_migration": false
				}))
				.unwrap();
				record_topology_request_events(
					&env.store,
					tx,
					card_id,
					"alice",
					unapproved_msg.id,
					1,
					&proposal_only,
				)
				.await
				.unwrap();

				let participant_msg = env
					.append_message(tx, card_id, "alice", "Participant spoof", Some(run.id))
					.await;
				env.store
					.event(
						tx,
						Some(card_id),
						"topology.requested",
						json!({
							"message_id": participant_msg.id,
							"expected_revision": 1,
							"document": doc_v2,
							"migration": approved_edit.migration,
							"approve_migration": true
						}),
					)
					.await
					.unwrap();
				Ok((
					card_id,
					run,
					approved_msg,
					approved_edit,
					unapproved_msg,
					participant_msg,
				))
			})
			.await;
		let _ = (
			card_id,
			&run,
			&approved_msg,
			&unapproved_msg,
			&participant_msg,
		);

		let valid_input = json!({
			"request": approved_msg.id,
			"revision": 1,
			"document": doc_v2.to_string(),
			"migration": approved_edit.migration
		});

		let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
		assert!(
			migration_approved(&mut access, &run, &valid_input)
				.await
				.unwrap()
		);

		for (key, value) in [
			("from", json!("fresh")),
			("request", json!(participant_msg.id)),
			("request", json!(unapproved_msg.id)),
			("revision", json!(2)),
			(
				"document",
				json!(doc_agents(&["a", "c"], false).to_string()),
			),
		] {
			let mut mutated = valid_input.clone();
			mutated[key] = value;
			assert!(
				!migration_approved(&mut access, &run, &mutated)
					.await
					.unwrap()
			);
		}
		let mut wrong_map = valid_input.clone();
		wrong_map["migration"]["mappings"][0]["destinations"][0]["holder"] = json!("a");
		assert!(
			!migration_approved(&mut access, &run, &wrong_map)
				.await
				.unwrap()
		);
		access.finish(Ok::<_, Error>(())).await.unwrap();

		// Another user's access cannot match alice's approval.
		let mut bob_access = Access::begin(&env.store, &env.bob).await.unwrap();
		assert!(
			!migration_approved(&mut bob_access, &run, &valid_input)
				.await
				.unwrap()
		);
		bob_access.finish(Ok::<_, Error>(())).await.unwrap();
	}

	#[rstest]
	#[tokio::test]
	async fn rejected_mappings_refuses_dropped_or_altered_mappings_and_resolves_selector(
		#[from(database)] database: DatabaseFuture,
	) {
		let database = database.await;
		let env = FixtureEnv::new(&database, "req-preserve-map").await;
		let doc_v1 = doc_agents(&["a"], false);
		let doc_v2 = doc_agents(&["a", "b", "c"], false);

		let (card_id, run, piece_id, msg) = env
			.with_tx(async |tx| {
				let (card_id, run) = env.seed_conducted_card(tx, "Preserve Map Card").await;
				let piece_id = env
					.seed_saved_topology(tx, card_id, run.id, &doc_v1, Some("Initial"))
					.await;

				let msg = env
					.append_message(tx, card_id, "alice", "Move a's piece to b", None)
					.await;
				let edit: EditRequest = serde_json::from_value(json!({
					"expected_revision": 1,
					"document": doc_v2,
					"changes": [],
					"reason": "Move a's work",
					"summary": "Move",
					"migration": {
						"id": "m-select",
						"reason": "Offload a",
						"evidence": "Queue",
						"mappings": [{
							"select_holder": "a",
							"destinations": [{"holder": "b", "instruction": "Take over"}]
						}]
					}
				}))
				.unwrap();
				record_topology_request_events(&env.store, tx, card_id, "alice", msg.id, 1, &edit)
					.await
					.unwrap();
				Ok((card_id, run, piece_id, msg))
			})
			.await;
		let _ = (card_id, &piece_id);

		let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
		assert!(matches!(
			require_proposed_mappings(&mut access, &run, &json!({"request": msg.id})).await,
			Err(Error::ToolRefused(_))
		));
		assert!(matches!(
			require_proposed_mappings(
				&mut access,
				&run,
				&json!({
					"request": msg.id,
					"from": "fresh",
					"migration": sample_move_plan("m-select", &piece_id, "b")
				})
			)
			.await,
			Err(Error::ToolRefused(_))
		));
		assert!(matches!(
			require_proposed_mappings(
				&mut access,
				&run,
				&json!({
					"request": msg.id,
					"migration": sample_move_plan("m-select", &piece_id, "c")
				})
			)
			.await,
			Err(Error::ToolRefused(_))
		));

		let mut selected = sample_move_plan("m-select", &piece_id, "b");
		assert!(matches!(
			require_proposed_mappings(
				&mut access,
				&run,
				&json!({"request": msg.id, "migration": selected})
			)
			.await,
			Err(Error::ToolRefused(_))
		));

		selected["mappings"][0]["destinations"][0]["instruction"] = json!("Take over");
		require_proposed_mappings(
			&mut access,
			&run,
			&json!({"request": msg.id, "migration": selected}),
		)
		.await
		.unwrap();
		access.finish(Ok::<_, Error>(())).await.unwrap();
	}

	#[rstest]
	#[tokio::test]
	async fn confirmed_enforces_mode_authority_and_self_initiated_retry(
		#[from(database)] database: DatabaseFuture,
	) {
		let database = database.await;
		let env = FixtureEnv::new(&database, "req-confirmed-guard").await;
		let doc_v1 = doc_agents(&["a"], false);
		let doc_v2 = doc_agents(&["a", "b"], false);
		let doc_with_node = doc_agents(&["a", "b"], true);
		let move_plan = sample_move_plan("m-move", "piece-2-0", "b");
		let retire_plan = sample_retire_plan("m-retire", "piece-2-0");

		let (
			card_id,
			run,
			piece_id,
			human_doc_only,
			human_approved_move,
			participant_msg,
			retry_input,
		) = env.with_tx(async |tx| {
			let (card_id, run) = env.seed_conducted_card(tx, "Confirmed Card").await;
			let piece_id = env
				.seed_saved_topology(tx, card_id, run.id, &doc_v1, Some("Initial"))
				.await;

			let human_doc_only = env
				.append_message(tx, card_id, "alice", "Add remote node", None)
				.await;
			let doc_only_edit: EditRequest = serde_json::from_value(json!({
				"expected_revision": 1,
				"document": doc_with_node,
				"changes": [],
				"reason": "Add node",
				"summary": "Add node"
			}))
			.unwrap();
			record_topology_request_events(
				&env.store,
				tx,
				card_id,
				"alice",
				human_doc_only.id,
				1,
				&doc_only_edit,
			)
			.await
			.unwrap();

			let human_approved_move = env
				.append_message(tx, card_id, "alice", "Approved move", None)
				.await;
			let approved_edit: EditRequest = serde_json::from_value(json!({
				"expected_revision": 1,
				"document": doc_v2,
				"changes": [],
				"reason": "Move",
				"summary": "Move",
				"migration": move_plan,
				"approve_migration": true
			}))
			.unwrap();
			record_topology_request_events(
				&env.store,
				tx,
				card_id,
				"alice",
				human_approved_move.id,
				1,
				&approved_edit,
			)
			.await
			.unwrap();

			let participant_msg = env
				.append_message(tx, card_id, "alice", "Participant edit", Some(run.id))
				.await;

			let retry_input = json!({
				"revision": 1,
				"document": doc_v2.to_string(),
				"migration": sample_move_plan("m-retry", &piece_id, "b")
			});
			let retry_plan: Plan =
				serde_json::from_value(retry_input["migration"].clone()).unwrap();
			env.seed_work_migrated(
				tx,
				card_id,
				2,
				&doc_v2,
				MigrationRecord {
					plan: retry_plan,
					signature: crate::registry::digest(&retry_input),
					reorganization: "reorg-1".into(),
					from_revision: 1,
					sources: vec![PieceRef {
						id: piece_id.clone(),
						holder: "a".into(),
					}],
				},
			)
			.await;
			Ok((
				card_id,
				run,
				piece_id,
				human_doc_only,
				human_approved_move,
				participant_msg,
				retry_input,
			))
		})
		.await;
		let _ = (
			card_id,
			&run,
			&piece_id,
			&human_doc_only,
			&human_approved_move,
			&participant_msg,
		);

		let mut access = Access::begin(&env.store, &env.alice).await.unwrap();

		// Request-backed checks in Automatic mode.
		assert!(
			confirmed(
				&mut access,
				&run,
				&json!({
					"request": human_doc_only.id,
					"revision": 1,
					"document": doc_with_node.to_string()
				})
			)
			.await
			.unwrap()
		);
		assert!(
			!confirmed(
				&mut access,
				&run,
				&json!({
					"request": human_doc_only.id,
					"revision": 1,
					"document": doc_with_node.to_string(),
					"migration": move_plan
				})
			)
			.await
			.unwrap()
		);
		assert!(
			!confirmed(
				&mut access,
				&run,
				&json!({
					"request": human_doc_only.id,
					"revision": 1,
					"document": doc_with_node.to_string(),
					"migration": retire_plan
				})
			)
			.await
			.unwrap()
		);
		assert!(
			!confirmed(
				&mut access,
				&run,
				&json!({
					"request": participant_msg.id,
					"revision": 1,
					"document": doc_v2.to_string(),
					"migration": move_plan
				})
			)
			.await
			.unwrap()
		);

		// Self-initiated (no request) checks in Automatic mode.
		assert!(
			!confirmed(
				&mut access,
				&run,
				&json!({"revision": 1, "document": doc_v2.to_string()})
			)
			.await
			.unwrap()
		);
		assert!(
			confirmed(
				&mut access,
				&run,
				&json!({
					"revision": 1,
					"document": doc_v2.to_string(),
					"migration": move_plan
				})
			)
			.await
			.unwrap()
		);
		assert!(
			!confirmed(
				&mut access,
				&run,
				&json!({
					"revision": 1,
					"document": doc_with_node.to_string(),
					"migration": move_plan
				})
			)
			.await
			.unwrap()
		);
		assert!(
			!confirmed(
				&mut access,
				&run,
				&json!({
					"revision": 1,
					"document": doc_v2.to_string(),
					"migration": retire_plan
				})
			)
			.await
			.unwrap()
		);
		assert!(
			!confirmed(
				&mut access,
				&run,
				&json!({
					"revision": 99,
					"document": doc_v2.to_string(),
					"migration": move_plan
				})
			)
			.await
			.unwrap()
		);

		// Mode-gated checks (ApprovalRequired): unapproved edits and new self-initiated migrations
		// are blocked, while an explicit person approval and an idempotent retry succeed.
		env.store
			.event(
				&mut access.tx,
				Some(card_id),
				MIGRATION_MODE_EVENT_KIND,
				json!({"mode": "approval_required", "by": "alice"}),
			)
			.await
			.unwrap();
		assert!(
			!confirmed(
				&mut access,
				&run,
				&json!({
					"request": human_doc_only.id,
					"revision": 1,
					"document": doc_with_node.to_string()
				})
			)
			.await
			.unwrap()
		);
		assert!(
			!confirmed(
				&mut access,
				&run,
				&json!({
					"revision": 1,
					"document": doc_v2.to_string(),
					"migration": move_plan
				})
			)
			.await
			.unwrap()
		);
		assert!(
			confirmed(
				&mut access,
				&run,
				&json!({
					"request": human_approved_move.id,
					"revision": 1,
					"document": doc_v2.to_string(),
					"migration": move_plan
				})
			)
			.await
			.unwrap()
		);
		assert!(confirmed(&mut access, &run, &retry_input).await.unwrap());
		let mut tampered_retry = retry_input.clone();
		tampered_retry["migration"]["reason"] = json!("Changed after commit");
		assert!(!confirmed(&mut access, &run, &tampered_retry).await.unwrap());

		access.finish(Ok::<_, Error>(())).await.unwrap();
	}
}
