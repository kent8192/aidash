//! A Graph View edit is a person-authored message, serialized with replacement.
use super::{channels, conducted};
use crate::apps::workspaces::{access::Lease, posting, serializers::ChannelMessageInput};
use crate::{Error, Result, authorization::identity::Actor, federation::Federation};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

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
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct PostedRequest {
	pub message_id: Uuid,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub plan_review: Option<Value>,
}

pub(crate) async fn post(
	f: &Federation,
	actor: Actor,
	thread: Uuid,
	key: Uuid,
	edit: EditRequest,
) -> Result<PostedRequest> {
	let posted = crate::apps::execution::models::subnode_journal::batch::retry(async || {
		let mut lease = Lease::begin_message_create(&f.store, actor.clone(), thread).await?;
		let result = post_locked(f, &mut lease, thread, key, &edit).await;
		lease.finish(result).await
	})
	.await?;
	f.notify.notify_waiters();
	Ok(posted)
}

async fn post_locked(
	f: &Federation,
	lease: &mut Lease,
	thread: Uuid,
	key: Uuid,
	edit: &EditRequest,
) -> Result<PostedRequest> {
	aidash_domain::nonempty(&edit.reason, "reason")?;
	let document = serde_json::to_string(&edit.document)?;
	if document.len() > aidash_domain::topology::MAX_DOCUMENT_BYTES {
		return Err(Error::Invalid("Topology document exceeds 256 KiB.".into()));
	}
	if conducted::closed(lease.tx(), thread).await? {
		return Err(Error::Conflict("The Thread is closed.".into()));
	}
	let (run, _) = channels::root_execution(lease, thread)
		.await?
		.filter(|(r, _)| r.agent_id == aidash_domain::tool::conductor::ID)
		.ok_or(Error::Forbidden)?;
	if edit.task_plan {
		use crate::authorization::execution::conductor::plan;
		if let Some(withdraw) = edit.document.get("withdraw") {
			let id: Uuid = serde_json::from_value(withdraw.clone())?;
			plan::withdraw(lease.access_mut(), thread, id).await?;
			return Ok(PostedRequest {
				message_id: id,
				plan_review: Some(json!({"status":"withdrawn"})),
			});
		}
		let sender = lease.access_mut().identity.subject.clone();
		let review = plan::propose(
			lease.access_mut(),
			thread,
			key,
			&sender,
			run.id,
			edit.document.clone(),
			&edit.reason,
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
		let limit = f.run_message_limit(&run).await?;
		crate::apps::execution::models::RunInput::admit_channel_message(
			&mut **lease.tx(),
			f.config.deployment.as_str(),
			&run,
			&message.message,
			(false, false),
			limit,
		)
		.await?;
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
	let content = format!(
		"The person edited the team in the Graph View and sent it to you.\n\nRevision they started from: {revision}\nWhat they changed:\n{}\n{changes}\nThe structure they want:\n{document}\nTheir reason: {}\nWhat the editor's check found: {findings}",
		edit.summary, edit.reason
	);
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
		let limit = f.run_message_limit(&run).await?;
		crate::apps::execution::models::RunInput::admit_channel_message(
			&mut **lease.tx(),
			f.config.deployment.as_str(),
			&run,
			&message.message,
			(false, false),
			limit,
		)
		.await?;
		f.store
			.event(
				lease.tx(),
				Some(thread),
				"topology.requested",
				json!({"message_id":message.message.id,"summary":edit.summary,"reason":edit.reason,"expected_revision":revision,"document":edit.document,"changes":edit.changes}),
			)
			.await?;
	}
	Ok(PostedRequest {
		message_id: message.message.id,
		plan_review: None,
	})
}

/// Restrict a person's confirmation to the exact proposal, Card and base revision.
/// A Participant request or another writer's edit still takes the ordinary approval path.
pub(crate) async fn confirmed(
	access: &mut crate::authorization::access::Access,
	run: &aidash_domain::RunMetadata,
	input: &Value,
) -> Result<bool> {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let Some(request) = input["request"]
		.as_str()
		.and_then(|s| s.parse::<Uuid>().ok())
	else {
		return Ok(false);
	};
	let Some(text) = input["document"].as_str() else {
		return Ok(false);
	};
	let Ok(document) = aidash_domain::topology::decode(text) else {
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
	// A Participant asks for a structural change. It needs the requester when it
	// adds another kind of Participant or widens a Thread's writers; a change
	// that only removes or rearranges existing authority proceeds to the team
	// check. Tools and Secrets live on the Registry definition, so the
	// document's authority is its Participant kinds and its writing rights.
	// `request_message` already proved the message belongs to this Card.
	if message.run_id.is_some() {
		let Some(saved) =
			crate::authorization::execution::conductor::saved(access, run.thread_id).await?
		else {
			return Ok(false);
		};
		return Ok(!adds_authority(&saved.document, &document));
	}
	if message.thread_id != run.thread_id || message.sender != access.identity.subject {
		return Ok(false);
	}
	let data: Option<Value> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("data"))
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
			.and_where(Expr::col("kind").eq("topology.requested"))
			.and_where(Expr::cust("data ->> 'message_id'").eq(request.to_string()))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	let Some(data) = data else {
		return Ok(false);
	};
	if data["expected_revision"].as_i64() != Some(input["revision"].as_i64().unwrap_or(0)) {
		return Ok(false);
	}
	let Ok(proposed) =
		serde_json::from_value::<aidash_domain::topology::Topology>(data["document"].clone())
	else {
		return Ok(false);
	};
	Ok(serde_json::to_value(proposed)? == serde_json::to_value(document)?)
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
