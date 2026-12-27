//! Calls of remote Runs that a Federation tool list stopped, and the answers of the people who
//! hold the list (ADR 0139). The receiving Node's people answer for its Allowance and Block, the
//! Home's for its Request; each needs `node.federation_tools.manage` on the registration, and the
//! asked-about side is told by the Run's pause itself, never guessed.
use super::{NodeRegistrations, attributes, require_node};
use crate::apps::identity::models::{
	AdministrationActor, AdministrationEvent, TenantAdministrator,
};
use crate::apps::identity::oidc::BrowserOrigin;
use crate::apps::identity::repositories::{node_registrations as records, tool_asks as asks};
use crate::apps::identity::serializers::tool_asks::{
	ToolAskAnswerInput, ToolAskAnswered, ToolAskRecord, ToolAsks,
};
use crate::authorization::identity::Actor;
use crate::database::visibility::VisibilityEpoch;
use crate::{Error, Result};
use aidash_domain::RunControlAction;
use aidash_domain::federation::execution::admission::{Activation, RemoteExecutionControlState};
use aidash_domain::federation::tool_lists::{
	AskChoice, AskSide, FederationToolRequest, ToolPattern, answered_pattern, names_one_tool,
};
use aidash_domain::identity::tenant_administration as rules;
use aidash_domain::nodes::{NodeAddress, NodeName};
use aidash_domain::policy::{Decision, Evaluation};
use reinhardt::db::backends::TransactionExecutor;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// The most status requests one page can start. They run in parallel.
const HOME_GRANT_PAGE: usize = 25;
/// How long the receiving Node may take to say whether a Run waits, before the Home skips it.
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);

/// Which list of the registration an answer extends.
#[derive(Clone, Copy)]
enum Registered {
	/// The Home's Request.
	Request,
	/// The receiving Node's Allowance.
	Allowance,
	/// The receiving Node's Block.
	Block,
}

/// What an answer is about, found from its path id.
enum Found {
	/// A remote Run this Node hosts for the registered Home.
	Receiver(Uuid),
	Home(asks::HomeGrant),
}

/// An answer to a Run that no longer waits on the call the page showed.
fn not_waiting() -> Error {
	Error::Conflict("the remote Run does not wait for that answer".into())
}

/// Decide the administrator's `node.federation_tools.manage` on the registration under the
/// Tenant's policy lock in `tx`. Every transaction that writes an answer decides it again, as
/// `set_tool_lists` does, so a permission revoked or a Mapping disabled since the ask was
/// found stops the write. The caller audits the decision returned after its last lock
/// (ADR 0256).
async fn authorize_manage(
	administrator: &TenantAdministrator,
	tx: &mut dyn TransactionExecutor,
	(tenant, node, source): (&str, &NodeName, &NodeAddress),
) -> Result<(Evaluation, Decision)> {
	let snapshot = administrator.lock(tx, false).await?;
	let decided = administrator.authorize(
		&snapshot,
		rules::NODE_FEDERATION_TOOLS_MANAGE,
		&source.to_string(),
		attributes(node.as_str(), source),
	)?;
	require_node(tx, tenant, node).await?;
	Ok(decided)
}

/// [`authorize_manage`] and its audit, for a transaction that locks nothing more.
async fn require_manage(
	administrator: &TenantAdministrator,
	tx: &mut dyn TransactionExecutor,
	registration: (&str, &NodeName, &NodeAddress),
) -> Result<()> {
	let decided = authorize_manage(administrator, tx, registration).await?;
	administrator.append(tx, vec![decided]).await
}

fn parse_address(source_node: &str) -> Result<NodeAddress> {
	// The address holds `/` and `:`, so a client sends it percent-encoded.
	let source_node = percent_encoding::percent_decode_str(source_node)
		.decode_utf8()
		.map_err(|_| {
			Error::Invalid("a Node address is aidash://<deployment>/<node name>".into())
		})?;
	Ok(NodeAddress::parse(&source_node)?)
}

#[derive(Debug, PartialEq, Eq)]
enum AskCursor {
	Receiver(Option<asks::AskKey>),
	Home(Option<asks::AskKey>),
}

impl AskCursor {
	fn parse(cursor: Option<&str>) -> Result<Self> {
		let invalid = || Error::Invalid("invalid tool asks cursor".into());
		let parse_key = |value: &str| -> Result<asks::AskKey> {
			let (at, id) = value.split_once(',').ok_or_else(invalid)?;
			Ok((
				at.parse().map_err(|_| invalid())?,
				id.parse().map_err(|_| invalid())?,
			))
		};
		match cursor {
			None => Ok(Self::Receiver(None)),
			Some("home") => Ok(Self::Home(None)),
			Some(value) => match value.strip_prefix("receiver,") {
				Some(key) => Ok(Self::Receiver(Some(parse_key(key)?))),
				None => Ok(Self::Home(Some(parse_key(value)?))),
			},
		}
	}
}

/// Record the answer as the tenant administration audit event of a list change (decision 29).
async fn audit(
	tx: &mut dyn TransactionExecutor,
	by: &AdministrationActor,
	tenant: &str,
) -> Result<()> {
	by.record(
		tx,
		AdministrationEvent {
			action: rules::NODE_FEDERATION_TOOLS_MANAGE,
			identity: None,
			registration: None,
			mapping: None,
			tenant: Some(tenant),
			subject: None,
			invitation: None,
		},
	)
	.await
}

/// Add `pattern` to one list of the registration, as an ordinary list change: a new revision
/// and a history row.
async fn extend_registered_list(
	tx: &mut dyn TransactionExecutor,
	registration: (&str, &str, &NodeAddress),
	list: Registered,
	pattern: ToolPattern,
	actor: &str,
) -> Result<()> {
	let (tenant, node, source) = registration;
	let current = records::get(tx, tenant, node, source)
		.await?
		.ok_or_else(|| Error::Conflict("node registration revision changed".into()))?;
	let (request, allowance, block) = (
		current.tool_request.clone(),
		current.tool_allowance.clone(),
		current.tool_block.clone(),
	);
	let (request, allowance, block) = match list {
		Registered::Request => (
			FederationToolRequest {
				tools: request.tools.with(pattern)?,
				hosts: request.hosts,
			},
			allowance,
			block,
		),
		Registered::Allowance => (request, allowance.with(pattern)?, block),
		Registered::Block => (request, allowance, block.with(pattern)?),
	};
	let stored = records::update_tool_lists(
		tx,
		tenant,
		node,
		source,
		(&request, &allowance, &block),
		actor,
		current.revision,
	)
	.await?
	.ok_or_else(|| Error::Conflict("node registration revision changed".into()))?;
	records::append_history(tx, &stored).await
}

impl NodeRegistrations {
	/// The calls waiting for the people who hold the lists of the registration at `node` of
	/// `source_node`: remote Runs this Node hosts for that Home, and Remote Grants this Node issued
	/// to that receiving Node. Only holders of `node.federation_tools.manage` read them.
	pub(crate) async fn tool_asks(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		node: String,
		source_node: String,
		cursor: Option<String>,
	) -> Result<ToolAsks> {
		let node = NodeName::parse(&node)?;
		let source = parse_address(&source_node)?;
		let cursor = AskCursor::parse(cursor.as_deref())?;
		let f = self.runtime.clone();
		let (hosted, issued, next_cursor) = self
			.administrations()
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					f.store
						.pool
						.atomic_with(outside, &administrator.scope()?, async |tx| {
							require_manage(administrator, tx, (tenant.as_str(), &node, &source))
								.await?;
							let after = match cursor {
								AskCursor::Receiver(before) => {
									let (hosted, next) = asks::receiver_asks(
										tx,
										&tenant,
										node.as_str(),
										&source,
										before,
									)
									.await?;
									if let Some((at, id)) = next {
										let cursor = format!("receiver,{},{id}", at.to_rfc3339());
										return Ok((hosted, Vec::new(), Some(cursor)));
									}
									if !hosted.is_empty() {
										return Ok((hosted, Vec::new(), Some("home".to_owned())));
									}
									None
								}
								AskCursor::Home(after) => after,
							};
							let (issued, next) = asks::home_grant_page(
								tx,
								&tenant,
								node.as_str(),
								&source,
								after,
								HOME_GRANT_PAGE,
							)
							.await?;
							let next_cursor =
								next.map(|(at, id)| format!("{},{id}", at.to_rfc3339()));
							Ok((Vec::new(), issued, next_cursor))
						})
						.await
				},
			)
			.await?;
		let mut records: Vec<ToolAskRecord> = hosted
			.into_iter()
			.map(|ask| ToolAskRecord {
				side: AskSide::Receiver,
				id: ask.run,
				run_id: ask.run,
				grant_id: ask.grant_id,
				task_id: ask.task_id,
				task_title: ask.task_title,
				tool: ask.paused.tool,
				key: ask.ask.key,
				call: ask.paused.key,
				paused_since: Some(ask.paused_since),
			})
			.collect();
		// Only the receiving Node knows whether a Run waits. Check one page of
		// candidates in parallel while keeping their expiry order in the response.
		let tasks = issued
			.into_iter()
			.map(|grant| {
				let registrations = self.clone();
				let tenant = tenant.clone();
				let node = node.clone();
				let source = source.clone();
				async move {
					let activation = registrations
						.home_status(&tenant, &node, &source, grant.id)
						.await?;
					let call = activation.declinable_call?;
					// A key that names no single tool could not be answered (`answer_as_home`).
					let key = call.home_list_key.filter(|key| names_one_tool(key))?;
					Some(ToolAskRecord {
						side: AskSide::Home,
						id: grant.id,
						run_id: activation.run_id,
						grant_id: grant.id,
						task_id: grant.task_id,
						task_title: grant.task_title,
						tool: call.tool,
						key,
						call: call.call,
						paused_since: None,
					})
				}
			})
			.collect();
		let waiting =
			crate::database::provider_io::join_isolated_tasks_ordered(tasks, HOME_GRANT_PAGE)
				.await
				.map_err(|_| Error::Unavailable("tool asks lookup interrupted".into()))?;
		records.extend(waiting.into_iter().flatten());
		Ok(ToolAsks {
			asks: records,
			next_cursor,
		})
	}

	/// The paused remote Run of `grant`, if the receiving Node answers in time and the Run still
	/// waits. The Home calls as its Node, as for any status of its Remote Grants.
	async fn home_status(
		&self,
		tenant: &str,
		node: &NodeName,
		receiver: &NodeAddress,
		grant: Uuid,
	) -> Option<Activation> {
		let sender = aidash_domain::federation::route::Sender {
			node: Some(node.clone()),
			..crate::authorization::peer::node_sender(tenant).ok()?
		};
		let status: Result<Option<Activation>> = tokio::time::timeout(
			STATUS_TIMEOUT,
			crate::authorization::peer::authority_request_keeping_not_found(
				&self.runtime,
				&sender,
				&receiver.to_string(),
				"/scoped/execution/status",
				&json!({"grant_id": grant}),
			),
		)
		.await
		.ok()?;
		status.ok().flatten().filter(|activation| {
			matches!(activation.control, RemoteExecutionControlState::Paused)
				&& activation.recoverable()
		})
	}

	/// Answer one waiting call. `id` is the admission of a receiver ask or the grant of a Home ask;
	/// `input` names the call and key the page showed, and an answer to a Run that waits on
	/// anything else now is refused with 409. Allowing the call for this Run or adding it resumes
	/// the Run; if the other side still lacks the tool the Run pauses again and that side is
	/// asked, so an answer never loops.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn answer_tool_ask(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		node: String,
		source_node: String,
		id: Uuid,
		input: ToolAskAnswerInput,
	) -> Result<ToolAskAnswered> {
		let node = NodeName::parse(&node)?;
		let source = parse_address(&source_node)?;
		let f = self.runtime.clone();
		self.administrations()
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					let registration = (tenant.as_str(), &node, &source);
					let found = f
						.store
						.pool
						.atomic_with(outside, &administrator.scope()?, async |tx| {
							// Each answer below decides this again and audits that
							// decision, so the lookup leaves none behind.
							authorize_manage(administrator, tx, registration).await?;
							if asks::admitted_from(tx, &tenant, node.as_str(), &source, id).await? {
								return Ok(Found::Receiver(id));
							}
							if let Some(grant) =
								asks::home_grant(tx, &tenant, node.as_str(), &source, id).await?
							{
								return Ok(Found::Home(grant));
							}
							Err(Error::NotFound("no call waits for an answer there".into()))
						})
						.await?;
					match found {
						Found::Receiver(run) => {
							self.answer_as_receiver(
								outside,
								administrator,
								registration,
								run,
								&input,
							)
							.await
						}
						Found::Home(grant) => {
							self.answer_as_home(outside, administrator, registration, grant, &input)
								.await
						}
					}
				},
			)
			.await
	}

	/// The receiving Node's people answer for a remote Run it hosts for the registered Home. Each
	/// write decides the permission again and locks the Run, which has to wait on exactly the
	/// call the page showed and on nothing else: a pause of the Home's people or a Safety Stop
	/// laid over the ask is lifted only by whoever holds it (ADR 0101, ADR 0118 as amended).
	async fn answer_as_receiver(
		&self,
		outside: &mut aidash_application::OutsideTx,
		administrator: &Arc<TenantAdministrator>,
		registration: (&str, &NodeName, &NodeAddress),
		run: Uuid,
		input: &ToolAskAnswerInput,
	) -> Result<ToolAskAnswered> {
		let (tenant, node, source) = registration;
		let f = &self.runtime;
		let key = input.key.clone();
		let by = AdministrationActor::TenantAdministrator(administrator.clone());
		let actor = format!("oidc:{}", administrator.identity_id);
		let mut listed = None;
		match input.choice {
			AskChoice::Decline => {
				// The receiving Node's people decline their own list's pause as the Home's people
				// decline any other: the call is answered with a Declined Call and the Run goes on.
				let store = &f.store;
				// Policy, gate, then the Run, the order a Home's cancel of the admission takes.
				let declined = store
					.pool
					.scoped_with(outside, &administrator.scope()?, async |tx| {
						let decided =
							authorize_manage(administrator, &mut **tx, registration).await?;
						crate::transactions::gate::read_in(tx).await?;
						if !asks::lock_ask(&mut **tx, run, &input.call, &key, AskSide::Receiver)
							.await?
						{
							return Err(not_waiting());
						}
						let declined = store
							.decline_call_in(
								tx,
								run,
								&input.call,
								&administrator.identity.subject,
								false,
							)
							.await?;
						crate::apps::execution::models::event_records::append_run(
							&mut **tx,
							run,
							None,
							"execution.tool_ask_answered",
							json!({"run_id": run, "side": "receiver", "choice": "decline", "key": key, "by": administrator.identity.subject}),
						)
						.await?;
						audit(&mut **tx, &by, tenant).await?;
						administrator.append(&mut **tx, vec![decided]).await?;
						Ok(declined)
					})
					.await?;
				store.run_control_committed(run, declined.run.control);
			}
			choice => {
				let pattern = answered_pattern(&key, input.pattern.as_deref())?;
				listed = Some(pattern.as_str().to_owned());
				// Like any registration write, a list change waits for pending atomic
				// transactions.
				let _visibility = match choice {
					AskChoice::RunOnly => None,
					_ => Some(VisibilityEpoch::begin_for(outside, &f.store, "registration").await?),
				};
				f.store
					.pool
					.atomic_with(outside,&administrator.scope()?, async |tx| {
						let decided = authorize_manage(administrator, tx, registration).await?;
						match choice {
							AskChoice::RunOnly => {
								asks::allow_run_only_on_receiver(tx, run, pattern.clone()).await?;
							}
							AskChoice::Add => {
								extend_registered_list(
									tx,
									(tenant, node.as_str(), source),
									Registered::Allowance,
									pattern.clone(),
									&actor,
								)
								.await?;
							}
							_ => {
								extend_registered_list(
									tx,
									(tenant, node.as_str(), source),
									Registered::Block,
									pattern.clone(),
									&actor,
								)
								.await?;
							}
						}
						// The Run is locked after the admission or registration row, the order a
						// Home's cancel takes; a Run that no longer waits on this ask alone rolls
						// the list change back.
						if !asks::lock_ask(tx, run, &input.call, &key, AskSide::Receiver).await? {
							return Err(not_waiting());
						}
						// The pause's own call is answered by the next attempt: allowed, it runs;
						// blocked, it answers the same words as an unknown tool.
						f.store
							.control_in_executor(tx, run, RunControlAction::Resume)
							.await?;
						crate::apps::execution::models::event_records::append_run(
							tx,
							run,
							None,
							"execution.tool_ask_answered",
							json!({"run_id": run, "side": "receiver", "choice": input.choice, "key": key, "pattern": pattern.as_str(), "by": administrator.identity.subject}),
						)
						.await?;
						audit(tx, &by, tenant).await?;
						administrator.append(tx, vec![decided]).await
					})
					.await?;
			}
		}
		f.notify.notify_waiters();
		tracing::info!(run_id = %run, key = %key, choice = ?input.choice, "receiver answered a tool ask");
		Ok(ToolAskAnswered {
			side: AskSide::Receiver,
			choice: input.choice,
			key,
			pattern: listed,
			resumed: true,
		})
	}

	/// The Home's people answer for a Remote Grant it issued to the registered receiving Node.
	async fn answer_as_home(
		&self,
		outside: &mut aidash_application::OutsideTx,
		administrator: &Arc<TenantAdministrator>,
		registration: (&str, &NodeName, &NodeAddress),
		grant: asks::HomeGrant,
		input: &ToolAskAnswerInput,
	) -> Result<ToolAskAnswered> {
		let (tenant, node, receiver) = registration;
		if !input.choice.allowed_on(AskSide::Home) {
			return Err(Error::Unprocessable(
				"only the receiving Node keeps a Block".into(),
			));
		}
		let f = &self.runtime;
		// The receiving Node says which call waits for the Home; the Home never guesses it.
		let activation = self
			.home_status(tenant, node, receiver, grant.id)
			.await
			.ok_or_else(not_waiting)?;
		let call = activation.declinable_call.ok_or_else(not_waiting)?;
		let key = call.home_list_key.clone().ok_or_else(|| {
			Error::Conflict("the remote Run waits for the receiving Node, not the Home".into())
		})?;
		// The answer is about the call the page showed; the Run may have moved on to another.
		if call.call != input.call || key != input.key {
			return Err(not_waiting());
		}
		// The receiving Node names the key, so a key that names no single tool (`*`) would
		// let it choose what the Home's Request lists.
		if !names_one_tool(&key) {
			return Err(Error::Conflict(
				"the receiving Node did not name a single tool".into(),
			));
		}
		let by = AdministrationActor::TenantAdministrator(administrator.clone());
		let actor = format!("oidc:{}", administrator.identity_id);
		let repository = crate::bootstrap::home_execution_repository(
			f,
			Actor::Subject(administrator.identity.clone()),
		);
		let mut listed = None;
		match input.choice {
			AskChoice::Decline => {
				// The decline is a request to the receiving Node, which no transaction here can
				// span: decide the permission again just before it, after the status request.
				f.store
					.pool
					.atomic_with(outside, &administrator.scope()?, async |tx| {
						require_manage(administrator, tx, registration).await
					})
					.await?;
				aidash_application::authorization::home::decline_tool_ask(
					outside,
					&repository,
					grant.task_id,
					grant.id,
					&call.call,
					&key,
				)
				.await
				.map_err(Error::from)?;
				f.store
					.pool
					.atomic_with(outside, &administrator.scope()?, async |tx| {
						audit(tx, &by, tenant).await
					})
					.await?;
			}
			choice => {
				let pattern = answered_pattern(&key, input.pattern.as_deref())?;
				listed = Some(pattern.as_str().to_owned());
				let visibility = match choice {
					AskChoice::RunOnly => None,
					_ => Some(VisibilityEpoch::begin_for(outside, &f.store, "registration").await?),
				};
				f.store
					.pool
					.atomic_with(outside, &administrator.scope()?, async |tx| {
						// Decided again here: the status request ran outside any transaction.
						let decided = authorize_manage(administrator, tx, registration).await?;
						if asks::home_grant(tx, tenant, node.as_str(), receiver, grant.id)
							.await?
							.is_none()
						{
							return Err(not_waiting());
						}
						if matches!(choice, AskChoice::RunOnly) {
							asks::allow_run_only_on_home(tx, grant.id, pattern.clone()).await?;
						} else {
							extend_registered_list(
								tx,
								(tenant, node.as_str(), receiver),
								Registered::Request,
								pattern.clone(),
								&actor,
							)
							.await?;
						}
						audit(tx, &by, tenant).await?;
						administrator.append(tx, vec![decided]).await
					})
					.await?;
				// The unit ends with the saved list: telling the Run is a unit of its
				// own, so a commit after the save cannot fail it half-done (ADR 0153).
				drop(visibility);
				// The list is saved before the Run is told, so its next describe carries it.
				aidash_application::authorization::home::resume_after_tool_answer(
					outside,
					&repository,
					grant.task_id,
					grant.id,
					&aidash_domain::federation::execution::admission::ToolAskTarget {
						call: call.call,
						key: key.clone(),
					},
				)
				.await
				.map_err(Error::from)?;
			}
		}
		tracing::info!(grant_id = %grant.id, tool = %call.tool, choice = ?input.choice, "home answered a tool ask");
		Ok(ToolAskAnswered {
			side: AskSide::Home,
			choice: input.choice,
			key,
			pattern: listed,
			resumed: true,
		})
	}
}

#[cfg(test)]
mod pagination_tests {
	use super::*;

	#[test]
	fn continuation_keeps_the_receiver_and_home_positions_distinct() {
		let at = "2026-11-27T10:30:00Z";
		let id = Uuid::from_u128(42);
		let key = (at.parse().unwrap(), id);
		assert_eq!(AskCursor::parse(None).unwrap(), AskCursor::Receiver(None));
		assert_eq!(
			AskCursor::parse(Some("home")).unwrap(),
			AskCursor::Home(None)
		);
		assert_eq!(
			AskCursor::parse(Some(&format!("receiver,{at},{id}"))).unwrap(),
			AskCursor::Receiver(Some(key))
		);
		assert_eq!(
			AskCursor::parse(Some(&format!("{at},{id}"))).unwrap(),
			AskCursor::Home(Some(key))
		);
		assert!(AskCursor::parse(Some("receiver,broken")).is_err());
	}
}
