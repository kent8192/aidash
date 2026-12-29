//! The committed folds this process keeps, one for each Subnode Journal it
//! reads (ADR 0116).
//!
//! PostgreSQL decides on every read whether a fold still holds. A Journal only
//! grows, except that an erasure rewrites its events (ADR 0243) and a restore
//! can replace them. Either gives a row another `xmin`, so a fold remembers that
//! of the first event and of the last one it contains. One statement returns
//! both together with the later events, so they all come from one snapshot.
use super::*;
use aidash_domain::topology::journal::Change;
use reinhardt::{
	db::orm::QueryRow,
	query::{Condition, Order, SimpleExpr},
};
use std::{
	sync::{Arc, Mutex, MutexGuard, PoisonError},
	time::{Duration, Instant},
};

#[cfg(test)]
mod tests;

/// Bytes of state, as JSON, that one process keeps.
const CAPACITY: usize = 64 << 20;
/// Charged for each fold on top of its state. This also bounds their number.
const OVERHEAD: usize = 64 << 10;
/// How long an unread fold stays. The shared cache has the same default.
const IDLE: Duration = Duration::from_secs(300);

static FOLDS: Mutex<Folds> = Mutex::new(Folds::new(CAPACITY));

fn folds() -> MutexGuard<'static, Folds> {
	FOLDS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A Journal folded as far as its reader can see it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Folded {
	pub state: Arc<State>,
	/// The Subnode that Management allocated for the latest applied Topology.
	pub management_subnode: Option<Uuid>,
}

impl Folded {
	/// Fold `rows` on top. Without any, the state stays shared.
	pub(crate) fn extended(self, stream: &Stream, rows: Vec<JournalEvent>) -> Result<Self> {
		if rows.is_empty() {
			return Ok(self);
		}
		let mut state = Arc::unwrap_or_clone(self.state);
		let mut management_subnode = self.management_subnode;
		for (event, management) in stream.decode_with_management(rows)? {
			state = state
				.appended(&event)
				.map_err(|why| Error::Internal(format!("Corrupt Subnode Journal: {why}")))?;
			if matches!(event.change, Change::TopologyApplied(_)) {
				management_subnode = management;
			}
		}
		Ok((state, management_subnode).into())
	}

	/// Fold `rows` that this transaction has staged. They were decided on a
	/// Journal that another writer may have extended since.
	pub(super) fn with_staged(self, stream: &Stream, rows: Vec<JournalEvent>) -> Result<Self> {
		if let Some(first) = rows.first()
			&& i64::try_from(self.state.sequence + 1).ok() != Some(first.sequence)
		{
			return Err(batch::conflict());
		}
		self.extended(stream, rows)
	}
}

impl From<(State, Option<Uuid>)> for Folded {
	fn from((state, management_subnode): (State, Option<Uuid>)) -> Self {
		Self {
			state: Arc::new(state),
			management_subnode,
		}
	}
}

/// The size of a state as JSON, or up to twice that. Measuring reads the whole
/// state, so it waits until the events since the last time could have doubled it.
#[derive(Clone, Copy, Default)]
struct Size {
	measured: usize,
	added: usize,
}

impl Size {
	fn grown(self, events: usize, state: &State) -> Result<Self> {
		let added = self.added + events;
		if added <= self.measured {
			return Ok(Self { added, ..self });
		}
		Ok(Self {
			measured: serde_json::to_vec(state)?.len(),
			added: 0,
		})
	}

	fn bytes(self) -> usize {
		OVERHEAD + self.measured + self.added
	}
}

/// A committed prefix of a Journal, and the rows it was folded from.
#[derive(Clone)]
struct Fold {
	/// See [`origin_of`].
	origin: String,
	sequence: i64,
	/// `xmin` of the event at `sequence`.
	version: String,
	folded: Folded,
	size: Size,
}

impl Fold {
	/// Whether `rows` start with the event this fold ends with.
	fn continues_in(&self, rows: &[Stored]) -> bool {
		rows.first().is_some_and(|row| {
			row.event.sequence == self.sequence
				&& row.mark.version == self.version
				&& row.mark.origin.as_ref() == Some(&self.origin)
		})
	}
}

struct Kept {
	fold: Fold,
	used: Instant,
}

struct Folds {
	capacity: usize,
	kept: BTreeMap<Stream, Kept>,
}

impl Folds {
	const fn new(capacity: usize) -> Self {
		Self {
			capacity,
			kept: BTreeMap::new(),
		}
	}

	/// Drop what nobody has read for [`IDLE`], and find the fold of `stream`.
	fn get(&mut self, stream: &Stream) -> Option<Fold> {
		let now = Instant::now();
		self.kept
			.retain(|_, kept| now.duration_since(kept.used) <= IDLE);
		let kept = self.kept.get_mut(stream)?;
		kept.used = now;
		Some(kept.fold.clone())
	}

	/// Keep `fold`, unless a reader that got at least as far came first. Returns
	/// what had to go, so that a large state is freed after the lock.
	fn publish(&mut self, stream: &Stream, fold: Fold) -> Vec<Kept> {
		if self.kept.get(stream).is_some_and(|kept| {
			kept.fold.origin == fold.origin && kept.fold.sequence >= fold.sequence
		}) {
			return Vec::new();
		}
		let used = Instant::now();
		let mut gone = Vec::from_iter(self.kept.insert(stream.clone(), Kept { fold, used }));
		// The new fold stays even if it is too large by itself. Its stream is the
		// one that would take the longest to read again.
		while self.bytes() > self.capacity {
			let Some(oldest) = self
				.kept
				.iter()
				.filter(|(other, _)| *other != stream)
				.min_by_key(|(_, kept)| kept.used)
				.map(|(other, _)| other.clone())
			else {
				break;
			};
			gone.extend(self.kept.remove(&oldest));
		}
		gone
	}

	/// Drop `fold`, which PostgreSQL contradicted, but not one that replaced it.
	fn forget(&mut self, stream: &Stream, fold: &Fold) {
		if self
			.kept
			.get(stream)
			.is_some_and(|kept| Arc::ptr_eq(&kept.fold.folded.state, &fold.folded.state))
		{
			self.kept.remove(stream);
		}
	}

	fn bytes(&self) -> usize {
		self.kept.values().map(|kept| kept.fold.size.bytes()).sum()
	}
}

/// A stored event. It is JSON null in the row that a fold already ends with.
struct Stored {
	event: JournalEvent,
	mark: Mark,
}

#[derive(Deserialize)]
struct Mark {
	/// See [`origin_of`]. Only in the first row of each stream.
	origin: Option<String>,
	version: String,
	/// See [`committed_before`].
	committed: bool,
}

/// Whether the row was there before the reading transaction got an XID. None of
/// its own rows was. Nor, to be safe, was one that a later transaction has
/// committed since. `native::committed_row` tells these two apart, but it raises
/// an error for a row that is 2^31 transactions old (#2795).
fn committed_before(table: &str) -> SimpleExpr {
	Expr::cust(format!(
		"COALESCE(age({table}.xmin) > age(pg_current_xact_id_if_assigned()::xid), TRUE)"
	))
	.into()
}

/// Names the history that the Journal of `subnode` belongs to, by the server
/// that stores it and the `xmin` of its first event. `NULL` while that event is
/// not [`committed_before`].
pub(crate) fn origin_of(subnode: (&'static str, &'static str)) -> SimpleExpr {
	// orm-query-exception: a subquery on the outer row. Reinhardt Query has no
	// typed expression for these functions.
	Expr::subquery(
		Query::select()
			.expr(Expr::cust(
				"current_database() || '/' || extract(epoch FROM pg_postmaster_start_time())
 || '/' || opening.xmin",
			))
			.from_as(Alias::new("subnode_journal_events"), Alias::new("opening"))
			.and_where(Expr::col(("opening", "subnode")).equals(subnode))
			.and_where(Expr::col(("opening", "sequence")).eq(1_i64))
			.and_where(committed_before("opening"))
			.to_owned(),
	)
	.into()
}

/// Read each stream from the event its fold ends with, or from the first one.
async fn read_after(
	tx: &mut dyn TransactionExecutor,
	streams: &BTreeSet<&Stream>,
	known: &BTreeMap<&Stream, Fold>,
) -> Result<BTreeMap<Uuid, Vec<Stored>>> {
	const TABLE: &str = "subnode_journal_events";
	let folded = Expr::tuple(["subnode", "sequence"].map(Expr::col)).is_in(known.iter().map(
		|(stream, fold)| Expr::tuple([Expr::value(stream.subnode), Expr::value(fold.sequence)]),
	));
	let first_row = folded.clone().or(Expr::col("sequence").eq(1_i64));
	let mut wanted = Condition::any();
	for stream in streams {
		wanted = wanted.add(
			Expr::col("subnode")
				.eq(Expr::value(stream.subnode))
				.and(Expr::col("tenant").eq(Expr::value(stream.tenant.clone())))
				.and(Expr::col("sequence").gte(known.get(stream).map_or(1, |fold| fold.sequence)))
				// Excludes nothing. The planner takes a range whose end it cannot
				// know for a short one and uses the index. For an open range it
				// may expect a third of the Journal, and scan the whole table if
				// this Journal is most of it.
				.and(Expr::col("sequence").lte(Expr::cust(format!("(SELECT {})", i64::MAX)))),
		);
	}
	// orm-query-exception: reads `xmin`, and each stream from a row of its own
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
			]
			.map(Alias::new),
		)
		.expr_as(
			Expr::case()
				.when(folded, Expr::cust("NULL"))
				.else_result(Expr::col("event")),
			Alias::new("event"),
		)
		.expr_as(
			Expr::case()
				.when(first_row, origin_of((TABLE, "subnode")))
				.build(),
			Alias::new("origin"),
		)
		.expr_as(Expr::cust("xmin::text"), Alias::new("version"))
		.expr_as(committed_before(TABLE), Alias::new("committed"))
		.from(Alias::new(TABLE))
		.cond_where(wanted)
		.order_by(Alias::new("subnode"), Order::Asc)
		.order_by(Alias::new("sequence"), Order::Asc)
		.build(PostgresQueryBuilder);
	let mut rows = BTreeMap::<Uuid, Vec<Stored>>::new();
	for row in tx.fetch_all(&sql, convert_values(values)).await? {
		let row = QueryRow::from_backend_row(row).data;
		let mark = Mark::deserialize(&row)?;
		let event: JournalEvent = serde_json::from_value(row)?;
		rows.entry(event.subnode)
			.or_default()
			.push(Stored { event, mark });
	}
	Ok(rows)
}

/// Fold the stored events of `streams` that this transaction can see, without
/// those it has only staged.
pub(super) async fn stored(
	tx: &mut dyn TransactionExecutor,
	streams: &[Stream],
) -> Result<BTreeMap<Uuid, Folded>> {
	let mut known: BTreeMap<&Stream, Fold> = {
		let mut kept = folds();
		streams
			.iter()
			.filter_map(|stream| Some((stream, kept.get(stream)?)))
			.collect()
	};
	let mut result = BTreeMap::new();
	let mut unread: BTreeSet<&Stream> = streams.iter().collect();
	while !unread.is_empty() {
		let mut rows = read_after(tx, &unread, &known).await?;
		let mut replaced = BTreeSet::new();
		for stream in unread {
			let rows = rows.remove(&stream.subnode).unwrap_or_default();
			let fold = known.remove(stream);
			if let Some(fold) = &fold
				&& !fold.continues_in(&rows)
			{
				// Without an origin the reader may only have an older snapshot, or
				// have rewritten the Journal itself. Others can still use the fold.
				if rows.first().is_some_and(|row| row.mark.origin.is_some()) {
					folds().forget(stream, fold);
				}
				replaced.insert(stream);
			} else {
				result.insert(stream.subnode, continued(stream, fold, rows)?);
			}
		}
		unread = replaced;
	}
	Ok(result)
}

/// Extend `fold` by `rows` and keep the committed part for later reads. Events
/// that may be this transaction's own go on top of a copy.
fn continued(stream: &Stream, fold: Option<Fold>, mut rows: Vec<Stored>) -> Result<Folded> {
	let origin = rows.first().and_then(|row| row.mark.origin.clone());
	let (mut folded, size) = match fold {
		Some(fold) => {
			// The event that the fold ends with.
			rows.remove(0);
			(fold.folded, fold.size)
		}
		None => Default::default(),
	};
	let committed = match origin {
		Some(_) => rows.iter().take_while(|row| row.mark.committed).count(),
		None => 0,
	};
	let own = rows.split_off(committed);
	if let Some(origin) = origin
		&& let Some(last) = rows.last()
	{
		let (sequence, version) = (last.event.sequence, last.mark.version.clone());
		let added = rows
			.iter()
			.map(|row| row.event.event.0.to_string().len())
			.sum();
		folded = folded.extended(stream, events(rows))?;
		let fold = Fold {
			origin,
			sequence,
			version,
			size: size.grown(added, &folded.state)?,
			folded: folded.clone(),
		};
		let gone = folds().publish(stream, fold);
		drop(gone);
	}
	folded.extended(stream, events(own))
}

fn events(rows: Vec<Stored>) -> Vec<JournalEvent> {
	rows.into_iter().map(|row| row.event).collect()
}
