//! The Conductor's side of its Card's Conductor Requests (ADR 0240 §3):
//! `request_reply`, and `resolves` / `dispositions` on `topology_apply` and
//! `task_plan_apply`.
//!
//! `resolves` is kept apart from `request`. `request` stays what it always
//! was, the approval evidence behind a change: a person's Topology Request
//! message. A Conductor Request ID in `request` is still read as the reason
//! for the change, and must agree with `resolves` when both are given; it
//! never closes the request. A Conductor Question never counts as approval.
//! Leaving `resolves` out never closes a request; only adopting a Proposal
//! closes the request that Proposal opened.
use super::*;
use crate::apps::{
	execution::models::subnodes::SubnodeOperationReceipt,
	workspaces::repositories::topology_requests,
};
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::coordination::request::RequestRefusal;
use aidash_domain::{
	conductor_request::{ConductorRequestKind, ItemScope, ProposalTransition, Reply},
	topology::migration::Mode,
};

/// A call here may name several Conductor Requests, so the refusal of an unknown
/// one repeats it.
fn named_refusal(reason: LedgerRefusal) -> Error {
	match reason {
		LedgerRefusal::UnknownRequest(_) => Error::ToolRefused(
			RequestRefusal::Ledger {
				words: reason.to_string(),
			}
			.refused(),
		),
		reason => refusal(reason),
	}
}

/// The refusal for a Conductor bound to a tool set without Conductor Requests.
const UNSUPPORTED: &str = "This Conductor's tools have no Conductor Requests: resolves, dispositions and request_reply need the request_reply tool set.";

/// How `topology_apply` settles a Work Queue item's request (ADR 0240 §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Disposition {
	/// Keep the item's pinned Topology; the change applies to later items.
	ContinueItem,
	/// ADR 0213 Migration of the in-flight item to the new revision.
	MigrateItem,
}

impl Disposition {
	fn parse(value: &Value, id: ConductorRequestId) -> Result<Self> {
		match value.as_str() {
			Some("continue_item") => Ok(Self::ContinueItem),
			Some("migrate_item") => Ok(Self::MigrateItem),
			_ => Err(Error::ToolRefused(
				CallRefusal::DispositionNotKnown {
					words: id.to_string(),
				}
				.refused(),
			)),
		}
	}

	fn name(self) -> &'static str {
		match self {
			Self::ContinueItem => "continue_item",
			Self::MigrateItem => "migrate_item",
		}
	}
}

/// `resolves` split by how each request settles: by the change itself, or
/// by migrating its Work Queue item.
#[derive(Debug, PartialEq, Eq)]
struct Grouped {
	by_change: Vec<ConductorRequestId>,
	/// Item attempts that migrate, with the requests they settle.
	migrate: Vec<(Uuid, ItemScope, Vec<ConductorRequestId>)>,
	/// At least one Topology Request justifies the change.
	justifies: bool,
}

/// Group `resolves`: one item attempt takes one disposition as a whole
/// (ADR 0240 §3), so a `continue_item` and a `migrate_item` on the same
/// attempt are refused. Item requests without a disposition continue.
fn group(
	ledger: &ConductorRequestLedger,
	resolves: &[ConductorRequestId],
	dispositions: &BTreeMap<ConductorRequestId, Disposition>,
) -> Result<Grouped> {
	let mut items: Vec<(Uuid, ItemScope, Disposition, Vec<ConductorRequestId>)> = Vec::new();
	let mut by_change = Vec::new();
	let mut justifies = false;
	for id in resolves {
		let Some(request) = entry(ledger, *id) else {
			// Unknown here: the dry run refuses it as foreign.
			by_change.push(*id);
			continue;
		};
		justifies |= request.kind() == ConductorRequestKind::TopologyRequest;
		let RequestOrigin::WorkQueueParticipant {
			subnode,
			queue,
			item_id,
			attempt,
			..
		} = request.origin()
		else {
			if dispositions.contains_key(id) {
				return Err(Error::ToolRefused(
					CallRefusal::DispositionWithoutItem {
						words: id.to_string(),
					}
					.refused(),
				));
			}
			by_change.push(*id);
			continue;
		};
		let scope = ItemScope {
			queue: queue.clone(),
			item: item_id.clone(),
			attempt: *attempt,
		};
		let disposition = dispositions
			.get(id)
			.copied()
			.unwrap_or(Disposition::ContinueItem);
		match items
			.iter_mut()
			.find(|(s, item, _, _)| s == subnode && *item == scope)
		{
			Some((_, _, chosen, ids)) if *chosen == disposition => ids.push(*id),
			Some((_, _, chosen, ids)) => {
				return Err(Error::ToolRefused(
					RequestRefusal::ContradictoryDispositions {
						words: format!(
							"Work Queue item {}/{} (attempt {}): {} is {} but {} is {}",
							scope.queue,
							scope.item,
							scope.attempt,
							ids[0],
							chosen.name(),
							id,
							disposition.name()
						),
					}
					.refused(),
				));
			}
			None => items.push((*subnode, scope, disposition, vec![*id])),
		}
	}
	let mut migrate = Vec::new();
	for (subnode, scope, disposition, ids) in items {
		match disposition {
			Disposition::ContinueItem => by_change.extend(ids),
			Disposition::MigrateItem => migrate.push((subnode, scope, ids)),
		}
	}
	Ok(Grouped {
		by_change,
		migrate,
		justifies,
	})
}

/// `request_reply(request_id, message)`: answer a Conductor Question or
/// decline a Topology Request. The reply wakes the requester through an
/// active RunInput, or waits as a durable pending delivery.
pub(crate) async fn request_reply(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	input: Value,
	key: &str,
) -> Result<Value> {
	if !binds_requests(run) {
		return Err(Error::ToolRefused(
			RequestRefusal::NotSupported {
				words: UNSUPPORTED.into(),
			}
			.refused(),
		));
	}
	let signature = crate::registry::digest(&json!([run.id, "request_reply", input]));
	let tenant = access.identity.tenant.clone();
	if let Some(result) =
		SubnodeOperationReceipt::replay(&mut **access.tx, &tenant, run.id, key, &signature).await?
	{
		return Ok(result);
	}
	let request = parse_id(
		input["request_id"]
			.as_str()
			.ok_or_else(|| Error::ToolRefused(CallRefusal::ReplyWithoutRequestId.refused()))?,
		"request_id",
	)?;
	let message = input["message"].as_str().map(str::trim).unwrap_or("");
	let mut ledger = lock(&mut **access.tx, run.thread_id)
		.await?
		.ok_or_else(|| Error::Conflict("The Card is closed or unavailable.".into()))?;
	let existing = entry(&ledger.ledger, request)
		.ok_or_else(|| named_refusal(LedgerRefusal::UnknownRequest(request)))?;
	if !existing.is_open() {
		return Err(refusal(LedgerRefusal::AlreadyResolved(request)));
	}
	let kind = existing.kind();
	let (reply, status) = match kind {
		ConductorRequestKind::ConductorQuestion => (Reply::Answer(message.into()), "answered"),
		ConductorRequestKind::TopologyRequest => (Reply::Decline(message.into()), "declined"),
	};
	decide(
		&f.store,
		&mut **access.tx,
		&mut ledger,
		LedgerCommand::Reply { request, reply },
		Some(run.id),
		None,
	)
	.await?;
	let resolved = entry(&ledger.ledger, request)
		.ok_or_else(|| Error::Internal("the replied request is missing".into()))?;
	let result = json!({
		"request_id": request.to_string(),
		"status": status,
		"delivery": delivery_name(resolved),
		"open_conductor_requests": open_list(&ledger.ledger),
	});
	SubnodeOperationReceipt::save(
		&mut **access.tx,
		&tenant,
		run.id,
		key,
		&signature,
		result.clone(),
	)
	.await?;
	Ok(result)
}

/// How a resolved request's reply travels, as a tool result names it.
pub(crate) fn delivery_name(request: &ConductorRequest) -> &'static str {
	match request.delivery() {
		None => "open",
		Some(DeliveryState::PendingDelivery) => "pending_delivery",
		Some(DeliveryState::Delivered { .. }) => "delivered",
		Some(DeliveryState::TerminalClosure(_)) => "closed",
	}
}

/// What a change resolves, validated as a whole before anything is written.
pub(crate) struct Resolution {
	card: Uuid,
	/// Closed by the change itself (`ResolvedByChange`).
	by_change: Vec<ConductorRequestId>,
	/// `migrate_item` groups: each item attempt and the requests that named it.
	migrate: Vec<(Uuid, ItemScope, Vec<ConductorRequestId>)>,
	/// A Topology Request among them stands behind the change.
	justifies: bool,
	/// `request` named a Conductor Request rather than a message.
	request_is_id: bool,
}

impl Resolution {
	fn parse_and_check_inputs(
		run: &Run,
		input: &Value,
		dispositions_allowed: bool,
	) -> Result<Option<Vec<ConductorRequestId>>> {
		let resolves_given = !input["resolves"].is_null();
		let dispositions_given = !input["dispositions"].is_null();
		if !binds_requests(run) {
			if resolves_given || dispositions_given {
				return Err(Error::ToolRefused(
					CallRefusal::RequestsNotSupported {
						words: UNSUPPORTED.into(),
					}
					.refused(),
				));
			}
			return Ok(None);
		}
		if dispositions_given && !dispositions_allowed {
			return Err(Error::ToolRefused(
				CallRefusal::DispositionsOutsideApply.refused(),
			));
		}
		let resolves = parse_ids(&input["resolves"], "resolves")?;
		if resolves_given && resolves.is_empty() {
			return Err(Error::ToolRefused(CallRefusal::ResolvesNotChange.refused()));
		}
		Ok(Some(resolves))
	}

	async fn prepare_with_ledger(
		access: &mut Access,
		run: &Run,
		input: &Value,
		ledger: &CardLedger,
		resolves: &[ConductorRequestId],
	) -> Result<Self> {
		let resolves_given = !input["resolves"].is_null();
		let dispositions_given = !input["dispositions"].is_null();
		let mut request_is_id = false;
		let mut requested = false;
		if let Some(text) = input["request"].as_str() {
			let named = if text.starts_with("creq-") {
				Some(parse_id(text, "request")?)
			} else {
				text.parse::<ConductorRequestId>()
					.ok()
					.filter(|id| entry(&ledger.ledger, *id).is_some())
			};
			if let Some(id) = named {
				request_is_id = true;
				let found = entry(&ledger.ledger, id)
					.ok_or_else(|| named_refusal(LedgerRefusal::UnknownRequest(id)))?;
				if found.kind() != ConductorRequestKind::TopologyRequest {
					return Err(Error::ToolRefused(
						RequestRefusal::NotAnApproval {
							words: id.to_string(),
						}
						.refused(),
					));
				}
				if resolves_given && !resolves.contains(&id) {
					return Err(Error::ToolRefused(
						RequestRefusal::RequestNotListed {
							words: id.to_string(),
						}
						.refused(),
					));
				}
				if !found.is_open() {
					return Err(refusal(LedgerRefusal::AlreadyResolved(id)));
				}
				// The reason for the change, not a request it settles.
				requested = true;
			} else if let Ok(message) = text.parse::<Uuid>()
				&& !resolves.is_empty()
				&& let Some(person) = ledger.ledger.open_requests().find(
					|open| matches!(open.origin(), RequestOrigin::Person { message: m } if *m == message),
				) && !resolves.contains(&person.id())
			{
				return Err(Error::ToolRefused(
					RequestRefusal::OpenedRequestNotListed {
						words: format!("message {message} opened {}", person.id()),
					}
					.refused(),
				));
			}
		}
		let mut dispositions = BTreeMap::new();
		if let Some(given) = input["dispositions"].as_object() {
			for (id, value) in given {
				let id = parse_id(id, "dispositions")?;
				if !resolves.contains(&id) {
					return Err(Error::ToolRefused(
						CallRefusal::DispositionNotListed {
							words: id.to_string(),
						}
						.refused(),
					));
				}
				dispositions.insert(id, Disposition::parse(value, id)?);
			}
		} else if dispositions_given {
			return Err(Error::ToolRefused(
				CallRefusal::DispositionsNotMap.refused(),
			));
		}
		let Grouped {
			by_change,
			migrate,
			justifies,
		} = group(&ledger.ledger, resolves, &dispositions)?;
		let resolution = Self {
			card: ledger.card(),
			by_change,
			migrate,
			justifies: justifies || requested,
			request_is_id,
		};
		resolution.dry_run(&ledger.ledger)?;
		if !resolution.migrate.is_empty()
			&& topology_requests::migration_mode(access, run.thread_id).await? != Mode::Automatic
		{
			// The requester approves an exact plan in Graph View, and that plan
			// cannot name in-flight items yet, so no approval covers this move
			// (ADR 0213). It holds for an unchanged document too.
			return Err(Error::ToolRefused(
				RequestRefusal::ItemMoveNotApproved.refused(),
			));
		}
		Ok(resolution)
	}

	/// Read `request`, `resolves` and (for `topology_apply`) `dispositions`
	/// and check them against the Card's ledger with nothing written. The
	/// Card's head stays held for the rest of the transaction. `None` for a
	/// Conductor whose tools have no Conductor Requests.
	pub(crate) async fn prepare(
		access: &mut Access,
		run: &Run,
		input: &Value,
		dispositions_allowed: bool,
	) -> Result<Option<Self>> {
		let Some(resolves) = Self::parse_and_check_inputs(run, input, dispositions_allowed)? else {
			return Ok(None);
		};
		let ledger = lock(&mut **access.tx, run.thread_id)
			.await?
			.ok_or_else(|| Error::Conflict("The Card is closed or unavailable.".into()))?;
		Self::prepare_with_ledger(access, run, input, &ledger, &resolves)
			.await
			.map(Some)
	}

	/// Read-only preflight equivalent of [`Self::prepare`] without acquiring
	/// the Card head lock, used before external storage prefetch so ineligible
	/// calls never trigger storage requests or errors. Commit rechecks via
	/// [`Self::prepare`].
	pub(crate) async fn prepare_read_only(
		access: &mut Access,
		run: &Run,
		input: &Value,
		dispositions_allowed: bool,
	) -> Result<Option<Self>> {
		let Some(resolves) = Self::parse_and_check_inputs(run, input, dispositions_allowed)? else {
			return Ok(None);
		};
		let ledger = read(&mut **access.tx, run.thread_id).await?;
		Self::prepare_with_ledger(access, run, input, &ledger, &resolves)
			.await
			.map(Some)
	}

	/// Validated active `(subnode, scope, request_ids)` targets selected for
	/// `migrate_item`.
	pub(crate) fn migrate_scopes(&self) -> &[(Uuid, ItemScope, Vec<ConductorRequestId>)] {
		&self.migrate
	}

	/// Refuse duplicate, foreign, already resolved and Proposal-linked IDs as
	/// a whole, before the change is applied.
	fn dry_run(&self, ledger: &ConductorRequestLedger) -> Result<()> {
		let mut seen = BTreeSet::new();
		for id in self
			.by_change
			.iter()
			.chain(self.migrate.iter().flat_map(|(_, _, ids)| ids))
		{
			if !seen.insert(*id) {
				return Err(refusal(LedgerRefusal::Duplicate(*id)));
			}
		}
		let mut next = ledger.clone();
		if !self.by_change.is_empty() {
			next = next
				.decide(LedgerCommand::ResolveByChange {
					operation: "dry run".into(),
					resolves: self.by_change.clone(),
					change: "dry run".into(),
				})
				.map_err(named_refusal)?
				.0;
		}
		for (subnode, scope, ids) in &self.migrate {
			for id in ids {
				let request = entry(&next, *id)
					.ok_or_else(|| named_refusal(LedgerRefusal::UnknownRequest(*id)))?;
				if request.proposal().is_some() {
					return Err(refusal(LedgerRefusal::ProposalLinked(*id)));
				}
				if !request.is_open() {
					return Err(refusal(LedgerRefusal::AlreadyResolved(*id)));
				}
			}
			// The Migration settles every open request of the attempt, so each
			// one must be named: nothing closes that the change did not list.
			let unnamed: Vec<_> = next
				.unsettled_in_item(*subnode, scope)
				.filter(|request| request.is_open() && !ids.contains(&request.id()))
				.map(|request| request.id().to_string())
				.collect();
			if !unnamed.is_empty() {
				return Err(Error::ToolRefused(
					RequestRefusal::SettlesOtherRequests {
						words: format!(
							"Work Queue item {}/{} (attempt {}): {}",
							scope.queue,
							scope.item,
							scope.attempt,
							unnamed.join(", ")
						),
					}
					.refused(),
				));
			}
			next = next
				.decide(LedgerCommand::MigrateItem {
					subnode: *subnode,
					item: scope.clone(),
					successor_attempt: scope.attempt + 1,
					migration: "dry run".into(),
				})
				.map_err(named_refusal)?
				.0;
		}
		Ok(())
	}

	/// Whether a Topology Request among the resolved IDs stands behind the
	/// change, so it needs no request message or migration of its own.
	pub(crate) fn justifies(&self) -> bool {
		self.justifies
	}

	/// Whether `request` named a Conductor Request, not a message.
	pub(crate) fn request_is_id(&self) -> bool {
		self.request_is_id
	}

	pub(crate) fn is_empty(&self) -> bool {
		self.by_change.is_empty() && self.migrate.is_empty()
	}

	/// Commit what the applied change resolves and report it. `change` names
	/// the change for the requesters; `migration` names an item Migration.
	#[allow(clippy::too_many_arguments)]
	pub(in super::super) async fn commit(
		self,
		access: &mut Access,
		f: &Federation,
		run: &Run,
		change: &str,
		migration: &str,
		recovery_files: &super::super::work_queues::judge::storage::FetchedFiles,
		key: &str,
	) -> Result<Value> {
		// The Card's head is still held; the change itself may have moved
		// the ledger, so read it again.
		let mut ledger = read(&mut **access.tx, self.card).await?;
		if !self.by_change.is_empty() {
			decide(
				&f.store,
				&mut **access.tx,
				&mut ledger,
				LedgerCommand::ResolveByChange {
					// The Run and its command key identify the call. Two
					// changes may carry the same text: each Subnode counts its
					// own Topology revisions.
					operation: format!("{}:{key}", run.id),
					resolves: self.by_change.clone(),
					change: change.into(),
				},
				Some(run.id),
				None,
			)
			.await?;
		}
		let mut migrated = Vec::new();
		for (subnode, scope, ids) in &self.migrate {
			let successor = super::super::work_queues::migrate::migrate_item(
				access,
				f,
				run,
				&mut ledger,
				super::super::work_queues::migrate::ItemMigration {
					subnode: *subnode,
					scope,
					migration,
					key,
				},
				recovery_files,
			)
			.await?;
			migrated.push(json!({
				"queue": scope.queue,
				"item": scope.item,
				"from_attempt": scope.attempt,
				"to_attempt": scope.attempt + 1,
				"item_task": successor,
				"requests": ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
			}));
		}
		Ok(json!({
			"resolved": self
				.by_change
				.iter()
				.chain(self.migrate.iter().flat_map(|(_, _, ids)| ids))
				.map(ToString::to_string)
				.collect::<Vec<_>>(),
			"migrated_items": migrated,
			"open_conductor_requests": open_list(&ledger.ledger),
		}))
	}

	/// Commit the resolution after `topology_apply` applied revision
	/// `revision`, and record what it resolved in the call's receipt.
	#[allow(clippy::too_many_arguments)]
	pub(in super::super) async fn finish_topology_apply(
		self,
		access: &mut Access,
		f: &Federation,
		run: &Run,
		input: &Value,
		recovery_files: &super::super::work_queues::judge::storage::FetchedFiles,
		key: &str,
		mut output: Value,
	) -> Result<Value> {
		// A change made because of a request that it leaves open reports the
		// open requests, so the Conductor still decides them.
		if self.is_empty() && !self.request_is_id {
			return Ok(output);
		}
		let Some(revision) = output["revision"].as_i64() else {
			return Ok(output);
		};
		let change = format!("topology_apply: Topology revision {revision}");
		let migration = input["migration"]["id"]
			.as_str()
			.map(str::to_owned)
			.unwrap_or_else(|| format!("topology-revision-{revision}"));
		let report = self
			.commit(access, f, run, &change, &migration, recovery_files, key)
			.await?;
		if let (Some(fields), Value::Object(report)) = (output.as_object_mut(), report) {
			fields.extend(report);
		}
		SubnodeOperationReceipt::amend(
			&mut **access.tx,
			&access.identity.tenant,
			run.id,
			key,
			output.clone(),
		)
		.await?;
		Ok(output)
	}
}

/// `task_plan_apply(proposal=...)` adopts the Proposal's stored content: the
/// change must be the one the Proposal holds, and adopting it resolves the
/// request the Proposal opened in the same transaction.
pub(crate) async fn adopt_proposal(
	f: &Federation,
	tx: &mut dyn TransactionExecutor,
	card: Uuid,
	conductor: Uuid,
	proposal: Uuid,
	change: &str,
) -> Result<()> {
	let mut ledger = lock(&mut *tx, card)
		.await?
		.ok_or_else(|| Error::Conflict("The Card is closed or unavailable.".into()))?;
	decide(
		&f.store,
		tx,
		&mut ledger,
		LedgerCommand::Proposal {
			proposal,
			transition: ProposalTransition::Adopt {
				change: change.into(),
			},
		},
		Some(conductor),
		None,
	)
	.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::conductor_request::{ConductorSeat, JournalLink, OpenRequest};
	use aidash_domain::topology::work_queue::execution::ItemSource;

	const CARD: Uuid = Uuid::from_u128(0xca7d);
	const SUBNODE: Uuid = Uuid::from_u128(0x51);

	/// A Topology Request from a Participant inside `item`'s first attempt.
	fn item_request(
		ledger: &mut ConductorRequestLedger,
		key: &str,
		item: &str,
		seq: u64,
	) -> ConductorRequestId {
		let (task, run) = (
			Uuid::from_u128(0x7a + seq as u128),
			Uuid::from_u128(0x9a + seq as u128),
		);
		ledger
			.apply(LedgerCommand::Open(OpenRequest {
				admission_key: key.into(),
				kind: ConductorRequestKind::TopologyRequest,
				origin: RequestOrigin::WorkQueueParticipant {
					subnode: SUBNODE,
					queue: "pages".into(),
					item_id: item.into(),
					attempt: 1,
					source: ItemSource {
						task,
						run,
						attempt: 1,
					},
					participant: "reader".into(),
					task,
					run,
				},
				proposal: None,
				text: format!("Revise the layout for {item}."),
				journal: Some(JournalLink {
					subnode: SUBNODE,
					sequence: seq,
				}),
			}))
			.unwrap();
		ConductorRequestId::mint(CARD, key)
	}

	fn ledger() -> ConductorRequestLedger {
		ConductorRequestLedger::new(
			CARD,
			ConductorSeat::Accepting {
				run: Uuid::from_u128(0xc0),
			},
		)
	}

	#[test]
	fn one_item_attempt_takes_one_disposition() {
		let mut ledger = ledger();
		let first = item_request(&mut ledger, "a", "page-1", 1);
		let second = item_request(&mut ledger, "b", "page-1", 2);
		let other = item_request(&mut ledger, "c", "page-2", 3);
		let resolves = [first, second, other];

		// Contradictory dispositions on one attempt are refused as a whole.
		let contradictory = BTreeMap::from([
			(first, Disposition::ContinueItem),
			(second, Disposition::MigrateItem),
		]);
		let refused = group(&ledger, &resolves, &contradictory).unwrap_err();
		let Error::ToolRefused(refusal) = &refused else {
			panic!("{refused:?}");
		};
		assert_eq!(
			**refusal,
			aidash_domain::tool::ReceiptRefusal::Coordination(
				aidash_domain::coordination::Refusal::Request(
					RequestRefusal::ContradictoryDispositions {
						words: format!(
							"Work Queue item pages/page-1 (attempt 1): {first} is continue_item \
							 but {second} is migrate_item"
						),
					}
				)
			)
		);
		// An unnamed request of a migrating attempt continues by default, so it
		// contradicts the explicit migrate_item too.
		let partial = BTreeMap::from([(second, Disposition::MigrateItem)]);
		assert!(matches!(
			group(&ledger, &resolves, &partial),
			Err(Error::ToolRefused(_))
		));

		// The same disposition on both groups them; another item stays apart.
		let agreed = BTreeMap::from([
			(first, Disposition::MigrateItem),
			(second, Disposition::MigrateItem),
		]);
		let grouped = group(&ledger, &resolves, &agreed).unwrap();
		assert_eq!(
			grouped,
			Grouped {
				by_change: vec![other],
				migrate: vec![(
					SUBNODE,
					ItemScope {
						queue: "pages".into(),
						item: "page-1".into(),
						attempt: 1,
					},
					vec![first, second],
				)],
				justifies: true,
			}
		);
	}

	#[test]
	fn an_unknown_request_among_several_is_named_in_the_refusal() {
		let mut known = ledger();
		let first = item_request(&mut known, "a", "page-1", 1);
		let unknown = item_request(&mut ledger(), "z", "page-1", 1);
		let resolution = Resolution {
			card: CARD,
			by_change: vec![first, unknown],
			migrate: Vec::new(),
			justifies: true,
			request_is_id: false,
		};

		let refused = resolution.dry_run(&known).unwrap_err();

		assert!(
			matches!(&refused, Error::ToolRefused(refusal) if refusal.words().contains(&unknown.to_string())),
			"{refused:?}"
		);
	}

	#[test]
	fn an_item_migration_names_every_open_request_of_its_attempt() {
		let mut ledger = ledger();
		let first = item_request(&mut ledger, "a", "page-1", 1);
		let second = item_request(&mut ledger, "b", "page-1", 2);
		item_request(&mut ledger, "c", "page-2", 3);
		let resolution = |ids: Vec<ConductorRequestId>| Resolution {
			card: CARD,
			by_change: Vec::new(),
			migrate: vec![(
				SUBNODE,
				ItemScope {
					queue: "pages".into(),
					item: "page-1".into(),
					attempt: 1,
				},
				ids,
			)],
			justifies: true,
			request_is_id: false,
		};

		let refused = resolution(vec![first]).dry_run(&ledger).unwrap_err();
		assert!(
			matches!(&refused, Error::ToolRefused(refusal) if format!("{refusal:?}").contains(&second.to_string())),
			"{refused:?}"
		);
		// Another item's request is not part of the move.
		resolution(vec![first, second]).dry_run(&ledger).unwrap();
	}
}
