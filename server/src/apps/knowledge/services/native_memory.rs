//! Native memory composition; every public operation acquires a current authority lease.
pub use super::super::repositories::bank_settings::Settings as BankSettings;
use super::super::repositories::{access::Lease, native_memory as repository, units};
use crate::{
	Error, Result,
	authorization::{
		access::{Access, Posture},
		identity::{Actor, HttpSession},
	},
	database::native,
	federation::Federation,
	store::Store,
};
use aidash_application::memory::start_recall_content;
use aidash_domain::{memory::*, registry::EntityRef};
use icu_segmenter::WordSegmenter;
use reinhardt::{
	injectable,
	query::{
		Alias, Condition, Expr, ExprTrait, Order, PostgresQueryBuilder, Query,
		QueryStatementBuilder,
	},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

#[derive(Clone)]
pub struct NativeMemory {
	runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> NativeMemory {
	NativeMemory { runtime }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadBank {
	pub provider: EntityRef,
	pub bank: Bank,
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateParticipant {
	pub agent: EntityRef,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpgradeParticipant {
	pub agent: EntityRef,
	pub expected_revision: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Participant {
	pub id: Uuid,
	pub bank: Bank,
	pub agent: EntityRef,
	pub revision: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Operation {
	pub operation_id: Uuid,
	pub provider: EntityRef,
	pub bank: Bank,
	pub action: Action,
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
	Pin {
		id: Uuid,
	},
	Unpin {
		id: Uuid,
	},
	Reactivate {
		id: Uuid,
	},
	Dormant,
	RecallIncludingDormant {
		query: RecallQuery,
	},
	Recall {
		query: RecallQuery,
	},
	Reflect {
		query: RecallQuery,
	},
	Retain {
		text: String,
		evidence: Vec<Evidence>,
	},
	Learn {
		run: Evidence,
	},
	Derive {
		mutation: Mutation,
		kind: Kind,
		sources: Vec<Evidence>,
	},
	Review {
		id: Uuid,
		expected_revision: i64,
		mutation: Option<Mutation>,
	},
	Publish {
		source: Evidence,
		mutation: Mutation,
	},
	ConfigureBank {
		expected_revision: i64,
	},
	Settings,
	Jobs {
		after: Option<Uuid>,
	},
	Usage {
		after: Option<Uuid>,
	},
	Reindex {
		expected_index_revision: i64,
	},
	Candidates,
	Inspect {
		after: Option<Uuid>,
	},
	History {
		id: Uuid,
		expected_revision: i64,
		before: Option<i64>,
	},
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "result", content = "value", rename_all = "snake_case")]
pub enum Outcome {
	Recall(Recall),
	Reflection(Reflection),
	Units(Vec<Unit>),
	/// The units a retain request stored, and how many extracted facts were
	/// dropped because they could not be admitted (#1163).
	Retained {
		units: Vec<Unit>,
		dropped: usize,
	},
	Candidates(Vec<Candidate>),
	Reviewed(Option<Box<Unit>>),
	Settings(Option<BankSettings>),
	Inspection(super::memory_administration::Inspection),
	History(Vec<super::memory_administration::History>),
	Jobs(super::memory_administration::JobPage),
	Usage(super::memory_administration::UsagePage),
}
impl Action {
	fn permission(&self) -> &'static str {
		match self {
			Self::Pin { .. } | Self::Unpin { .. } => "memory.pin",
			Self::Reactivate { .. } => "memory.reactivate",
			Self::Dormant | Self::RecallIncludingDormant { .. } => "memory.read_dormant",
			Self::Recall { .. } => "memory.read",
			Self::Reflect { .. } => "memory.reflect",
			Self::Retain { .. } => "memory.write",
			Self::Learn { .. } => "memory.candidate.propose",
			Self::Derive { .. } => "memory.derive",
			Self::Review { .. } => "memory.candidate.review",
			Self::Publish { .. } => "memory.publish",
			Self::ConfigureBank { .. } => "memory.configure",
			Self::Settings => "memory.read",
			Self::Reindex { .. } => "memory.index.manage",
			Self::Candidates => "memory.candidate.read",
			Self::Inspect { .. }
			| Self::History { .. }
			| Self::Jobs { .. }
			| Self::Usage { .. } => "memory.history.read",
		}
	}
	fn writes(&self) -> bool {
		!matches!(
			self,
			Self::Recall { .. }
				| Self::Dormant
				| Self::RecallIncludingDormant { .. }
				| Self::Reflect { .. }
				| Self::Candidates
				| Self::Settings
				| Self::Inspect { .. }
				| Self::History { .. }
				| Self::Jobs { .. }
				| Self::Usage { .. }
		)
	}
	/// Whether the action reads or writes Units, and so checks their sources.
	fn uses_units(&self) -> bool {
		!matches!(
			self,
			Self::Settings | Self::Jobs { .. } | Self::Usage { .. } | Self::ConfigureBank { .. }
		)
	}
	/// Sources the request itself names, beyond those of the bank's Units.
	fn sources(&self) -> Vec<Evidence> {
		let mut sources = Vec::new();
		let mutation = match self {
			Self::Retain { evidence, .. } => {
				sources.extend_from_slice(evidence);
				None
			}
			Self::Learn { run } => {
				sources.push(run.clone());
				None
			}
			Self::Derive {
				mutation,
				sources: derived,
				..
			} => {
				sources.extend_from_slice(derived);
				Some(mutation)
			}
			Self::Publish { source, mutation } => {
				sources.push(source.clone());
				Some(mutation)
			}
			Self::Review { mutation, .. } => mutation.as_ref(),
			_ => None,
		};
		for change in mutation.iter().flat_map(|mutation| &mutation.changes) {
			if let Change::Add { content, .. } | Change::Correct { content, .. } = change {
				sources.extend_from_slice(&content.evidence);
			}
		}
		sources
	}
}

/// Closed authority snapshot opened in fresh short-lived transactions per
/// Memory Read/Write phase so no database transaction spans a provider call
/// (ADR 0234).
pub(crate) struct SavedLease {
	pub authority: serde_json::Value,
	pub proof: bool,
	/// `None` for a lease that no Subject's authority limits.
	pub posture: Option<Posture>,
	/// The browser sign-in of the caller. Every phase needs it to be current.
	session: Option<HttpSession>,
	unconfirmed: std::sync::Mutex<aidash_domain::unconfirmed::Tally>,
}

impl SavedLease {
	pub(crate) fn from_scoped(lease: &mut Lease<'_>) -> Result<Self> {
		Ok(Self {
			authority: lease.saved()?,
			proof: lease.proof(),
			posture: lease.access().map(|access| access.posture()),
			session: lease
				.access()
				.and_then(|access| access.identity.http_session.clone()),
			unconfirmed: std::sync::Mutex::new(aidash_domain::unconfirmed::Tally::new()),
		})
	}

	/// Save the authority of `access` and end its transaction.
	pub(crate) async fn from_access(mut access: Access) -> Result<Self> {
		let saved = Self::from_scoped(&mut Lease::Inherited(&mut access));
		access.finish(saved).await
	}

	/// Work as the caller that saved this lease did, not as the worker a saved
	/// job is restored as.
	async fn resume(&self, lease: &mut Lease<'_>) -> Result<()> {
		if let (Some(posture), Some(access)) = (&self.posture, lease.access()) {
			access.resume_posture(posture).await?;
		}
		Ok(())
	}

	pub(crate) async fn scoped<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		thread: Uuid,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		let work = async |lease: &mut Lease<'_>| {
			self.resume(lease).await?;
			let result = work(lease).await;
			self.drain(lease);
			result
		};
		Lease::scoped_resume(
			outside,
			store,
			self.authority.clone(),
			self.session.clone(),
			thread,
			self.proof,
			work,
		)
		.await
	}

	pub(crate) fn scoped_boxed<'o, T: Send + 'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		store: &'o Store,
		thread: Uuid,
		work: impl for<'l, 'a> FnOnce(
			&'l mut Lease<'a>,
			aidash_application::outside_tx::Within<'a, 'o>,
		) -> futures_util::future::BoxFuture<'l, Result<T>>
		+ Send
		+ 'o,
	) -> futures_util::future::BoxFuture<'o, Result<T>> {
		Lease::scoped_resume_boxed(
			outside,
			store,
			self.authority.clone(),
			self.session.clone(),
			thread,
			self.proof,
			move |lease, within| {
				Box::pin(async move {
					self.resume(lease).await?;
					let result = work(lease, within).await;
					self.drain(lease);
					result
				})
			},
		)
	}

	pub(crate) fn drain(&self, lease: &mut Lease<'_>) {
		let tally = lease.take_unconfirmed();
		if !tally.is_empty() {
			self.unconfirmed.lock().unwrap().merge(tally);
		}
	}

	pub(crate) fn take_unconfirmed(&self) -> aidash_domain::unconfirmed::Tally {
		std::mem::take(&mut *self.unconfirmed.lock().unwrap())
	}
}

pub async fn operate(store: &Store, actor: &Actor, input: Operation) -> Result<Outcome> {
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			if matches!(
				input.action,
				Action::Settings
					| Action::Inspect { .. }
					| Action::History { .. }
					| Action::Jobs { .. }
					| Action::Usage { .. }
			) {
				let saved =
					Lease::scoped(outside, store, actor, input.bank.thread, async |lease| {
						SavedLease::from_scoped(lease)
					})
					.await?;
				return operate_in(store, outside, &saved, input, None).await;
			}
			// Establish the empty bank before the independently committed model ledger
			// can reference it. No source knowledge is admitted by this initialization.
			let saved = Lease::scoped(
				outside,
				store,
				actor,
				input.bank.thread,
				async |initialization| {
					if matches!(
						input.action,
						Action::Pin { .. } | Action::Unpin { .. } | Action::Reactivate { .. }
					) {
						super::super::repositories::candidates::human(initialization)?;
					}
					repository::lock_thread(initialization, input.bank.thread, true).await?;
					if let Some(id) =
						repository::bank_id(initialization, &input.bank, false).await?
						&& super::super::repositories::bank_settings::is_unset(initialization, id)
							.await?
					{
						repository::claim_bank_by_id(initialization, id).await?;
					}
					scope_for_operation(
						store,
						initialization,
						&input.bank,
						input.action.permission(),
						&input.provider,
						matches!(input.action, Action::ConfigureBank { .. }),
					)
					.await?;
					if !matches!(input.action, Action::ConfigureBank { .. }) {
						bank_provider(initialization, &input.bank, &input.provider).await?;
					}
					if input.bank.participant.is_none()
						&& super::super::repositories::bank_settings::get(
							initialization,
							&input.bank,
						)
						.await?
						.is_none()
					{
						scope_for_operation(
							store,
							initialization,
							&input.bank,
							"memory.configure",
							&input.provider,
							matches!(input.action, Action::ConfigureBank { .. }),
						)
						.await?;
					}
					policy(initialization, &input.bank.tenant, &input.provider).await?;
					repository::bank_id(initialization, &input.bank, true).await?;
					if !matches!(input.action, Action::ConfigureBank { .. }) {
						super::super::repositories::bank_settings::ensure(
							initialization,
							&input.bank,
							&input.provider,
						)
						.await?;
					}
					SavedLease::from_scoped(initialization)
				},
			)
			.await?;
			operate_in(store, outside, &saved, input, None).await
		},
	))
	.await
}
pub(crate) async fn operate_in(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	saved: &SavedLease,
	input: Operation,
	run: Option<Uuid>,
) -> Result<Outcome> {
	let thread = input.bank.thread;
	let mut delivered = Vec::new();
	let outcome = operate_staged(store, outside, saved, input, run, &mut delivered).await?;
	if let Some(run) = run
		&& !delivered.is_empty()
	{
		saved
			.scoped(outside, store, thread, async |lease| {
				super::super::repositories::memory_reads::record(lease, run, &delivered).await
			})
			.await?;
	} else if run.is_none() && !delivered.is_empty() {
		// Direct local API Deliveries have no Run journal and therefore no Usage
		// count, but still reactivate successfully delivered Dormant Units.
		delivered.sort_by_key(|unit| unit.id);
		saved
			.scoped(outside, store, thread, async |lease| {
				for unit in &delivered {
					super::super::repositories::memory_decay::reactivate(lease, unit.id).await?;
				}
				Ok(())
			})
			.await?;
	}
	Ok(outcome)
}

/// The Retry Cycle of the Run a memory operation serves (ADR 0057). Work
/// outside a Run, such as the direct API or an engine job, stays in cycle 0.
async fn retry_cycle(lease: &mut Lease<'_>, run: Option<Uuid>) -> Result<i32> {
	let Some(run) = run else {
		return Ok(0);
	};
	native::query_scalar(
		&Query::select()
			.column(Alias::new("semantic_retry_cycle"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **lease.tx())
	.await
}

/// Stage source roots until the entire tool or combined inference context succeeds.
pub(crate) async fn operate_staged(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	saved: &SavedLease,
	input: Operation,
	run: Option<Uuid>,
	delivered: &mut Vec<Unit>,
) -> Result<Outcome> {
	operate_staged_in(store, outside, saved, input, run, delivered, None).await
}

struct TaskStartSearch<'a> {
	keywords: &'a [&'a str],
	scores: &'a mut HashMap<Uuid, i32>,
}

/// How many times a read that conflicted after leaving the database for a
/// provider call runs again from a new snapshot (ADR 0224). Model and
/// embedding outputs replay from the operation ledger, so a repeated call
/// with the same input costs no second request.
pub(crate) const MEMORY_READ_ATTEMPTS: usize = 3;

/// A memory operation reads in one transaction, leaves the database for
/// each model or embedding call and comes back to deliver or write (ADR
/// 0234). Delivery rechecks the bank, the policy and the authority it read
/// before: a writer that moved the bank in between makes a read conflict,
/// and the read runs again from a new snapshot. A write that conflicts
/// returns the conflict, as a compare-and-set does.
async fn operate_staged_in(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	saved: &SavedLease,
	input: Operation,
	run: Option<Uuid>,
	delivered: &mut Vec<Unit>,
	mut start_search: Option<TaskStartSearch<'_>>,
) -> Result<Outcome> {
	let mut attempt = 1;
	loop {
		let mark = delivered.len();
		let mut reopened = false;
		let result = operate_staged_held(
			store,
			outside,
			saved,
			input.clone(),
			run,
			delivered,
			start_search.as_mut().map(|search| TaskStartSearch {
				keywords: search.keywords,
				scores: &mut *search.scores,
			}),
			&mut reopened,
		)
		.await;
		match result {
			Err(Error::Conflict(_))
				if reopened && !input.action.writes() && attempt < MEMORY_READ_ATTEMPTS =>
			{
				delivered.truncate(mark);
				if let Some(search) = start_search.as_mut() {
					search.scores.clear();
				}
				attempt += 1;
			}
			result => return result,
		}
	}
}

/// Opens a fresh transaction for each Memory Read/Write phase (ADR 0234):
/// the saved authority again, then the Thread lock the work needs, its
/// permission on the bank, the bank's provider and the same policy.
pub(crate) struct Rejoin<'a> {
	pub store: &'a Store,
	pub saved: &'a SavedLease,
	pub bank: &'a Bank,
	pub provider: &'a EntityRef,
	pub permission: &'a str,
	pub writes: bool,
	/// Sources the work checks beyond those of the bank's Units.
	pub sources: &'a [Evidence],
	pub policy: &'a Policy,
}

impl super::super::repositories::memory_scope::PhaseLease for Rejoin<'_> {
	fn with_lease<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		writes: bool,
		work: Box<
			dyn for<'l, 'a> FnOnce(
					&'l mut Lease<'a>,
					aidash_application::outside_tx::Within<'a, 'o>,
				) -> futures_util::future::BoxFuture<'l, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		self.saved.scoped_boxed(
			outside,
			self.store,
			self.bank.thread,
			move |lease, within| {
				Box::pin(async move {
					repository::lock_thread(lease, self.bank.thread, writes || self.writes).await?;
					repository::hold_bank(lease, self.bank, self.sources, None, self.writes)
						.await?;
					scope_for_operation(
						self.store,
						lease,
						self.bank,
						self.permission,
						self.provider,
						false,
					)
					.await?;
					bank_provider(lease, self.bank, self.provider).await?;
					if policy(lease, &self.bank.tenant, self.provider).await? != *self.policy {
						return Err(Error::Conflict(
							"memory policy changed during a provider call".into(),
						));
					}
					work(lease, within).await
				})
			},
		)
	}

	fn drain(&self, lease: &mut Lease<'_>) {
		self.saved.drain(lease);
	}
}

#[allow(clippy::too_many_arguments)]
async fn operate_staged_held(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	saved: &SavedLease,
	input: Operation,
	run: Option<Uuid>,
	delivered: &mut Vec<Unit>,
	start_search: Option<TaskStartSearch<'_>>,
	reopened: &mut bool,
) -> Result<Outcome> {
	use super::super::repositories::{candidates, memory_scope::NativePhases, publications};
	#[allow(clippy::large_enum_variant)]
	enum Prepared {
		Done(Outcome),
		Run {
			policy: Policy,
			models: super::memory_models::PreparedModels,
			cycle: i32,
			learning: Option<(String, Vec<Evidence>)>,
			derive_units: Vec<Unit>,
		},
	}
	let (policy, models, cycle, learning, derive_units) = match saved
		.scoped(outside, store, input.bank.thread, async |lease| {
			repository::lock_thread(lease, input.bank.thread, input.action.writes()).await?;
			let sources = input.action.sources();
			if input.action.uses_units() {
				repository::hold_bank(lease, &input.bank, &sources, run, input.action.writes())
					.await?;
			} else if matches!(input.action, Action::ConfigureBank { .. }) {
				super::super::repositories::bank_settings::claim_for_change(lease, &input.bank)
					.await?;
			}
			scope_for_operation(
				store,
				lease,
				&input.bank,
				input.action.permission(),
				&input.provider,
				matches!(input.action, Action::ConfigureBank { .. }),
			)
			.await?;
			if !matches!(
				input.action,
				Action::ConfigureBank { .. } | Action::Settings
			) {
				bank_provider(lease, &input.bank, &input.provider).await?;
			}
			let policy = policy(lease, &input.bank.tenant, &input.provider).await?;
			let digest =
				aidash_domain::semantic::indexing::content_digest(&serde_json::to_string(&input)?);
			let check_mutation = |mutation: &Mutation| -> Result<()> {
				if mutation.provider != input.provider
					|| mutation.bank != input.bank
					|| mutation.operation_id != input.operation_id
				{
					return Err(Error::Invalid(
						"nested memory mutation differs from its operation binding".into(),
					));
				}
				Ok(())
			};
			match &input.action {
				Action::Pin { id } | Action::Unpin { id } | Action::Reactivate { id } => {
					scope(store, lease, &input.bank, "memory.read").await?;
					let pinned = match input.action {
						Action::Pin { .. } => Some(true),
						Action::Unpin { .. } => Some(false),
						_ => None,
					};
					return Ok(Prepared::Done(Outcome::Units(vec![
						super::super::repositories::memory_decay::control(
							lease,
							&input.bank,
							*id,
							pinned,
							input.operation_id,
							&digest,
						)
						.await?,
					])));
				}
				Action::Dormant => {
					return Ok(Prepared::Done(Outcome::Units(
						repository::list_mode(
							lease,
							&input.bank,
							policy.bounds.max_units,
							policy.bounds.max_graph_visits,
							repository::ListMode::Dormant,
						)
						.await?,
					)));
				}
				Action::ConfigureBank { expected_revision } => {
					candidates::human(lease)?;
					// Private policies follow the explicit Agent version upgrade; shared
					// policies can be changed only by this observed-revision operation.
					if input.bank.participant.is_some() {
						return Err(Error::Invalid(
							"upgrade the logical Agent to change its private policy".into(),
						));
					}
					return Ok(Prepared::Done(Outcome::Settings(Some(
						super::super::repositories::bank_settings::configure(
							lease,
							&input.bank,
							&input.provider,
							*expected_revision,
							input.operation_id,
							policy.retention.max_model_operations,
						)
						.await?,
					))));
				}
				Action::Jobs { after } => {
					return Ok(Prepared::Done(Outcome::Jobs(
						super::memory_administration::jobs(lease, &input.bank, *after).await?,
					)));
				}
				Action::Usage { after } => {
					return Ok(Prepared::Done(Outcome::Usage(
						super::memory_administration::usage(lease, &input.bank, *after).await?,
					)));
				}
				Action::Inspect { after } => {
					return Ok(Prepared::Done(Outcome::Inspection(
						super::super::services::memory_administration::inspect(
							lease,
							&input.bank,
							*after,
							&policy,
						)
						.await?,
					)));
				}
				Action::History {
					id,
					expected_revision,
					before,
				} => {
					return Ok(Prepared::Done(Outcome::History(
						super::memory_administration::history(
							lease,
							&input.bank,
							*id,
							*expected_revision,
							*before,
							&policy,
						)
						.await?,
					)));
				}
				Action::Settings => {
					return Ok(Prepared::Done(Outcome::Settings(
						super::super::repositories::bank_settings::get(lease, &input.bank).await?,
					)));
				}
				Action::Reindex {
					expected_index_revision,
				} => {
					return Ok(Prepared::Done(Outcome::Units(
						super::memory_administration::reindex(
							lease,
							&input,
							&policy,
							*expected_index_revision,
						)
						.await?,
					)));
				}
				Action::Candidates => {
					return Ok(Prepared::Done(Outcome::Candidates(
						candidates::list(lease, &input.bank, &policy.bounds).await?,
					)));
				}
				Action::Review {
					id,
					expected_revision,
					mutation,
				} => {
					if let Some(mutation) = mutation {
						check_mutation(mutation)?;
					}
					return Ok(Prepared::Done(Outcome::Reviewed(
						candidates::review(
							lease,
							&input.bank,
							input.operation_id,
							*id,
							*expected_revision,
							mutation.as_ref(),
							&policy.bounds,
						)
						.await?
						.map(Box::new),
					)));
				}
				Action::Publish { source, mutation } => {
					check_mutation(mutation)?;
					return Ok(Prepared::Done(Outcome::Units(
						publications::publish(lease, source, mutation, &policy.bounds).await?,
					)));
				}
				_ => {}
			}
			// Validate the complete canonical journal before resolving a model or its
			// origin allowance. The caller cannot substitute prose or an arbitrary Run.
			let learning = if let Action::Learn { run: proof } = &input.action {
				Some(
					super::super::repositories::learning::input(
						lease,
						&input.bank,
						proof,
						&policy.bounds,
					)
					.await?,
				)
			} else {
				None
			};
			let model_run = match &input.action {
				Action::Learn {
					run: Evidence::Run { id, .. },
				} => Some(*id),
				_ => run,
			};
			// Tenant widening (#852 decision 6) lets a Run's model roles serve another
			// Thread's built-in bank only to recall from it, never to change it.
			if let Some(id) = model_run
				&& !matches!(input.action, Action::Recall { .. })
			{
				let thread: Uuid = native::query_scalar(
					&Query::select()
						.column(Alias::new("thread_id"))
						.from(Alias::new("task_executions"))
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut **lease.tx())
				.await?;
				if thread != input.bank.thread {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
			}
			let cycle = retry_cycle(lease, run).await?;
			let models = super::memory_models::Models::resolve(
				store,
				lease,
				input.provider.clone(),
				input.bank.clone(),
				policy.clone(),
				input.operation_id,
				digest,
				model_run,
			)
			.await?;
			let derive_units = if let Action::Derive {
				mutation, sources, ..
			} = &input.action
			{
				check_mutation(mutation)?;
				units::current_for_run(
					lease,
					input.bank.thread,
					sources,
					policy.bounds.max_graph_visits,
					model_run,
				)
				.await?;
				let mut derive_units = Vec::new();
				for source in sources {
					let Evidence::Unit { bank, id, revision } = source else {
						return Err(Error::Invalid(
							"derivation reads admitted units only".into(),
						));
					};
					let unit = units::require(lease, *id, false).await?;
					if bank != &input.bank || unit.bank != *bank || unit.revision != *revision {
						return Err(Error::Conflict("derived source changed".into()));
					}
					derive_units.push(unit);
				}
				derive_units
			} else {
				Vec::new()
			};
			Ok(Prepared::Run {
				policy,
				models,
				cycle,
				learning,
				derive_units,
			})
		})
		.await?
	{
		Prepared::Done(outcome) => return Ok(outcome),
		Prepared::Run {
			policy,
			models,
			cycle,
			learning,
			derive_units,
		} => (policy, models, cycle, learning, derive_units),
	};
	let mut models = models.resolve_origins(outside).await?;
	models.work_run = run;
	models.cycle = cycle;
	let engine = aidash_application::memory::Engine {
		provider: &input.provider,
		policy: &policy,
		models: &models,
	};
	let (start_keywords, start_keyword_scores) = match start_search {
		Some(search) => (Some(search.keywords), Some(search.scores)),
		None => (None, None),
	};
	let sources = input.action.sources();
	let rejoin = Rejoin {
		store,
		saved,
		bank: &input.bank,
		provider: &input.provider,
		permission: input.action.permission(),
		writes: input.action.writes(),
		sources: &sources,
		policy: &policy,
	};
	let mut phases = NativePhases {
		store,
		models: &models,
		open: &rejoin,
		delivered,
		start_keyword_scores,
		reopened: false,
	};
	// `?` ends only this block: a refused call must still report that it
	// reopened a transaction, because the caller then reads again.
	let result = async {
		match &input.action {
			Action::RecallIncludingDormant { query } => Ok(Outcome::Recall(
				engine
					.recall_including_dormant(outside, &mut phases, &input.bank, query)
					.await?,
			)),
			Action::Recall { query } => {
				let recall = if let Some(keywords) = start_keywords {
					engine
						.recall_at_task_start(outside, &mut phases, &input.bank, query, keywords)
						.await?
				} else {
					engine
						.recall(outside, &mut phases, &input.bank, query)
						.await?
				};
				Ok(Outcome::Recall(recall))
			}
			Action::Reflect { query } => Ok(Outcome::Reflection(
				engine
					.reflect(outside, &mut phases, &input.bank, query)
					.await?,
			)),
			Action::Retain { text, evidence } => {
				let retained = engine
					.retain(
						outside,
						&mut phases,
						&input.bank,
						input.operation_id,
						text,
						evidence,
					)
					.await?;
				Ok(Outcome::Retained {
					units: retained.units,
					dropped: retained.dropped,
				})
			}
			Action::Learn { run } => {
				let (text, evidence) = learning.expect("validated learning input");
				Ok(Outcome::Candidates(
					engine
						.learn(outside, &mut phases, &input.bank, run, &text, &evidence)
						.await?
						.candidates,
				))
			}
			Action::Derive { mutation, kind, .. } => Ok(Outcome::Units(
				engine
					.maintain(outside, &mut phases, mutation, *kind, &derive_units)
					.await?,
			)),
			_ => unreachable!("non-model operations returned above"),
		}
	}
	.await;
	*reopened = phases.reopened;
	result
}

pub(crate) fn request_id(run: Uuid, key: &str) -> Result<Uuid> {
	let digest =
		aidash_domain::semantic::indexing::content_digest(&serde_json::to_string(&(run, key))?);
	let mut bytes = [0u8; 16];
	for (index, byte) in bytes.iter_mut().enumerate() {
		*byte = u8::from_str_radix(&digest[index * 2..index * 2 + 2], 16)
			.map_err(|_| Error::Invalid("memory request identity".into()))?;
	}
	Ok(Uuid::from_bytes(bytes))
}
pub(crate) async fn run_mutate(
	store: &Store,
	lease: &mut Lease<'_>,
	run: &aidash_domain::Run,
	key: &str,
	changes: &[Change],
) -> Result<Vec<Unit>> {
	if !run.is_local(store.deployment.as_str()) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::LocalRunOnly,
		));
	}
	// Before `lock_thread`, so `subnodes` is locked before `threads`.
	crate::apps::execution::repositories::subnodes::require_writable(lease.tx(), run.thread_id)
		.await?;
	repository::lock_thread(lease, run.thread_id, true).await?;
	let mutation_of = |bank, provider| -> Result<Mutation> {
		Ok(Mutation {
			operation_id: request_id(run.id, key)?,
			provider,
			bank,
			changes: changes.to_vec(),
		})
	};
	// An admitted Run's bank is claimed before its binding is read, because the
	// binding ranks after the bank. A first use admits the binding below.
	let mut held = None;
	if let Some((bank, provider)) =
		super::super::repositories::bindings::preview(lease, &run.metadata()).await?
	{
		let mutation = mutation_of(bank, provider)?;
		held = Some((
			hold_mutation(lease, &mutation, Some(run.id)).await?,
			mutation,
		));
	}
	let binding = super::super::repositories::bindings::for_run(store, lease, run)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let (held, mutation) = match held {
		Some((held, mutation)) => {
			if mutation.bank != binding.bank || mutation.provider != binding.provider {
				return Err(Error::Conflict("Run memory binding changed".into()));
			}
			(held, mutation)
		}
		None => {
			let mutation = mutation_of(binding.bank, binding.provider)?;
			(
				hold_mutation(lease, &mutation, Some(run.id)).await?,
				mutation,
			)
		}
	};
	scope(store, lease, &mutation.bank, "memory.write").await?;
	bank_provider(lease, &mutation.bank, &mutation.provider).await?;
	let policy = policy(lease, &mutation.bank.tenant, &mutation.provider).await?;
	let projection = held.preload_projection(lease, &mutation, &policy).await?;
	// Model tools may only change content with their provider's non-attesting
	// status. Check targets under the
	// same Thread mutation lock as CAS; supplied replacement content cannot
	// downgrade an existing human verification or bypass it through deletion.
	let model_status = if mutation.provider.id
		== aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
		&& mutation.provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION
	{
		Verification::Recorded
	} else {
		Verification::Unverified
	};
	for change in &mutation.changes {
		if let Change::Add { content, .. } | Change::Correct { content, .. } = change
			&& content.verification != model_status
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		if model_status == Verification::Recorded
			&& let Change::Add { content, .. } | Change::Correct { content, .. } = change
			&& !content.evidence.iter().any(
				|source| matches!(source, Evidence::JournalRange { run_id, .. } if *run_id == run.id),
			) {
			return Err(Error::Invalid(
				"built-in memory requires the current Run's Journal range".into(),
			));
		}
		if let Change::Correct { id, .. } | Change::Delete { id, .. } = change {
			let existing = units::require(lease, *id, true).await?;
			if existing.bank != mutation.bank {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			if existing.content.verification != model_status {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
		}
	}
	validate_direct_mutation(lease, &mutation, &policy).await?;
	repository::mutate_by_agent(lease, &mutation, &policy.bounds, projection).await
}
pub(crate) async fn run_recall(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	saved: &SavedLease,
	run: &aidash_domain::Run,
	key: &str,
	query: RecallQuery,
	reflect: bool,
) -> Result<Outcome> {
	if !run.is_local(store.deployment.as_str()) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::LocalRunOnly,
		));
	}
	let binding = saved
		.scoped(outside, store, run.thread_id, async |lease| {
			// The binding below ranks after the Thread its bank belongs to.
			repository::lock_thread(lease, run.thread_id, false).await?;
			super::super::repositories::bindings::for_run(store, lease, run).await
		})
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	if !reflect
		&& binding.provider.id == aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
		&& binding.provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION
	{
		return run_shared_recall(store, outside, saved, run, &query, key, None).await;
	}
	operate_in(
		store,
		outside,
		saved,
		Operation {
			operation_id: request_id(run.id, key)?,
			provider: binding.provider,
			bank: binding.bank,
			action: if reflect {
				Action::Reflect { query }
			} else {
				Action::Recall { query }
			},
		},
		Some(run.id),
	)
	.await
}

mod source_queries;
pub(crate) use source_queries::run_source_query;

#[allow(dead_code)] // Retained for PR 14 Hindsight retirement; active startup uses L0.
const START_RECALL_MAX_TERMS: usize = 16;
#[allow(dead_code)] // Retained for PR 14 Hindsight retirement; active startup uses L0.
const START_RECALL_MIN_TERM_CHARS: usize = 2;
const SHARED_RECALL_MAX_RESULTS: usize = 8;

#[allow(dead_code)] // Retained for PR 14 Hindsight retirement; active startup uses L0.
fn start_recall_keywords(text: &str) -> Vec<&str> {
	let mut seen = HashSet::new();
	let segmenter = WordSegmenter::new_dictionary(Default::default());
	let mut start = 0;
	segmenter
		.segment_str(text)
		.map(|end| {
			let word = &text[start..end];
			start = end;
			word
		})
		.flat_map(|word| word.split(|ch: char| !ch.is_alphanumeric()))
		.filter(|term| {
			term.chars().take(START_RECALL_MIN_TERM_CHARS).count() == START_RECALL_MIN_TERM_CHARS
		})
		.filter(|term| seen.insert(term.to_lowercase()))
		.take(START_RECALL_MAX_TERMS)
		.collect()
}

/// Search once at Run start. Published banks in this Node participate,
/// plus the same Agent's authorized history if the Tenant opted into that scope.
#[allow(dead_code)] // Retained for PR 14 Hindsight retirement; active startup uses L0.
pub(crate) async fn run_start_recall(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	saved: &SavedLease,
	run: &aidash_domain::Run,
	query: RecallQuery,
) -> Result<Outcome> {
	let keywords = start_recall_keywords(&query.text);
	if keywords.is_empty() {
		return Ok(Outcome::Recall(Recall::Empty));
	}
	run_shared_recall(store, outside, saved, run, &query, "start", Some(&keywords)).await
}

/// Each bank's recall runs in short Read/Write phases around its provider
/// calls (ADR 0234). A Unit delivered from one bank can change while the next
/// bank is recalled; recording the reads then conflicts, and the shared recall
/// runs again from new snapshots.
async fn run_shared_recall(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	saved: &SavedLease,
	run: &aidash_domain::Run,
	query: &RecallQuery,
	key: &str,
	start_keywords: Option<&[&str]>,
) -> Result<Outcome> {
	let mut attempt = 1;
	loop {
		match run_shared_recall_once(store, outside, saved, run, query, key, start_keywords).await {
			Err(Error::Conflict(_)) if attempt < MEMORY_READ_ATTEMPTS => attempt += 1,
			result => return result,
		}
	}
}

async fn run_shared_recall_once(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	saved: &SavedLease,
	run: &aidash_domain::Run,
	query: &RecallQuery,
	key: &str,
	start_keywords: Option<&[&str]>,
) -> Result<Outcome> {
	if !run.is_local(store.deployment.as_str()) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::LocalRunOnly,
		));
	}
	let (binding, scope, bounds, banks) = saved
		.scoped(outside, store, run.thread_id, async |lease| {
			// The binding below ranks after the Thread its bank belongs to.
			repository::lock_thread(lease, run.thread_id, false).await?;
			let binding = super::super::repositories::bindings::for_run(store, lease, run)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?;
			let scope = super::super::repositories::sharing::for_lease(lease, &binding.bank.tenant)
				.await?
				.0;
			let bounds = policy(lease, &binding.bank.tenant, &binding.provider)
				.await?
				.bounds;
			// A Duty's facts cross its Threads even under an explicit per-Thread Tenant
			// scope (#1274): the requesting Duty's own Threads join the recall too.
			let duty = super::super::repositories::sharing::run_duty(
				lease,
				&run.metadata(),
				&binding.bank.tenant,
			)
			.await?;
			let mut banks = vec![binding.bank.clone()];
			let shared_banks = || {
				Condition::all()
					.add(Expr::col(("b", "home")).eq(binding.bank.home.as_str()))
					.add(Expr::col(("b", "participant_id")).is_null())
			};
			let mut candidates_scope = shared_banks();
			if scope == SharingScope::TenantAgent {
				let agent_participants = Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("memory_participants"))
					.and_where(Expr::col("agent_id").eq(run.agent_id.as_str()))
					.and_where(Expr::col("deleted").eq(false))
					.to_owned();
				let agent_banks = Condition::all()
					.add(Expr::col(("b", "home")).eq(binding.bank.home.as_str()))
					.add(Expr::col(("b", "participant_id")).in_subquery(agent_participants));
				candidates_scope = Condition::any().add(shared_banks()).add(agent_banks);
			}
			if let Some(duty) = duty {
				let threads =
					super::super::repositories::sharing::duty_threads(&binding.bank.tenant, duty);
				candidates_scope = Condition::any()
					.add(candidates_scope)
					.add(Expr::col(("b", "thread_id")).in_subquery(threads));
			}
			let rows = native::query(
				&Query::select()
					.columns(
						["home", "tenant", "thread_id", "participant_id"]
							.map(|name| (Alias::new("b"), Alias::new(name))),
					)
					.from_as(Alias::new("memory_banks"), Alias::new("b"))
					.inner_join(
						Alias::new("memory_bank_settings"),
						Expr::col(("memory_bank_settings", "bank_id")).equals(("b", "id")),
					)
					.and_where(Expr::col(("b", "tenant")).eq(binding.bank.tenant.as_str()))
					.and_where(
						Expr::col(("memory_bank_settings", "provider_id"))
							.eq(aidash_domain::registry::bindings::memory_defaults::MEMORY_ID),
					)
					.and_where(
						Expr::col(("memory_bank_settings", "provider_version"))
							.eq(aidash_domain::registry::bindings::memory_defaults::VERSION),
					)
					.cond_where(candidates_scope)
					.order_by((Alias::new("b"), Alias::new("id")), Order::Asc)
					.limit(257)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **lease.tx())
			.await?;
			if rows.len() > 256 {
				return Err(Error::Invalid(
					"Built-in Memory exceeds the 256-bank recall bound".into(),
				));
			}
			for row in rows {
				let bank = Bank {
					home: row.try_get("home")?,
					tenant: row.try_get("tenant")?,
					thread: row.try_get("thread_id")?,
					participant: row.try_get("participant_id")?,
				};
				if bank != binding.bank {
					banks.push(bank);
				}
			}
			Ok((binding, scope, bounds, banks))
		})
		.await?;
	if banks.len() == 1 && start_keywords.is_none() && scope == SharingScope::Thread {
		return operate_in(
			store,
			outside,
			saved,
			Operation {
				operation_id: request_id(run.id, key)?,
				provider: binding.provider,
				bank: binding.bank,
				action: Action::Recall {
					query: query.clone(),
				},
			},
			Some(run.id),
		)
		.await;
	}
	let mut selected = Vec::new();
	let mut candidates = Vec::new();
	for bank in banks {
		let foreign = bank != binding.bank;
		// The requester must be able to read the source Thread (#1274).
		if bank.thread != run.thread_id
			&& !super::super::repositories::sharing::node_published(
				&bank,
				&run.home_node,
				&binding.bank.tenant,
			) && !saved
			.scoped(outside, store, run.thread_id, async |lease| {
				super::super::repositories::sharing::may_read(lease, run.thread_id, &bank).await
			})
			.await?
		{
			continue;
		}
		let mut delivered = Vec::new();
		let mut scores = HashMap::new();
		let operation_id = if !foreign && start_keywords.is_none() && scope == SharingScope::Thread
		{
			request_id(run.id, key)?
		} else {
			request_id(
				run.id,
				&format!(
					"builtin-recall:{key}:{}:{:?}",
					bank.thread, bank.participant
				),
			)?
		};
		let operation = Operation {
			operation_id,
			provider: binding.provider.clone(),
			bank,
			action: Action::Recall {
				query: query.clone(),
			},
		};
		let outcome = match operate_staged_in(
			store,
			outside,
			saved,
			operation,
			Some(run.id),
			&mut delivered,
			start_keywords.map(|keywords| TaskStartSearch {
				keywords,
				scores: &mut scores,
			}),
		)
		.await
		{
			Ok(value) => value,
			Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::Conflict(_)) if foreign => {
				continue;
			}
			Err(error) => return Err(error),
		};
		if let Outcome::Recall(Recall::Ready { units }) = outcome {
			candidates.extend(
				saved
					.scoped(outside, store, run.thread_id, async |lease| {
						let mut local = Vec::with_capacity(units.len());
						for unit in units {
							let score = scores.get(&unit.id).copied().unwrap_or_default();
							let corrected = super::super::repositories::memory_reads::is_corrected(
								lease,
								&unit,
								bounds.max_graph_visits,
							)
							.await?;
							local.push((!unit.deletion_marks.is_empty(), !corrected, score, unit));
						}
						Ok(local)
					})
					.await?,
			);
		}
	}
	// Keep the authorized correction preference when merging ranked banks.
	// Keyword scores order results within the same correction priority.
	candidates.sort_by_key(|(marked, uncorrected, score, _)| {
		(*marked, *uncorrected, std::cmp::Reverse(*score))
	});
	let limit = if start_keywords.is_some() {
		bounds.max_results.min(SHARED_RECALL_MAX_RESULTS)
	} else {
		SHARED_RECALL_MAX_RESULTS
	};
	for (_, _, _, unit) in candidates {
		if selected.len() >= limit {
			break;
		}
		selected.push(unit);
		let bytes = if start_keywords.is_some() {
			serde_json::to_vec(&start_recall_content(&selected))?.len()
		} else {
			serde_json::to_vec(&Outcome::Recall(Recall::Ready {
				units: selected.clone(),
			}))?
			.len()
		};
		if bytes > query.max_tokens {
			selected.pop();
		}
	}
	if !selected.is_empty() {
		saved
			.scoped(outside, store, run.thread_id, async |lease| {
				super::super::repositories::memory_reads::record(lease, run.id, &selected).await
			})
			.await?;
	}
	Ok(Outcome::Recall(if selected.is_empty() {
		Recall::Empty
	} else {
		Recall::Ready { units: selected }
	}))
}

/// Hydrate exactly the Units selected at Run start, with current authority and
/// provenance. The Run Journal contains only their identities and revisions.
pub(crate) async fn run_hydrate(
	store: &Store,
	lease: &mut Lease<'_>,
	run: &aidash_domain::Run,
	sources: &[Evidence],
) -> Result<Value> {
	// The binding below ranks after the Thread its bank belongs to.
	repository::lock_thread(lease, run.thread_id, false).await?;
	let binding = super::super::repositories::bindings::for_run(store, lease, run)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	scope(store, lease, &binding.bank, "memory.read").await?;
	bank_provider(lease, &binding.bank, &binding.provider).await?;
	let policy = policy(lease, &binding.bank.tenant, &binding.provider).await?;
	if sources.len() > policy.bounds.max_results {
		return Err(Error::Invalid(
			"initial memory exceeds its result bound".into(),
		));
	}
	if sources
		.iter()
		.any(|source| !matches!(source, Evidence::Unit { .. }))
	{
		return Err(Error::Invalid(
			"initial memory requires Unit references".into(),
		));
	}
	// Each Unit is hydrated on its own. One that changed, left the bank or is
	// no longer readable is dropped from this inference; the others stay, so
	// the context changes only by what actually changed (#852 decision 8).
	let mut recalled = Vec::with_capacity(sources.len());
	for source in sources {
		match hydrate_unit(store, lease, run, &binding, &policy, source).await {
			Ok(unit) => recalled.push(unit),
			Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::Conflict(_)) => continue,
			Err(error) => return Err(error),
		}
	}
	let mut content = start_recall_content(&recalled);
	let mut expired = Vec::new();
	for unit in &recalled {
		expired.extend(
			super::super::repositories::memory_reads::expired_citations(
				lease,
				unit,
				policy.bounds.max_graph_visits,
			)
			.await?,
		);
	}
	if !expired.is_empty() {
		content["expired_sources"] = serde_json::to_value(expired)?;
	}
	Ok(content)
}

/// One Run-start Unit under the Run's current authority and provenance.
async fn hydrate_unit(
	store: &Store,
	lease: &mut Lease<'_>,
	run: &aidash_domain::Run,
	binding: &Binding,
	policy: &Policy,
	source: &Evidence,
) -> Result<Unit> {
	let Evidence::Unit { bank, id, revision } = source else {
		return Err(Error::Invalid(
			"initial memory requires Unit references".into(),
		));
	};
	let foreign = bank != &binding.bank;
	let published = super::super::repositories::sharing::node_published(
		bank,
		&run.home_node,
		&binding.bank.tenant,
	);
	let metadata = run.metadata();
	let reader =
		super::super::repositories::sharing::Reader::for_bank(lease, bank, &metadata).await?;
	if foreign {
		if !published
			&& (bank.tenant != binding.bank.tenant
				|| bank.thread == run.thread_id
				|| super::super::repositories::sharing::for_lease(lease, &bank.tenant)
					.await?
					.0 != SharingScope::TenantAgent)
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		scope(store, lease, bank, "memory.read").await?;
		bank_provider(lease, bank, &binding.provider).await?;
	}
	let unit = units::require(lease, *id, false).await?;
	if unit.bank != *bank || unit.revision != *revision || !unit.visible() {
		return Err(Error::Conflict("initial memory changed".into()));
	}
	if !reader
		.permits(lease, &unit, policy.bounds.max_graph_visits)
		.await?
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	units::unexpired(lease, &unit).await?;
	super::super::repositories::deletion_marks::require_read(lease, &unit).await?;
	units::current_for_run(
		lease,
		bank.thread,
		&unit.content.evidence,
		policy.bounds.max_graph_visits,
		Some(run.id),
	)
	.await?;
	Ok(unit)
}

/// Role configuration comes from the immutable definition, never an installation overlay.
pub(crate) async fn definition(
	lease: &mut Lease<'_>,
	tenant: &str,
	reference: &EntityRef,
	kind: &str,
) -> Result<crate::registry::Entry> {
	if lease
		.tx()
		.scope()
		.and_then(|scope| scope.tenant_name())
		.is_some_and(|scope| scope.as_ref() != tenant)
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let entry = if crate::database::gateway_locks::deployment(lease.tx()) {
		crate::apps::registry::models::Definition::read_of(
			&mut **lease.tx(),
			tenant,
			&reference.id,
			&reference.version,
		)
		.await?
	} else {
		crate::apps::registry::models::Definition::read_in(
			&mut **lease.tx(),
			&reference.id,
			&reference.version,
		)
		.await?
	};
	if entry.kind != kind {
		return Err(Error::Invalid(format!("memory role requires {kind}")));
	}
	if !aidash_application::registry::system::is_builtin(&entry)
		&& let Some(access) = lease.access()
	{
		let permitted =
			crate::authorization::catalog::entry(access, reference, "registry.read").await?;
		if permitted.config != entry.config {
			return Err(Error::Conflict(
				"memory roles require immutable Registry definitions".into(),
			));
		}
	}
	Ok(entry)
}
pub(crate) async fn policy(
	lease: &mut Lease<'_>,
	tenant: &str,
	provider: &EntityRef,
) -> Result<Policy> {
	let entry = definition(lease, tenant, provider, "memory").await?;
	let config: ProviderConfig = serde_json::from_value(entry.config)?;
	config.policy.validate()?;
	Ok(config.policy)
}
pub(crate) async fn scope(
	store: &Store,
	lease: &mut Lease<'_>,
	bank: &Bank,
	action: &str,
) -> Result<()> {
	scope_inner(store, lease, bank, action, false).await
}

async fn scope_for_operation(
	store: &Store,
	lease: &mut Lease<'_>,
	bank: &Bank,
	action: &str,
	provider: &EntityRef,
	configure: bool,
) -> Result<()> {
	let initial_builtin = configure
		&& provider.id == aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
		&& provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION;
	scope_inner(store, lease, bank, action, initial_builtin).await
}

async fn scope_inner(
	store: &Store,
	lease: &mut Lease<'_>,
	bank: &Bank,
	action: &str,
	initial_builtin: bool,
) -> Result<()> {
	bank.validate()?;
	if aidash_domain::nodes::deployment_of(&bank.home) != store.deployment {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let node: Option<String> = native::query_scalar(
		&Query::select()
			.column(("threads", "node"))
			.from(Alias::new("authorization_threads"))
			.inner_join(
				Alias::new("threads"),
				Expr::col(("authorization_threads", "thread_id")).equals(("threads", "id")),
			)
			.and_where(Expr::col(("threads", "id")).eq(Expr::value(bank.thread)))
			.and_where(Expr::col(("threads", "deleted_at")).is_null())
			.and_where(
				Expr::col(("authorization_threads", "tenant")).eq(Expr::value(bank.tenant.clone())),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **lease.tx())
	.await?;
	let Some(node) = node else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	};
	let home = store
		.deployment
		.node(aidash_domain::nodes::NodeName::parse(&node)?)
		.to_string();
	if bank.home != home {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	if initial_builtin {
		units::authorize_initial_builtin(lease, bank, action).await
	} else {
		units::authorize(lease, bank, action).await
	}
}
pub(crate) async fn bank_provider(
	lease: &mut Lease<'_>,
	bank: &Bank,
	provider: &EntityRef,
) -> Result<()> {
	let settings = super::super::repositories::bank_settings::get(lease, bank).await?;
	bank_provider_with_settings(lease, bank, provider, settings.as_ref()).await
}

/// Variant of [`bank_provider`] when the caller has already locked and read
/// `memory_bank_settings` (rank 2650) earlier in canonical lock order.
pub(crate) async fn bank_provider_with_settings(
	lease: &mut Lease<'_>,
	bank: &Bank,
	provider: &EntityRef,
	settings: Option<&super::super::repositories::bank_settings::Settings>,
) -> Result<()> {
	let builtin = provider.id == aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
		&& provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION;
	if let Some(id) = bank.participant
		&& !builtin
	{
		let row = native::query(
			&Query::select()
				.columns(["tenant", "agent_id", "agent_version"].map(Alias::new))
				.from(Alias::new("memory_participants"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut **lease.tx())
		.await?;
		let tenant: String = row.try_get("tenant")?;
		let agent = definition(
			lease,
			&tenant,
			&EntityRef {
				id: row.try_get("agent_id")?,
				version: row.try_get("agent_version")?,
			},
			"agent",
		)
		.await?;
		let config = super::super::repositories::bindings::configuration(
			lease,
			&tenant,
			&agent,
			aidash_domain::nodes::deployment_of(&bank.home),
		)
		.await?;
		if config.memory.as_ref() != Some(provider) {
			return Err(Error::Conflict(
				"memory provider differs from the participant's accepted Agent version".into(),
			));
		}
	}
	if let Some(settings) = settings
		&& settings.provider != *provider
	{
		return Err(Error::Conflict(
			"memory bank policy differs from the requested Registry version".into(),
		));
	}
	Ok(())
}
/// The rows [`hold_mutation`] took: the bank and its settings when they exist,
/// and the receipts of the change and of the eviction it may need.
pub(crate) struct HeldMutation {
	pub bank: Option<Uuid>,
	pub settings: Option<super::super::repositories::bank_settings::Settings>,
	receipt: Option<native::Row>,
	eviction_receipt: Option<native::Row>,
}

impl HeldMutation {
	/// Take the search projections of the change before anything loads its Units.
	pub(crate) async fn preload_projection(
		&self,
		lease: &mut Lease<'_>,
		mutation: &Mutation,
		policy: &Policy,
	) -> Result<Option<repository::PreloadedProjection>> {
		use aidash_domain::registry::bindings::memory_defaults;
		let builtin = self.settings.as_ref().is_some_and(|settings| {
			settings.provider.id == memory_defaults::MEMORY_ID
				&& settings.provider.version == memory_defaults::VERSION
		});
		repository::preload_projection(lease, self.bank, mutation, policy, builtin).await
	}
}

/// Take what a change to a bank meets later, in order: its sources, the bank
/// for update, and its receipts. This comes before any authorization, which
/// would only share the bank. The caller holds the Thread.
pub(crate) async fn hold_mutation(
	lease: &mut Lease<'_>,
	mutation: &Mutation,
	origin: Option<Uuid>,
) -> Result<HeldMutation> {
	// Pre-lock low-rank evidence sources (< 2650) from the request, any
	// existing target revisions (for the unchanged path), and any existing
	// receipt outcome (for replay) BEFORE taking bank_settings (2650),
	// memory_banks (2660), or memory_units (2800).
	let mut evidence_seeds = Vec::new();
	let mut correct_ids = std::collections::BTreeSet::new();
	for change in &mutation.changes {
		match change {
			Change::Add { content, .. } => {
				evidence_seeds.extend(content.evidence.iter().cloned());
			}
			Change::Correct { id, content, .. } => {
				correct_ids.insert(*id);
				evidence_seeds.extend(content.evidence.iter().cloned());
			}
			Change::Delete { .. } => {}
		}
	}
	if let Some(row) = native::query(
		&Query::select()
			.column(Alias::new("outcome"))
			.from(Alias::new("memory_receipts"))
			.and_where(Expr::col("operation_id").eq(Expr::value(mutation.operation_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	{
		evidence_seeds.extend(row.try_get::<Vec<Evidence>>("outcome")?);
	}
	if !correct_ids.is_empty() {
		let rows = native::query(
			&Query::select()
				.column(Alias::new("evidence"))
				.from(Alias::new("memory_units"))
				.and_where(Expr::col("id").is_in(correct_ids.into_iter().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **lease.tx())
		.await?;
		for row in rows {
			evidence_seeds.extend(row.try_get::<Vec<Evidence>>("evidence")?);
		}
	}
	if mutation.provider.id == aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
		&& mutation.provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION
		&& let Some(id) = repository::bank_id(lease, &mutation.bank, false).await?
	{
		let rows = native::query(
			&Query::select()
				.column(Alias::new("evidence"))
				.from(Alias::new("memory_units"))
				.and_where(Expr::col("bank_id").eq(Expr::value(id)))
				.and_where(Expr::col("deleted").eq(false))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **lease.tx())
		.await?;
		for row in rows {
			evidence_seeds.extend(row.try_get::<Vec<Evidence>>("evidence")?);
		}
	}
	let mut binding_runs =
		units::prelock_evidence_sources(lease, mutation.bank.thread, &evidence_seeds, origin)
			.await?;
	if let Some(run_id) = origin {
		binding_runs.insert(run_id);
	}
	// Acquire `memory_bank_settings` (2650), `memory_banks` (2660, Update),
	// and `memory_receipts` (2670, Share) BEFORE `scope` locks
	// `memory_participants` (2730), avoiding 2730 -> 2660 and Share -> Update.
	let mut locked_bank_id = repository::bank_id(lease, &mutation.bank, false).await?;
	let mut locked_bank_settings = None;
	if let Some(id) = locked_bank_id {
		repository::claim_bank_by_id(lease, id).await?;
		if let Some(settings) =
			super::super::repositories::bank_settings::get_by_id(lease, id).await?
		{
			if settings.provider != mutation.provider {
				return Err(Error::Conflict(
					"memory bank policy changed; select its exact Registry version".into(),
				));
			}
			locked_bank_settings = Some(settings);
		}
	} else if mutation.bank.participant.is_some() {
		let settings = super::super::repositories::bank_settings::ensure(
			lease,
			&mutation.bank,
			&mutation.provider,
		)
		.await?;
		locked_bank_settings = Some(settings);
		if let Some(id) = repository::bank_id(lease, &mutation.bank, false).await? {
			repository::claim_bank_by_id(lease, id).await?;
			locked_bank_id = Some(id);
		}
	}
	let eviction_op_id = request_id(mutation.operation_id, "builtin-eviction")?;
	let mut receipt_ids = std::collections::BTreeSet::new();
	receipt_ids.insert(mutation.operation_id);
	receipt_ids.insert(eviction_op_id);
	let mut receipts = std::collections::BTreeMap::new();
	for op_id in receipt_ids {
		receipts.insert(op_id, repository::lock_receipt(lease, op_id).await?);
	}
	let checked_receipt = receipts.remove(&mutation.operation_id).flatten();
	let checked_eviction_receipt = receipts.remove(&eviction_op_id).flatten();
	let mut extra_participants = std::collections::BTreeSet::new();
	if let Some(participant) = mutation.bank.participant {
		extra_participants.insert(participant);
	}
	units::prelock_run_bindings(lease, &binding_runs, &extra_participants).await?;
	Ok(HeldMutation {
		bank: locked_bank_id,
		settings: locked_bank_settings,
		receipt: checked_receipt,
		eviction_receipt: checked_eviction_receipt,
	})
}

pub async fn mutate(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	mutation: Mutation,
) -> Result<Vec<Unit>> {
	Lease::scoped(outside, store, actor, mutation.bank.thread, async |lease| {
		repository::lock_thread(lease, mutation.bank.thread, true).await?;
		let origin = lease.access().and_then(|access| access.read_run);
		let held = hold_mutation(lease, &mutation, origin).await?;
		scope(store, lease, &mutation.bank, "memory.write").await?;
		if held.bank.is_some() {
			bank_provider_with_settings(
				lease,
				&mutation.bank,
				&mutation.provider,
				held.settings.as_ref(),
			)
			.await?;
		} else {
			bank_provider(lease, &mutation.bank, &mutation.provider).await?;
		}
		let policy = policy(lease, &mutation.bank.tenant, &mutation.provider).await?;
		// Preload SemanticIndexes (2740) and SemanticEntries (2760) BEFORE
		// `validate_direct_mutation` calls `units::load` (2800).
		let preloaded_projection = held.preload_projection(lease, &mutation, &policy).await?;
		validate_direct_mutation(lease, &mutation, &policy).await?;
		let by_person = lease.access().is_some_and(|access| {
			access
				.snapshot
				.bundle
				.subjects
				.get(&access.identity.subject)
				.is_some_and(|subject| subject.kind == aidash_domain::policy::SubjectKind::User)
		});
		if by_person {
			repository::mutate_by_person_with_receipt(
				lease,
				&mutation,
				&policy.bounds,
				held.receipt,
				held.eviction_receipt,
				preloaded_projection,
			)
			.await
		} else {
			repository::mutate_with_receipt(
				lease,
				&mutation,
				&policy.bounds,
				held.receipt,
				held.eviction_receipt,
				preloaded_projection,
			)
			.await
		}
	})
	.await
}

pub(crate) async fn validate_direct_mutation(
	lease: &mut Lease<'_>,
	mutation: &Mutation,
	policy: &Policy,
) -> Result<()> {
	mutation.validate(policy)?;
	// Authorize `memory.derive` (2730) before `units::load` (2800) if any
	// corrected unit is derived.
	let mut needs_derive = false;
	let mut correct_ids = std::collections::BTreeSet::new();
	for change in &mutation.changes {
		match change {
			Change::Add { content, .. } if content.kind.derived() => {
				return Err(Error::Invalid(
					"create derived memory through the derive operation".into(),
				));
			}
			Change::Correct { id, content, .. } => {
				if content.kind.derived() {
					needs_derive = true;
				}
				correct_ids.insert(*id);
			}
			_ => {}
		}
	}
	if !needs_derive && !correct_ids.is_empty() {
		let kinds = native::query(
			&Query::select()
				.column(Alias::new("kind"))
				.from(Alias::new("memory_units"))
				.and_where(Expr::col("id").is_in(correct_ids.iter().copied().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **lease.tx())
		.await?;
		for row in kinds {
			let kind: Kind =
				serde_json::from_value(serde_json::json!(row.try_get::<String>("kind")?))?;
			if kind.derived() {
				needs_derive = true;
				break;
			}
		}
	}
	if needs_derive {
		units::authorize(lease, &mutation.bank, "memory.derive").await?;
	}
	let mut loaded = std::collections::BTreeMap::new();
	for id in correct_ids {
		let existing = units::require(lease, id, true).await?;
		loaded.insert(id, existing);
	}
	for change in &mutation.changes {
		if let Change::Correct { id, content, .. } = change {
			let existing = loaded
				.get(id)
				.ok_or_else(|| Error::Internal("memory correction was not preloaded".into()))?;
			if existing.bank != mutation.bank {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			if !existing.content.kind.derived() && !content.kind.derived() {
				continue;
			}
			if existing.content.kind != content.kind
				|| existing.content.mental_model != content.mental_model
			{
				return Err(Error::Invalid("change derived memory kind or recurring questions through the derive operation".into()));
			}
		}
	}
	Ok(())
}
/// The units a reader may see, and the units a Node's silence left out (#770).
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
#[schemars(rename = "MemoryUnitList")]
pub struct UnitList {
	pub units: Vec<Unit>,
	/// Units this read scanned and could not confirm because a Node did not
	/// answer, for each Node. `[]` when none.
	pub unconfirmed: Vec<aidash_domain::unconfirmed::Unconfirmed>,
}

pub async fn list(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	input: ReadBank,
) -> Result<Vec<Unit>> {
	list_counted(outside, store, actor, input)
		.await
		.map(|list| list.units)
}

/// The units a reader may see, and those a silent Node left out (#770).
pub async fn list_counted(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	input: ReadBank,
) -> Result<UnitList> {
	Lease::scoped(outside, store, actor, input.bank.thread, async |lease| {
		lease.lists();
		scope(store, lease, &input.bank, "memory.read").await?;
		bank_provider(lease, &input.bank, &input.provider).await?;
		let policy = policy(lease, &input.bank.tenant, &input.provider).await?;
		let units = repository::list(
			lease,
			&input.bank,
			policy.bounds.max_units,
			policy.bounds.max_graph_visits,
		)
		.await?;
		Ok(UnitList {
			units,
			unconfirmed: lease.take_unconfirmed().into_entries(),
		})
	})
	.await
}

/// An explicit version upgrade retains the same logical identity. Changing the
/// Agent definition ID is a clone and must create a fresh participant instead.
pub async fn upgrade_participant(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	bank: Bank,
	input: UpgradeParticipant,
) -> Result<Participant> {
	if input.expected_revision < 1 || input.expected_revision >= i64::MAX - 1 {
		return Err(Error::Invalid("invalid participant revision".into()));
	}
	let id = bank
		.participant
		.ok_or_else(|| Error::Invalid("shared memory has no Agent participant".into()))?;
	Lease::scoped(outside, store, actor, bank.thread, async |lease| {
		repository::lock_thread(lease, bank.thread, true).await?;
		let accepted = definition(lease, &bank.tenant, &input.agent, "agent").await?;
		let configuration = super::super::repositories::bindings::configuration(
			lease,
			&bank.tenant,
			&accepted,
			store.deployment.as_str(),
		)
		.await?;
		if let Some(provider) = &configuration.memory {
			policy(lease, &bank.tenant, provider).await?;
		}
		let preview = native::query(
			&Query::select()
				.columns(["agent_id", "revision"].map(Alias::new))
				.from(Alias::new("memory_participants"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut **lease.tx())
		.await?;
		if preview.try_get::<String>("agent_id")? != input.agent.id
			|| preview.try_get::<i64>("revision")? != input.expected_revision
		{
			return Err(Error::Conflict(
				"participant definition or revision changed".into(),
			));
		}
		// Lock bank_settings (2650), memory_banks (2660), and memory_bank_decay
		// (2690) before locking memory_participants (2730, Update) and BEFORE
		// `scope` takes Share on memory_participants (2730).
		// Peek settings unlocked first so `prepare_set` acquires `Update` on
		// `memory_bank_settings` (2650) without first taking `Share`.
		let preview_settings = if let Some(provider) = &configuration.memory {
			if let Some(bank_id) = repository::bank_id(lease, &bank, false).await? {
				native::query(
					&Query::select()
						.columns(["provider_id", "provider_version", "revision"].map(Alias::new))
						.from(Alias::new("memory_bank_settings"))
						.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **lease.tx())
				.await?
				.map(|row| -> Result<(EntityRef, i64)> {
					Ok((
						EntityRef {
							id: row.try_get("provider_id")?,
							version: row.try_get("provider_version")?,
						},
						row.try_get("revision")?,
					))
				})
				.transpose()?
			} else {
				None
			}
			.filter(|(current, _)| current == provider)
			.is_none()
		} else {
			false
		};
		let prepared_settings = if preview_settings && let Some(provider) = &configuration.memory {
			let expected = if let Some(bank_id) = repository::bank_id(lease, &bank, false).await? {
				native::query_scalar::<i64>(
					&Query::select()
						.column(Alias::new("revision"))
						.from(Alias::new("memory_bank_settings"))
						.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **lease.tx())
				.await?
				.unwrap_or(0)
			} else {
				0
			};
			Some(
				super::super::repositories::bank_settings::prepare_set(
					lease, &bank, provider, expected,
				)
				.await?,
			)
		} else {
			None
		};
		let initial_builtin = if prepared_settings.is_none()
			&& let Some(bank_id) = repository::bank_id(lease, &bank, false).await?
		{
			let settings =
				super::super::repositories::bank_settings::get_by_id(lease, bank_id).await?;
			let mut bank_query = Query::select();
			bank_query
				.column(Alias::new("id"))
				.from(Alias::new("memory_banks"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(bank_id)));
			let _ = crate::database::lock_order::queries::gateway_select_optional(
				lease.tx(),
				bank_query,
				crate::database::lock_order::GatewayLock::Bank(bank_id).late(),
			)
			.await?;
			settings.is_none()
		} else {
			false
		};
		let mut participant_query = Query::select();
		participant_query
			.columns(["agent_id", "revision"].map(Alias::new))
			.from(Alias::new("memory_participants"))
			.and_where(Expr::col("id").eq(Expr::value(id)));
		let row = crate::database::lock_order::query_one(
			lease.tx().as_mut(),
			crate::database::lock_order::LockResource::MemoryParticipants,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			None,
			participant_query,
		)
		.await?;
		scope_inner(
			store,
			lease,
			&bank,
			"memory.participant.manage",
			initial_builtin,
		)
		.await?;
		if row.try_get::<String>("agent_id")? != input.agent.id
			|| row.try_get::<i64>("revision")? != input.expected_revision
		{
			return Err(Error::Conflict(
				"participant definition or revision changed".into(),
			));
		}
		let revision = input.expected_revision + 1;
		crate::database::lock_order::execute_update_for(
			lease.tx().as_mut(),
			crate::database::lock_order::LockResource::MemoryParticipants,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			false,
			|update| {
				update
					.value_expr(
						Alias::new("agent_version"),
						Expr::value(&input.agent.version),
					)
					.value_expr(Alias::new("revision"), Expr::value(revision))
					.and_where(Expr::col("id").eq(Expr::value(id)));
			},
		)
		.await?;
		if let Some(prepared) = prepared_settings {
			super::super::repositories::bank_settings::apply_set(lease, prepared).await?;
		}
		Ok(Participant {
			id,
			bank,
			agent: input.agent,
			revision,
		})
	})
	.await
}

/// Home issues a fresh participant identity. Agent names, definition versions and
/// processes never select an existing bank or inherit another participant's authority.
pub async fn create_participant(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	input: CreateParticipant,
) -> Result<Participant> {
	Lease::scoped(outside, store, actor, thread, async |lease| {
		repository::lock_thread(lease, thread, true).await?;
		lease.thread(thread, "memory.participant.manage").await?;
		let tenant: String = native::query_scalar(
			&Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new("authorization_threads"))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **lease.tx())
		.await?;
		let node: String = native::query_scalar(
			&Query::select()
				.column(Alias::new("node"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **lease.tx())
		.await?;
		let accepted = definition(lease, &tenant, &input.agent, "agent").await?;
		let configuration = super::super::repositories::bindings::configuration(
			lease,
			&tenant,
			&accepted,
			store.deployment.as_str(),
		)
		.await?;
		let principal = lease.principal();
		let id = Uuid::now_v7();
		let bank = Bank {
			home: format!("{}/{node}", store.deployment),
			tenant,
			thread,
			participant: Some(id),
		};
		bank.validate()?;
		crate::database::lock_order::execute_fresh_row(
			lease.tx().as_mut(),
			crate::database::lock_order::LockResource::MemoryParticipants,
			crate::database::lock_order::LockKey::Uuid(id),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"home",
							"tenant",
							"thread_id",
							"principal",
							"agent_id",
							"agent_version",
							"revision",
							"deleted",
						]
						.map(Alias::new),
					)
					.from_subquery(
						Query::select()
							.expr(Expr::value(id))
							.expr(Expr::value(&bank.home))
							.expr(Expr::value(&bank.tenant))
							.expr(Expr::value(thread))
							.expr(Expr::value(principal))
							.expr(Expr::value(&input.agent.id))
							.expr(Expr::value(&input.agent.version))
							.expr(Expr::value(1_i64))
							.expr(Expr::value(false))
							.to_owned(),
					);
			},
		)
		.await?;
		repository::bank_id(lease, &bank, true).await?;
		if let Some(provider) = &configuration.memory {
			super::super::repositories::bank_settings::set(lease, &bank, provider, 0).await?;
		}
		Ok(Participant {
			id,
			bank,
			agent: input.agent,
			revision: 1,
		})
	})
	.await
}

impl NativeMemory {
	pub async fn operate(&self, actor: Actor, thread: Uuid, input: Operation) -> Result<Outcome> {
		if input.bank.thread != thread {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		operate(&self.runtime.store, &actor, input).await
	}
	pub async fn upgrade(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		participant: Uuid,
		input: UpgradeParticipant,
	) -> Result<Participant> {
		let bank = Lease::scoped(
			outside,
			&self.runtime.store,
			&actor,
			thread,
			async |lease| {
				let row = native::query(
					&Query::select()
						.columns(["home", "tenant", "thread_id"].map(Alias::new))
						.from(Alias::new("memory_participants"))
						.and_where(Expr::col("id").eq(Expr::value(participant)))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **lease.tx())
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
				let bank = Bank {
					home: row.try_get("home")?,
					tenant: row.try_get("tenant")?,
					thread: row.try_get("thread_id")?,
					participant: Some(participant),
				};
				if bank.thread != thread {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
				Ok(bank)
			},
		)
		.await?;
		upgrade_participant(outside, &self.runtime.store, &actor, bank, input).await
	}
	pub async fn mutate(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		input: Mutation,
	) -> Result<Vec<aidash_domain::memory::Mutated>> {
		if input.bank.thread != thread {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let changes = input.changes.clone();
		let units = mutate(outside, &self.runtime.store, &actor, input).await?;
		Ok(aidash_domain::memory::Mutated::of(&changes, units))
	}
	pub async fn impact(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		input: impact::ImpactQuery,
	) -> Result<impact::Impact> {
		if input.bank.thread != thread {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		super::memory_impact::impact(outside, &self.runtime.store, &actor, input).await
	}
	pub async fn list(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		input: ReadBank,
	) -> Result<UnitList> {
		if input.bank.thread != thread {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		list_counted(outside, &self.runtime.store, &actor, input).await
	}
	pub async fn participant(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		input: CreateParticipant,
	) -> Result<Participant> {
		create_participant(outside, &self.runtime.store, &actor, thread, input).await
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssignedParticipant {
	pub participant_id: Uuid,
	pub participant_revision: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssignmentChange {
	pub task_revision: i64,
	pub expected: Option<AssignedParticipant>,
	pub target: Option<AssignedParticipant>,
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TaskAssignment {
	pub task_revision: i64,
	pub participant: Option<AssignedParticipant>,
}

pub async fn task_assignment(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	task: Uuid,
) -> Result<TaskAssignment> {
	Lease::scoped(outside, store, actor, thread, async |lease| {
		lease.thread(thread, "thread.read").await?;
		let mut task_query = Query::select();
		task_query
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)));
		let record: crate::domain::Task =
			crate::database::lock_order::queries::query_optional_record(
				lease.tx().as_mut(),
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(task)],
				crate::database::lock_order::LockMode::Share,
				None,
				task_query,
			)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		if let Some(access) = lease.access() {
			let resource = access.task_resource(&record).await?;
			access.require(&resource, "task.read").await?;
		}
		let mut participant_query = Query::select();
		participant_query
			.columns(["participant_id", "participant_revision"].map(Alias::new))
			.from(Alias::new("memory_task_participants"))
			.and_where(Expr::col("task_id").eq(Expr::value(task)));
		let participant = crate::database::lock_order::query_optional(
			lease.tx().as_mut(),
			crate::database::lock_order::LockResource::MemoryTaskParticipants,
			vec![crate::database::lock_order::LockKey::Uuid(task)],
			crate::database::lock_order::LockMode::Share,
			None,
			participant_query,
			None,
		)
		.await?
		.map(|row| -> Result<_> {
			Ok(AssignedParticipant {
				participant_id: row.try_get("participant_id")?,
				participant_revision: row.try_get("participant_revision")?,
			})
		})
		.transpose()?;
		if let Some(assigned) = &participant {
			let row = native::query(
				&Query::select()
					.columns(["home", "tenant", "thread_id"].map(Alias::new))
					.from(Alias::new("memory_participants"))
					.and_where(Expr::col("id").eq(Expr::value(assigned.participant_id)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(&mut **lease.tx())
			.await?;
			scope(
				store,
				lease,
				&Bank {
					home: row.try_get("home")?,
					tenant: row.try_get("tenant")?,
					thread: row.try_get("thread_id")?,
					participant: Some(assigned.participant_id),
				},
				"memory.read",
			)
			.await?;
		}
		Ok(TaskAssignment {
			task_revision: record.revision,
			participant,
		})
	})
	.await
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ParticipantPage {
	pub items: Vec<Participant>,
	pub next: Option<Uuid>,
}

pub async fn participants(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	after: Option<Uuid>,
) -> Result<ParticipantPage> {
	Lease::scoped(outside, store, actor, thread, async |lease| {
		lease.thread(thread, "thread.read").await?;
		let mut query = Query::select();
		query
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("memory_participants"))
			.and_where(crate::database::scope::in_deployment(
				"home",
				store.deployment.as_str(),
			))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("deleted").eq(false))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.limit(101);
		if let Some(after) = after {
			query.and_where(Expr::col("id").gt(Expr::value(after)));
		}
		let rows = native::query(&query.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **lease.tx())
			.await?;
		let next = if rows.len() > 100 {
			Some(rows[99].try_get("id")?)
		} else {
			None
		};
		let mut items = vec![];
		for row in rows.into_iter().take(100) {
			let id = row.try_get("id")?;
			let bank = Bank {
				home: row.try_get("home")?,
				tenant: row.try_get("tenant")?,
				thread,
				participant: Some(id),
			};
			match scope(store, lease, &bank, "memory.read").await {
				Err(Error::Forbidden | Error::ForbiddenBecause(_)) => continue,
				result => result?,
			}
			items.push(Participant {
				id,
				bank,
				agent: EntityRef {
					id: row.try_get("agent_id")?,
					version: row.try_get("agent_version")?,
				},
				revision: row.try_get("revision")?,
			});
		}
		Ok(ParticipantPage { items, next })
	})
	.await
}

pub async fn assign_participant(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	task: Uuid,
	input: AssignmentChange,
) -> Result<Option<AssignedParticipant>> {
	Lease::scoped(outside, store, actor, thread, async |lease| {
		super::super::repositories::candidates::human(lease)?;
		repository::lock_thread(lease, thread, true).await?;
		lease.thread(thread, "memory.participant.manage").await?;
		let mut task_query = Query::select();
		task_query
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)));
		let task_row: crate::domain::Task =
			crate::database::lock_order::queries::query_optional_record(
				lease.tx().as_mut(),
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(task)],
				crate::database::lock_order::LockMode::Update,
				None,
				task_query,
			)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		if task_row.revision != input.task_revision
			|| task_row.status != aidash_domain::TaskStatus::Open
		{
			return Err(Error::Conflict(
				"participant assignment requires the observed open Task revision".into(),
			));
		}
		if let Some(access) = lease.access() {
			let resource = access.task_resource(&task_row).await?;
			access.require(&resource, "task.claim").await?;
		}
		let mut prior_query = Query::select();
		prior_query
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("memory_task_participants"))
			.and_where(Expr::col("task_id").eq(Expr::value(task)));
		let prior = crate::database::lock_order::query_optional(
			lease.tx().as_mut(),
			crate::database::lock_order::LockResource::MemoryTaskParticipants,
			vec![crate::database::lock_order::LockKey::Uuid(task)],
			crate::database::lock_order::LockMode::Update,
			None,
			prior_query,
			None,
		)
		.await?
		.map(|row| -> Result<_> {
			Ok(AssignedParticipant {
				participant_id: row.try_get("participant_id")?,
				participant_revision: row.try_get("participant_revision")?,
			})
		})
		.transpose()?;
		if prior != input.expected && prior != input.target {
			return Err(Error::Conflict(
				"observed participant assignment changed".into(),
			));
		}
		if let Some(target) = &input.target {
			let mut target_query = Query::select();
			target_query
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new("memory_participants"))
				.and_where(Expr::col("id").eq(Expr::value(target.participant_id)));
			let row = crate::database::lock_order::query_optional(
				lease.tx().as_mut(),
				crate::database::lock_order::LockResource::MemoryParticipants,
				vec![crate::database::lock_order::LockKey::Uuid(
					target.participant_id,
				)],
				crate::database::lock_order::LockMode::Share,
				None,
				target_query,
				None,
			)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
			let bank = Bank {
				home: row.try_get("home")?,
				tenant: row.try_get("tenant")?,
				thread: row.try_get("thread_id")?,
				participant: Some(target.participant_id),
			};
			if bank.thread != thread {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			scope(store, lease, &bank, "memory.participant.use").await?;
			if row.try_get::<i64>("revision")? != target.participant_revision {
				return Err(Error::Conflict(
					"logical participant revision changed".into(),
				));
			}
		}
		if prior == input.target {
			return Ok(input.target);
		}
		native::query(
			&Query::delete()
				.from_table(Alias::new("memory_task_participants"))
				.and_where(Expr::col("task_id").eq(Expr::value(task)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **lease.tx())
		.await?;
		if let Some(target) = &input.target {
			native::query(
				&Query::insert()
					.into_table(Alias::new("memory_task_participants"))
					.columns(
						[
							"task_id",
							"participant_id",
							"participant_revision",
							"tenant",
						]
						.map(Alias::new),
					)
					.from_subquery(
						Query::select()
							.expr(Expr::value(task))
							.expr(Expr::value(target.participant_id))
							.expr(Expr::value(target.participant_revision))
							.expr(crate::database::scope::tenant_of("tasks", "id", task))
							.to_owned(),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?;
		}
		Ok(input.target)
	})
	.await
}
impl NativeMemory {
	pub async fn assignment(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		task: Uuid,
	) -> Result<TaskAssignment> {
		task_assignment(outside, &self.runtime.store, &actor, thread, task).await
	}
	pub async fn participants(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		after: Option<Uuid>,
	) -> Result<ParticipantPage> {
		participants(outside, &self.runtime.store, &actor, thread, after).await
	}
	pub async fn assign(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		task: Uuid,
		input: AssignmentChange,
	) -> Result<Option<AssignedParticipant>> {
		assign_participant(outside, &self.runtime.store, &actor, thread, task, input).await
	}
}
