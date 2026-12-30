//! Registered operator-owned recovery command for inconclusive `Started` Judge
//! dispatches (`manage judge-dispatch-recovery`, #1847 / ADR 0222).
//!
//! Only a human operator Subject Credential (root credential for a User
//! subject; agents and child credentials are refused by `require_hold_person`)
//! may inspect and resolve held dispatches. Every discovered entry carries its
//! exact local `card_id`, `queue_name`, `item_id`, `attempt`, `generation`,
//! `attempt_id`, and durable `request_digest` from `model_calls` +
//! `inference_usage`, and resolution binds that exact identity so sibling Cards
//! sharing queue/item names are never resolved ambiguously.
use super::{
	RecordedOutcome, UnknownJudgeDispatch, UnknownJudgeResolution, UnknownJudgeTarget,
	resolve_unknown_judge_dispatch, unknown_judge_dispatches_in_scope,
};
use crate::{
	Error, Result,
	apps::execution::models::subnode_journal::batch,
	authorization::{Authorization, access::Access, identity::Actor},
	store::Store,
};
use aidash_domain::goal::{Judgment, Verdict};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

pub struct Command;

#[async_trait::async_trait]
impl reinhardt::commands::CapabilityCommand for Command {
	fn cli(&self) -> clap::Command {
		clap::Command::new("judge-dispatch-recovery")
			.about("Inspect and resolve inconclusive Started Goal Judge dispatches for a Card")
			.subcommand_required(true)
			.arg_required_else_help(true)
			.subcommand(
				clap::Command::new("list")
					.about(
						"List expired Started Judge dispatches without durable receipts for one or more Cards (including planned Subnodes)",
					)
					.arg(
						clap::Arg::new("cell")
							.long("cell")
							.default_value("default")
							.help("Cell database to inspect"),
					)
					.arg(
						clap::Arg::new("token")
							.long("token")
							.required(true)
							.value_name("TOKEN")
							.help("Operator Subject Credential bearer token"),
					)
					.arg(
						clap::Arg::new("card")
							.long("card")
							.required(true)
							.action(clap::ArgAction::Append)
							.value_name("UUID")
							.value_parser(clap::value_parser!(Uuid))
							.help("Local Card or Subnode thread UUID to inspect"),
					),
			)
			.subcommand(
				clap::Command::new("resolve")
					.about(
						"Reconcile a proved durable Judge attempt or explicitly authorize a fresh attempt on a specific local Card",
					)
					.arg(
						clap::Arg::new("cell")
							.long("cell")
							.default_value("default")
							.help("Cell database to update"),
					)
					.arg(
						clap::Arg::new("token")
							.long("token")
							.required(true)
							.value_name("TOKEN")
							.help("Operator Subject Credential bearer token"),
					)
					.arg(
						clap::Arg::new("card")
							.long("card")
							.required(true)
							.value_name("UUID")
							.value_parser(clap::value_parser!(Uuid))
							.help("Exact local Card/Subnode thread UUID from discovery"),
					)
					.arg(
						clap::Arg::new("queue")
							.long("queue")
							.required(true)
							.value_name("NAME"),
					)
					.arg(
						clap::Arg::new("item")
							.long("item")
							.required(true)
							.value_name("ITEM_ID"),
					)
					.arg(
						clap::Arg::new("attempt")
							.long("attempt")
							.required(true)
							.value_name("N")
							.value_parser(clap::value_parser!(u32)),
					)
					.arg(
						clap::Arg::new("generation")
							.long("generation")
							.required(true)
							.value_name("N")
							.value_parser(clap::value_parser!(u64)),
					)
					.arg(
						clap::Arg::new("attempt-id")
							.long("attempt-id")
							.required(true)
							.value_name("UUID")
							.value_parser(clap::value_parser!(Uuid)),
					)
					.arg(
						clap::Arg::new("action")
							.long("action")
							.required(true)
							.value_parser(["reconcile", "authorize-fresh-attempt"]),
					)
					.arg(
						clap::Arg::new("request-digest")
							.long("request-digest")
							.value_name("DIGEST")
							.help("Trusted durable model_calls.request_digest from discovery (required for reconcile)"),
					)
					.arg(
						clap::Arg::new("evidence-ref")
							.long("evidence-ref")
							.value_name("REF")
							.help("Operator-verified provider/audit proof reference (required for reconcile)"),
					)
					.arg(
						clap::Arg::new("fingerprint")
							.long("fingerprint")
							.value_name("DIGEST")
							.help("Evidence snapshot fingerprint for the reconciled attempt (required for reconcile)"),
					)
					.arg(
						clap::Arg::new("verdict")
							.long("verdict")
							.value_parser(["met", "not_yet", "observation_gap", "impossible"])
							.help("Reconciled Goal Judge verdict"),
					)
					.arg(
						clap::Arg::new("unmet-criterion")
							.long("unmet-criterion")
							.value_name("TEXT")
							.help("Concrete unmet criterion when --verdict not_yet"),
					)
					.arg(
						clap::Arg::new("correction")
							.long("correction")
							.value_name("TEXT")
							.help("Actionable correction when --verdict not_yet"),
					)
					.arg(
						clap::Arg::new("reason")
							.long("reason")
							.value_name("TEXT")
							.help("Verdict reason (for reconcile) or authorization reason (for authorize-fresh-attempt)"),
					)
					.arg(
						clap::Arg::new("provider-failure")
							.long("provider-failure")
							.value_name("MESSAGE")
							.conflicts_with_all(["verdict", "context-overflow"])
							.help("Reconcile the durable attempt as a terminal provider failure"),
					)
					.arg(
						clap::Arg::new("context-overflow")
							.long("context-overflow")
							.action(clap::ArgAction::SetTrue)
							.conflicts_with_all(["verdict", "provider-failure"])
							.help("Reconcile the durable attempt as context overflow"),
					),
			)
	}

	fn requirements(
		&self,
		_: &clap::ArgMatches,
	) -> Vec<reinhardt::commands::CapabilityRequirement> {
		Vec::new()
	}

	async fn execute(
		&self,
		matches: &clap::ArgMatches,
		_: &reinhardt::commands::CapabilityContext,
	) -> reinhardt::commands::CommandResult<()> {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			let result: Result<()> = async {
				let cell = match matches.subcommand() {
					Some((_, sub)) => sub
						.get_one::<String>("cell")
						.map_or("default", String::as_str),
					None => "default",
				};
				let settings = crate::config::startup::load_settings()?;
				crate::bootstrap::require_migrated(&settings).await?;
				let config = crate::config::Config::from_settings(&settings)?;
				let url = crate::database::cells::endpoint(&settings, &config.database_url, cell)?;
				let database = crate::database::runtime::connect_command(&url, 8).await?;
				let pg_pool = database.into_postgres().ok_or_else(|| {
					Error::Internal("the command's database connection is not PostgreSQL".into())
				})?;
				let store = Store::from_pool(pg_pool, config.deployment).await?;
				let output = run_matches(outside, &store, matches, Utc::now()).await?;
				println!("{}", serde_json::to_string(&output)?);
				Ok(())
			}
			.await;
			result.map_err(|error| {
				reinhardt::commands::CommandError::ExecutionError(error.to_string())
			})
		}))
		.await
	}
}

/// Execute parsed `judge-dispatch-recovery` arguments against an existing
/// `Store`. Used by [`Command::execute`] and exercised directly by recovery
/// tests through the registered `management_commands()` CLI definition.
pub(crate) async fn run_matches(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	matches: &clap::ArgMatches,
	now: DateTime<Utc>,
) -> Result<Value> {
	match matches.subcommand() {
		Some(("list", sub)) => run_list(outside, store, sub, now).await,
		Some(("resolve", sub)) => run_resolve(outside, store, sub, now).await,
		_ => Err(Error::Invalid(
			"judge-dispatch-recovery requires subcommand 'list' or 'resolve'".into(),
		)),
	}
}

async fn authenticate_operator(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	token: &str,
) -> Result<crate::authorization::identity::SubjectIdentity> {
	let auth = Authorization {
		pool: store.pool.clone(),
	};
	match auth.authenticate(outside, token).await? {
		Actor::Subject(identity) => Ok(identity),
		_ => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		)),
	}
}

async fn run_list(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	sub: &clap::ArgMatches,
	now: DateTime<Utc>,
) -> Result<Value> {
	let token = sub
		.get_one::<String>("token")
		.ok_or_else(|| Error::Invalid("judge-dispatch-recovery list requires --token".into()))?;
	let cards: Vec<Uuid> = sub
		.get_many::<Uuid>("card")
		.ok_or_else(|| Error::Invalid("judge-dispatch-recovery list requires --card".into()))?
		.copied()
		.collect();
	let identity = authenticate_operator(outside, store, token).await?;
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		Access::open(&opening, store, &identity).await
	})
	.await?;
	let result: Result<Vec<UnknownJudgeDispatch>> = async {
		let mut seen = BTreeSet::new();
		let mut dispatches = Vec::new();
		for card in cards {
			for entry in unknown_judge_dispatches_in_scope(&mut access, card, now).await? {
				let key = (
					entry.card_id,
					entry.queue_name.clone(),
					entry.item_id.clone(),
					entry.attempt,
					entry.generation,
				);
				if seen.insert(key) {
					dispatches.push(entry);
				}
			}
		}
		Ok(dispatches)
	}
	.await;
	let dispatches = access.finish(result).await?;
	Ok(json!({ "unknown_dispatches": dispatches }))
}

async fn run_resolve(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	sub: &clap::ArgMatches,
	now: DateTime<Utc>,
) -> Result<Value> {
	let token = sub
		.get_one::<String>("token")
		.ok_or_else(|| Error::Invalid("judge-dispatch-recovery resolve requires --token".into()))?;
	let target = UnknownJudgeTarget {
		card_id: *sub
			.get_one::<Uuid>("card")
			.ok_or_else(|| Error::Invalid("resolve requires --card".into()))?,
		queue_name: sub
			.get_one::<String>("queue")
			.ok_or_else(|| Error::Invalid("resolve requires --queue".into()))?
			.clone(),
		item_id: sub
			.get_one::<String>("item")
			.ok_or_else(|| Error::Invalid("resolve requires --item".into()))?
			.clone(),
		attempt: *sub
			.get_one::<u32>("attempt")
			.ok_or_else(|| Error::Invalid("resolve requires --attempt".into()))?,
		generation: *sub
			.get_one::<u64>("generation")
			.ok_or_else(|| Error::Invalid("resolve requires --generation".into()))?,
		attempt_id: *sub
			.get_one::<Uuid>("attempt-id")
			.ok_or_else(|| Error::Invalid("resolve requires --attempt-id".into()))?,
	};
	let action = sub
		.get_one::<String>("action")
		.map(String::as_str)
		.ok_or_else(|| Error::Invalid("resolve requires --action".into()))?;
	let resolution = match action {
		"reconcile" => {
			let request_digest = sub
				.get_one::<String>("request-digest")
				.ok_or_else(|| {
					Error::Invalid("reconcile requires --request-digest from discovery".into())
				})?
				.clone();
			let evidence_ref = sub
				.get_one::<String>("evidence-ref")
				.ok_or_else(|| Error::Invalid("reconcile requires --evidence-ref".into()))?
				.clone();
			let fingerprint = sub
				.get_one::<String>("fingerprint")
				.ok_or_else(|| Error::Invalid("reconcile requires --fingerprint".into()))?
				.clone();
			let outcome = if sub.get_flag("context-overflow") {
				RecordedOutcome::ContextOverflow
			} else if let Some(message) = sub.get_one::<String>("provider-failure") {
				RecordedOutcome::ProviderFailure(message.clone())
			} else {
				let verdict = match sub.get_one::<String>("verdict").map(String::as_str) {
					Some("met") => Verdict::Met,
					Some("not_yet") => Verdict::NotYet,
					Some("observation_gap") => Verdict::ObservationGap,
					Some("impossible") => Verdict::Impossible,
					_ => {
						return Err(Error::Invalid(
							"reconcile requires --verdict, --provider-failure, or --context-overflow"
								.into(),
						));
					}
				};
				let reason = sub
					.get_one::<String>("reason")
					.map(String::as_str)
					.map(str::trim)
					.filter(|s| !s.is_empty())
					.ok_or_else(|| Error::Invalid("reconcile verdict requires --reason".into()))?
					.to_owned();
				let (unmet_criterion, correction) = if verdict == Verdict::NotYet {
					let criterion = sub
						.get_one::<String>("unmet-criterion")
						.map(String::as_str)
						.map(str::trim)
						.filter(|s| !s.is_empty())
						.unwrap_or(reason.as_str())
						.to_owned();
					let fix = sub
						.get_one::<String>("correction")
						.map(String::as_str)
						.map(str::trim)
						.filter(|s| !s.is_empty())
						.unwrap_or(reason.as_str())
						.to_owned();
					(Some(criterion), Some(fix))
				} else {
					(None, None)
				};
				RecordedOutcome::Verdict(Judgment {
					verdict,
					reason,
					unmet_criterion,
					correction,
				})
			};
			UnknownJudgeResolution::Reconcile {
				request_digest,
				evidence_ref,
				fingerprint,
				outcome,
			}
		}
		"authorize-fresh-attempt" => {
			let reason = sub
				.get_one::<String>("reason")
				.ok_or_else(|| Error::Invalid("authorize-fresh-attempt requires --reason".into()))?
				.clone();
			UnknownJudgeResolution::AuthorizeFreshAttempt { reason }
		}
		_ => {
			return Err(Error::Invalid(
				"action must be 'reconcile' or 'authorize-fresh-attempt'".into(),
			));
		}
	};
	let identity = authenticate_operator(outside, store, token).await?;
	batch::retry!(async {
		let mut access = crate::database::native::Open::with(outside, async |opening| {
			Access::open(&opening, store, &identity).await
		})
		.await?;
		batch::begin(&mut **access.tx).await?;
		let result =
			resolve_unknown_judge_dispatch(&mut access, &target, resolution.clone(), now).await;
		let result = batch::finish(&mut **access.tx, result).await;
		access.finish(result).await
	})
	.await?;
	Ok(json!({
		"resolved": true,
		"card_id": target.card_id,
		"queue_name": target.queue_name,
		"item_id": target.item_id,
		"attempt": target.attempt,
		"generation": target.generation,
		"attempt_id": target.attempt_id,
		"action": action,
	}))
}
