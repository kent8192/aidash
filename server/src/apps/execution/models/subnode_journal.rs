//! The ordered events and searchable projections of a Subnode.
use reinhardt::{db::orm::Json, model};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "execution", table_name = "subnode_journal_events")]
#[derive(Serialize, Deserialize)]
pub struct JournalEvent {
	#[field(primary_key = true)]
	pub subnode: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field]
	pub card: Uuid,
	#[field(primary_key = true, auto_increment = false)]
	pub sequence: i64,
	#[field(null = true)]
	pub management_subnode: Option<Uuid>,
	#[field(field_type = "text")]
	pub dedup_key: String,
	#[field]
	pub event: Json<Value>,
}

#[model(app_label = "execution", table_name = "subnode_journal_items")]
#[derive(Serialize, Deserialize)]
pub struct JournalItem {
	#[field(null = true)]
	pub child_task: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub participant: Option<String>,
	#[field(primary_key = true)]
	pub subnode: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field]
	pub card: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub queue: String,
	#[field(primary_key = true, field_type = "text")]
	pub item: String,
	#[field(field_type = "text")]
	pub status: String,
	#[field]
	pub record: Json<Value>,
}

#[model(app_label = "execution", table_name = "subnode_journal_participants")]
#[derive(Serialize, Deserialize)]
pub struct JournalParticipant {
	#[field(null = true)]
	pub member_task: Option<Uuid>,
	#[field(primary_key = true)]
	pub subnode: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field]
	pub card: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub participant: String,
	#[field]
	pub record: Json<Value>,
}

use crate::{Error, Result};
use aidash_domain::topology::{
	journal::{self, Command, Decision, Effect, Event, State},
	team::Notice,
};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, execution::convert_values},
};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::{BTreeMap, BTreeSet};

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	Error::from(error.into())
}

pub(crate) mod batch;
mod folds;
#[cfg(test)]
mod tests;

pub(crate) use folds::{Folded, origin_of};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Stream {
	pub tenant: String,
	pub node: String,
	pub card: Uuid,
	pub subnode: Uuid,
}

pub(crate) enum Append {
	Written(Event, Vec<Notice>, Vec<Effect>),
	Replay(Event),
}

#[derive(Clone, Copy)]
pub(crate) enum EffectPolicy {
	Return,
	RequireNone,
}

impl Stream {
	/// The state after every event that this transaction sees or has staged.
	pub(crate) async fn folded(&self, tx: &mut dyn TransactionExecutor) -> Result<Folded> {
		let mut folded = Self::folded_all(tx, std::slice::from_ref(self)).await?;
		Ok(folded.remove(&self.subnode).unwrap_or_default())
	}
	/// [`Self::folded`] for several streams, in one statement.
	pub(crate) async fn folded_all(
		tx: &mut dyn TransactionExecutor,
		streams: &[Self],
	) -> Result<BTreeMap<Uuid, Folded>> {
		let mut folded = folds::stored(tx, streams).await?;
		let mut staged = BTreeMap::<Uuid, Vec<JournalEvent>>::new();
		for row in batch::pending(tx, streams).await? {
			staged.entry(row.subnode).or_default().push(row);
		}
		for stream in streams {
			if let Some(rows) = staged.remove(&stream.subnode) {
				let stored = folded.remove(&stream.subnode).unwrap_or_default();
				folded.insert(stream.subnode, stored.with_staged(stream, rows)?);
			}
		}
		Ok(folded)
	}
	/// Every event that this transaction sees or has staged.
	pub(crate) async fn rows(&self, tx: &mut dyn TransactionExecutor) -> Result<Vec<JournalEvent>> {
		let mut committed = self.committed(tx).await?;
		let pending = batch::pending(tx, std::slice::from_ref(self)).await?;
		if let Some(first) = pending.first()
			&& first.sequence != committed.last().map_or(1, |r| r.sequence + 1)
		{
			return Err(batch::conflict());
		}
		committed.extend(pending);
		Ok(committed)
	}
	async fn committed(&self, tx: &mut dyn TransactionExecutor) -> Result<Vec<JournalEvent>> {
		JournalEvent::objects()
			.filter(JournalEvent::field_tenant().eq(self.tenant.clone()))
			.filter(JournalEvent::field_subnode().eq(self.subnode))
			.order_by(&["sequence"])
			.all_with_executor(tx)
			.await
			.map_err(framework)
	}
	/// The committed events of one tenant's streams from the first sequence of
	/// each range through its last, in sequence order and in one statement.
	pub(crate) async fn committed_ranges(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		ranges: &BTreeMap<Uuid, (i64, i64)>,
	) -> Result<BTreeMap<Uuid, Vec<JournalEvent>>> {
		let mut by_stream = BTreeMap::<Uuid, Vec<JournalEvent>>::new();
		if ranges.is_empty() {
			return Ok(by_stream);
		}
		let wanted = ranges
			.iter()
			.fold(Condition::any(), |any, (subnode, (min, max))| {
				any.add(
					Condition::all()
						.add(Expr::col("subnode").eq(Expr::value(*subnode)))
						.add(Expr::col("sequence").gte(Expr::value(*min)))
						.add(Expr::col("sequence").lte(Expr::value(*max))),
				)
			});
		let (sql, values) = Query::select()
			.columns(
				[
					"subnode",
					"tenant",
					"node",
					"card",
					"sequence",
					"management_subnode",
					"dedup_key",
					"event",
				]
				.map(Alias::new),
			)
			.from(Alias::new("subnode_journal_events"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
			.cond_where(wanted)
			.and_where(crate::database::native::committed_row(None))
			.order_by(Alias::new("subnode"), reinhardt::query::Order::Asc)
			.order_by(Alias::new("sequence"), reinhardt::query::Order::Asc)
			.build(PostgresQueryBuilder);
		for row in tx.fetch_all(&sql, convert_values(values)).await? {
			let row = reinhardt::db::orm::QueryRow::from_backend_row(row);
			let event: JournalEvent = serde_json::from_value(row.data)?;
			by_stream.entry(event.subnode).or_default().push(event);
		}
		Ok(by_stream)
	}
	pub(crate) async fn uncommitted_rows(
		&self,
		tx: &mut dyn TransactionExecutor,
		committed_max: i64,
		has_direct_appends: bool,
	) -> Result<Vec<JournalEvent>> {
		let mut rows = if has_direct_appends {
			let (sql, values) = Query::select()
				.columns(
					[
						"subnode",
						"tenant",
						"node",
						"card",
						"sequence",
						"management_subnode",
						"dedup_key",
						"event",
					]
					.map(Alias::new),
				)
				.from(Alias::new("subnode_journal_events"))
				.and_where(Expr::col("tenant").eq(Expr::value(self.tenant.clone())))
				.and_where(Expr::col("subnode").eq(Expr::value(self.subnode)))
				.and_where(Expr::col("sequence").gt(Expr::value(committed_max)))
				.order_by(Alias::new("sequence"), reinhardt::query::Order::Asc)
				.build(PostgresQueryBuilder);
			tx.fetch_all(&sql, convert_values(values))
				.await?
				.into_iter()
				.map(|row| {
					let row = reinhardt::db::orm::QueryRow::from_backend_row(row);
					serde_json::from_value(row.data).map_err(Error::from)
				})
				.collect::<Result<Vec<JournalEvent>>>()?
		} else {
			Vec::new()
		};
		let pending = batch::pending(tx, std::slice::from_ref(self)).await?;
		if let Some(first) = pending.first() {
			let expected = rows
				.last()
				.map_or(committed_max + 1, |row| row.sequence + 1);
			if first.sequence != expected {
				return Err(batch::conflict());
			}
			rows.extend(pending);
		}
		Ok(rows)
	}

	/// Fetch one tenant's streams in sequence order, without staged events.
	pub(crate) async fn stored_rows_for(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		subnodes: &BTreeSet<Uuid>,
	) -> Result<BTreeMap<Uuid, Vec<JournalEvent>>> {
		let mut by_stream = BTreeMap::<Uuid, Vec<JournalEvent>>::new();
		for row in JournalEvent::objects()
			.filter(JournalEvent::field_tenant().eq(tenant.to_owned()))
			.filter(JournalEvent::field_subnode().is_in(subnodes.iter().copied()))
			.order_by(&["subnode", "sequence"])
			.all_with_executor(tx)
			.await
			.map_err(framework)?
		{
			by_stream.entry(row.subnode).or_default().push(row);
		}
		Ok(by_stream)
	}
	pub(crate) fn decode(&self, rows: Vec<JournalEvent>) -> Result<Vec<Event>> {
		self.decode_with_management(rows)
			.map(|pairs| pairs.into_iter().map(|(event, _)| event).collect())
	}
	pub(crate) fn decode_with_management(
		&self,
		rows: Vec<JournalEvent>,
	) -> Result<Vec<(Event, Option<Uuid>)>> {
		rows.into_iter()
			.map(|row| {
				let event: Event = serde_json::from_value(row.event.0)?;
				if i64::try_from(event.sequence).ok() != Some(row.sequence)
					|| row.dedup_key != event.dedup_key
					|| row.tenant != self.tenant
					|| row.subnode != self.subnode
					|| row.card != self.card
					|| self.node != row.node
					|| event.trace_id != row.card
				{
					return Err(Error::Internal("Inconsistent Subnode Journal row".into()));
				}
				Ok((event, row.management_subnode))
			})
			.collect()
	}

	pub(crate) async fn append(
		&self,
		tx: &mut dyn TransactionExecutor,
		command: Command,
		management_subnode: Option<Uuid>,
	) -> Result<Append> {
		self.append_checked(tx, command, management_subnode, EffectPolicy::Return)
			.await
	}

	pub(crate) async fn append_checked(
		&self,
		tx: &mut dyn TransactionExecutor,
		command: Command,
		management_subnode: Option<Uuid>,
		policy: EffectPolicy,
	) -> Result<Append> {
		self.append_checked_with_policy(
			tx,
			command,
			management_subnode,
			policy,
			journal::AdmissionPolicy::default(),
		)
		.await
	}

	/// [`Self::append_checked`] under an explicit admission policy, for the
	/// changes only the Conductor Request contract admits (ADR 0240 §8).
	pub(crate) async fn append_checked_with_policy(
		&self,
		tx: &mut dyn TransactionExecutor,
		command: Command,
		management_subnode: Option<Uuid>,
		policy: EffectPolicy,
		admission: journal::AdmissionPolicy,
	) -> Result<Append> {
		let before = self.folded(tx).await?.state;
		if command.trace_id != self.card {
			return Err(Error::Invalid("Expected the Card trace".into()));
		}
		let prior = before.seen.get(&command.dedup_key).copied();
		if before.sequence != command.expected_sequence && prior.is_none() {
			return Err(batch::conflict());
		}
		let (event, notices, effects, after) =
			match journal::decide_with(&before, command, admission)
				.map_err(|reason| Error::Invalid(format!("Invalid Journal command: {reason}")))?
			{
				Decision::Accepted {
					state,
					event,
					notices,
					effects,
				} => (event, notices, effects, *state),
				Decision::Refused { event, .. } => {
					let after = State::clone(&before).appended(&event).map_err(|reason| {
						Error::Internal(format!("Invalid decided event: {reason}"))
					})?;
					(event, vec![], vec![], after)
				}
				Decision::Duplicate => {
					return self.receipt(tx, prior).await.map(Append::Replay);
				}
			};
		// A caller may handle this error and commit other work. A staged or
		// inserted receipt would suppress the effects on a same-key retry.
		if matches!(policy, EffectPolicy::RequireNone) && !effects.is_empty() {
			return Err(Error::Internal(format!(
				"Subnode Journal change emitted {} effects without Store applier",
				effects.len()
			)));
		}
		let row = JournalEvent {
			subnode: self.subnode,
			tenant: self.tenant.clone(),
			node: self.node.clone(),
			card: self.card,
			management_subnode,
			sequence: i64::try_from(event.sequence)
				.map_err(|_| Error::Internal("Journal sequence exhausted".into()))?,
			dedup_key: event.dedup_key.clone(),
			event: Json(serde_json::to_value(&event)?),
		};
		if !batch::stage(tx, &row).await? {
			batch::insert(tx, &row).await?;
			self.project(tx, &before, &after).await?;
		}
		Ok(Append::Written(event, notices, effects))
	}

	/// The event that an earlier command with the same key left at `sequence`.
	async fn receipt(
		&self,
		tx: &mut dyn TransactionExecutor,
		sequence: Option<u64>,
	) -> Result<Event> {
		let missing = || Error::Internal("Missing Journal receipt".into());
		let sequence = sequence
			.and_then(|sequence| i64::try_from(sequence).ok())
			.ok_or_else(missing)?;
		let mut rows = batch::pending(tx, std::slice::from_ref(self)).await?;
		rows.retain(|row| row.sequence == sequence);
		if rows.is_empty() {
			rows = JournalEvent::objects()
				.filter(JournalEvent::field_tenant().eq(self.tenant.clone()))
				.filter(JournalEvent::field_subnode().eq(self.subnode))
				.filter(JournalEvent::field_sequence().eq(sequence))
				.all_with_executor(tx)
				.await
				.map_err(framework)?;
		}
		self.decode(rows)?.pop().ok_or_else(missing)
	}

	async fn project(
		&self,
		tx: &mut dyn TransactionExecutor,
		before: &State,
		after: &State,
	) -> Result<()> {
		let members = |state: &State| -> Result<BTreeMap<String, Value>> {
			let mut rows = BTreeMap::new();
			if let Some(applied) = &state.topology {
				for p in &applied.document.participants {
					let id = p.id();
					rows.insert(id.to_owned(), serde_json::json!({"participant":p, "member":state.members.get(id), "binding":applied.bindings.get(id),"inactive":state.inactive_participants.contains(id)}));
				}
			}
			Ok(rows)
		};
		let previous = members(before)?;
		let current = members(after)?;
		for id in previous
			.keys()
			.chain(current.keys())
			.collect::<std::collections::BTreeSet<_>>()
		{
			if previous.get(id) == current.get(id) {
				continue;
			}
			if previous.contains_key(id) {
				let (sql, values) = Query::delete()
					.from_table(Alias::new("subnode_journal_participants"))
					.and_where(Expr::col("subnode").eq(Expr::value(self.subnode)))
					.and_where(Expr::col("participant").eq(id.clone()))
					.build(PostgresQueryBuilder);
				tx.execute(&sql, convert_values(values)).await?;
			}
			if let Some(value) = current.get(id) {
				JournalParticipant::objects()
					.insert_with_executor(
						tx,
						&JournalParticipant {
							member_task: after.members.get(id).map(|m| m.task),
							subnode: self.subnode,
							tenant: self.tenant.clone(),
							node: self.node.clone(),
							card: self.card,
							participant: id.clone(),
							record: Json(value.clone()),
						},
					)
					.await
					.map_err(framework)?;
			}
		}
		for name in before
			.queues
			.keys()
			.chain(after.queues.keys())
			.collect::<std::collections::BTreeSet<_>>()
		{
			let old = before.queues.get(name).map(|q| &q.state.items);
			let new = after.queues.get(name).map(|q| &q.state.items);
			let keys = old
				.into_iter()
				.chain(new)
				.flat_map(|items| items.keys())
				.collect::<std::collections::BTreeSet<_>>();
			for id in keys {
				let previous = old.and_then(|rows| rows.get(id));
				let current = new.and_then(|rows| rows.get(id));
				// Keep a settled item out of dispatch while indexing only the
				// explicit delivery checks that still need a recovery pass.
				let follow_up = |state: &State| {
					state
						.queues
						.get(name)
						.filter(|q| state.stopped.is_none() && !q.state.stopped)
						.and_then(|q| q.executions.get(id))
						.is_some_and(|exec| {
							exec.needs_follow_up(name)
								|| (exec.phase.is_terminal() && !exec.pending_notices.is_empty())
								|| state.follow_ups.has_open_for_item(name, id)
						})
				};
				if previous == current && follow_up(before) == follow_up(after) {
					continue;
				}
				if previous.is_some() {
					self.remove_item(tx, name, id).await?;
				}
				if let Some(item) = current {
					let record = serde_json::to_value(item)?;
					let status = if follow_up(after) {
						"delivery_check".to_owned()
					} else {
						record["status"]
							.as_str()
							.ok_or_else(|| Error::Internal("Invalid queue item status".into()))?
							.to_owned()
					};
					JournalItem::objects()
						.insert_with_executor(
							tx,
							&JournalItem {
								child_task: item.child_task_id,
								participant: Some(item.entry.clone()),
								subnode: self.subnode,
								tenant: self.tenant.clone(),
								node: self.node.clone(),
								card: self.card,
								queue: name.clone(),
								item: id.clone(),
								status,
								record: Json(record),
							},
						)
						.await
						.map_err(framework)?;
				}
			}
		}
		// Empty queue names are reserved for pending Node deliveries. Include
		// them in the dispatcher scan even when the last wave has settled.
		for key in before
			.pending_nodes
			.keys()
			.chain(after.pending_nodes.keys())
			.collect::<std::collections::BTreeSet<_>>()
		{
			let previous = before
				.pending_nodes
				.get(key)
				.map(serde_json::to_value)
				.transpose()?;
			let current = after
				.pending_nodes
				.get(key)
				.map(serde_json::to_value)
				.transpose()?;
			if previous == current {
				continue;
			}
			if previous.is_some() {
				self.remove_item(tx, "", key).await?;
			}
			if let Some(record) = current {
				JournalItem::objects()
					.insert_with_executor(
						tx,
						&JournalItem {
							child_task: None,
							participant: None,
							subnode: self.subnode,
							tenant: self.tenant.clone(),
							node: self.node.clone(),
							card: self.card,
							queue: String::new(),
							item: key.clone(),
							status: "pending".into(),
							record: Json(record),
						},
					)
					.await
					.map_err(framework)?;
			}
		}
		Ok(())
	}

	/// Rewrite the texts of stored events, and the rows that are projected from
	/// them. The caller holds the Card, so no event is appended meanwhile. Every
	/// process that has folded the old texts reads the whole Journal again.
	pub(crate) async fn rewrite(
		&self,
		tx: &mut dyn TransactionExecutor,
		rewrite: impl FnOnce(&mut [Event]),
	) -> Result<()> {
		use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
		let before = self.decode(self.rows(tx).await?)?;
		let mut after = before.clone();
		rewrite(&mut after);
		let mut changed = BTreeMap::new();
		for (old, new) in before.iter().zip(&after) {
			let event = serde_json::to_value(new)?;
			if serde_json::to_value(old)? != event {
				changed.insert(new.sequence, event);
			}
		}
		let Some(first) = after.first().filter(|_| !changed.is_empty()) else {
			return Ok(());
		};
		// Write the first event even if its own text stays. Its `xmin` tells other
		// processes that their folds are of another history (see `origin_of`).
		let opening = serde_json::to_value(first)?;
		changed.entry(first.sequence).or_insert(opening);
		for (sequence, event) in changed {
			let sequence = i64::try_from(sequence)
				.map_err(|_| Error::Internal("Journal sequence exhausted".into()))?;
			lock_order::execute_update_for_mode(
				tx,
				LockResource::SubnodeJournalEvents,
				vec![LockKey::Uuid(self.subnode)],
				LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value("event", event)
						.and_where(Expr::col("subnode").eq(Expr::value(self.subnode)))
						.and_where(Expr::col("sequence").eq(sequence));
				},
			)
			.await?;
		}
		let fold = |events: &[Event]| {
			journal::fold(events)
				.map_err(|reason| Error::Internal(format!("Invalid Subnode Journal: {reason:?}")))
		};
		let (before, after) = (fold(&before)?, fold(&after)?);
		self.project(tx, &before, &after).await
	}

	async fn remove_item(
		&self,
		tx: &mut dyn TransactionExecutor,
		name: &str,
		id: &str,
	) -> Result<()> {
		let (sql, values) = Query::delete()
			.from_table(Alias::new("subnode_journal_items"))
			.and_where(Expr::col("subnode").eq(Expr::value(self.subnode)))
			.and_where(Expr::col("queue").eq(name.to_owned()))
			.and_where(Expr::col("item").eq(id.to_owned()))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}
}
