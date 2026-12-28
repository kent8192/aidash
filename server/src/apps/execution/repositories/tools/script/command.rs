//! One Script tool command in its Run's Task Pod (#1657 d7, d9). The command
//! gets its own credential, which goes when the command ends, however it ends.
use super::{
	CommandCredential, completion::matches_schema, issue_command_credential,
	revoke_invocation_credentials_in, settlement,
};
use crate::apps::collections::data_flows;
use crate::apps::execution::repositories::stored_files::StoredBlob;
use crate::apps::registry::repositories::script_tools::{
	self, Dispatch, Ending, InvocationRecord, InvocationStatus, StartInvocationOutcome,
};
use crate::apps::registry::services::script_deps::{ValidatedDependencyLock, open_bundle};
use crate::apps::registry::services::script_tests::COMMAND_SECONDS;
use crate::authorization::execution::{
	WorkerAuthority,
	script_command::{Admitted, ScriptCall},
};
use crate::database::native;
use crate::{Error, Result, domain::Run, store::Store};
use aidash_application::OutsideTx;
use aidash_application::ports::capabilities::execution_pod::EgressCredential;
use aidash_application::script_tools::protocol::{
	ScriptArtifact, ScriptReceipt, ScriptRun, ScriptRunProfile, ScriptStatus,
};
use aidash_application::script_tools::{ScriptOutcome, program, ready, run_command};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{app_api::flows, nodes::NodeName, tool::script::ScriptReplay};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use serde_json::Value;
use std::time::Duration;
use uuid::Uuid;

/// How long a credential outlives its script's own limit, so the Runner can
/// still report the end. The end itself revokes it.
const CREDENTIAL_GRACE: Duration = Duration::from_secs(120);
/// Attempts to record an end while another transaction holds a row.
const SETTLE_ATTEMPTS: u32 = 20;
const SETTLE_PAUSE: Duration = Duration::from_millis(250);
/// A stored bundle is refused beyond this. Its writer allows less.
const MAX_BUNDLE_BYTES: u64 = 32 * 1024 * 1024;

/// How a Script tool call ended for its caller.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ScriptEnd {
	Succeeded(Value),
	/// It never started, so nothing ran.
	Refused(String),
	Failed(String),
	/// It was sent, and nobody knows how it ended.
	Uncertain {
		reason: String,
		replay: ScriptReplay,
	},
}

impl ScriptEnd {
	/// The end a finished invocation recorded. `None` while it runs.
	pub(crate) fn of(record: &InvocationRecord) -> Option<Self> {
		let reason = || {
			record
				.error
				.clone()
				.unwrap_or_else(|| format!("the Script tool call was {}", record.status.as_str()))
		};
		match record.status {
			InvocationStatus::Running => None,
			InvocationStatus::Succeeded => Some(Self::Succeeded(
				record.output.clone().unwrap_or(Value::Null),
			)),
			InvocationStatus::Refused => Some(Self::Refused(reason())),
			InvocationStatus::Failed | InvocationStatus::Cancelled => Some(Self::Failed(reason())),
			InvocationStatus::Uncertain => Some(Self::Uncertain {
				reason: reason(),
				replay: record.replay,
			}),
		}
	}
}

/// Runs the Script tool call `call` of `run` to its end. An earlier worker may
/// have started it; the Runner keys the command by the invocation, so it never
/// runs twice. `Err` means that nothing is decided yet and the step may retry.
pub(crate) async fn execute(
	outside: &mut OutsideTx,
	store: &Store,
	authority: &WorkerAuthority,
	run: &Run,
	call: ScriptCall<'_>,
) -> Result<ScriptEnd> {
	let record = match authority
		.script_invocation(outside, store, run, call)
		.await?
	{
		StartInvocationOutcome::Started(record) | StartInvocationOutcome::Deduplicated(record) => {
			record
		}
		StartInvocationOutcome::UncertainConflict(record) => {
			return Ok(ScriptEnd::Uncertain {
				replay: record.replay,
				reason: record
					.error
					.unwrap_or_else(|| "an earlier call may have changed something".into()),
			});
		}
	};
	if let Some(end) = ScriptEnd::of(&record) {
		return Ok(end);
	}
	let admitted = match authority.admit_script(outside, store, run, &record).await {
		Ok(admitted) => admitted,
		Err(error) => return refuse(outside, store, &record, error).await,
	};
	if let Err(reason) = matches_schema(&record.input, &admitted.config.input_schema) {
		let reason = format!("the input does not match the tool's input schema: {reason}");
		return refuse(outside, store, &record, Error::Invalid(reason)).await;
	}
	let artifacts = match dependency_files(outside, store, &record.tenant, &admitted.bundles).await
	{
		Ok(artifacts) => artifacts,
		Err(error) => return refuse(outside, store, &record, error).await,
	};
	ready(outside, &admitted.pod).await?;
	// From here the command may exist, so every way out ends in a settlement.
	match dispatch(outside, store, run, &record, &admitted, artifacts).await? {
		Sent::Outcome(outcome) => {
			let end = decide(&admitted.config.output_schema, &outcome);
			settle(outside, store, &record, end).await
		}
		Sent::Nothing(end) => Ok(end),
	}
}

/// Ends a call that can never start. Another failure is left for a retry.
async fn refuse(
	outside: &mut OutsideTx,
	store: &Store,
	record: &InvocationRecord,
	error: Error,
) -> Result<ScriptEnd> {
	// An earlier worker may have sent the command: only the Runner knows its end.
	if record.dispatched_at.is_some() {
		return Err(error);
	}
	let (Error::Invalid(reason)
	| Error::Unprocessable(reason)
	| Error::NotFound(reason)
	| Error::Refused(reason)) = &error
	else {
		return Err(error);
	};
	let scope = TenancyScope::tenant(&record.tenant)?;
	let mut attempt = 0;
	let now = loop {
		let refused = store
			.pool
			.scoped_with(outside, &scope, async |tx| match settlement::refuse_unsent(
				&mut **tx,
				&record.tenant,
				record.id,
				reason,
			)
			.await?
			{
				Some(refused) => Ok(refused),
				None => current(&mut **tx, record).await,
			})
			.await;
		match refused {
			Err(busy) if busy.has_database_code("55P03") && attempt < SETTLE_ATTEMPTS => {
				attempt += 1;
				tokio::time::sleep(SETTLE_PAUSE).await;
			}
			other => break other?,
		}
	};
	// Still open: another worker sent the command since this one read the call.
	let Some(end) = ScriptEnd::of(&now) else {
		return Err(error);
	};
	tracing::info!(invocation = %record.id, %reason, "a Script tool call was refused");
	Ok(end)
}

/// The invocation as it is stored now.
async fn current(
	tx: &mut dyn TransactionExecutor,
	record: &InvocationRecord,
) -> Result<InvocationRecord> {
	script_tools::get_invocation(tx, &record.tenant, record.id)
		.await?
		.ok_or_else(|| Error::NotFound("Script tool invocation".into()))
}

/// The files of the stored `bundles` that `runnable` found for a tool.
pub(crate) async fn dependency_files(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	bundles: &[(ValidatedDependencyLock, String)],
) -> Result<Vec<ScriptArtifact>> {
	let mut artifacts = Vec::new();
	for (lock, digest) in bundles {
		let gone = || {
			Error::Invalid(format!(
				"the stored {} dependencies are gone",
				lock.ecosystem
			))
		};
		let size = bundle_size(outside, store, tenant, digest)
			.await?
			.ok_or_else(gone)?;
		if size > MAX_BUNDLE_BYTES {
			return Err(Error::Invalid(
				"the stored dependencies are larger than allowed".into(),
			));
		}
		let bytes = StoredBlob::new(tenant, digest, size)
			.read(store, outside, 0..size)
			.await?
			.ok_or_else(gone)?;
		artifacts.extend(open_bundle(lock, digest, &bytes)?);
	}
	Ok(artifacts)
}

/// The size the catalogue records for a stored bundle.
async fn bundle_size(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	digest: &str,
) -> Result<Option<u64>> {
	let scope = TenancyScope::tenant(tenant)?;
	let size: Option<i64> = native::query_scalar(
		&Query::select()
			.column(Alias::new("size"))
			.from(Alias::new("core_blobs"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("digest").eq(Expr::value(digest)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(store.pool.in_scope_with(outside, &scope))
	.await?;
	size.map(|size| {
		u64::try_from(size)
			.map_err(|_| Error::Internal("a stored bundle has a negative size".into()))
	})
	.transpose()
}

/// What became of a command that was ready to go.
enum Sent {
	Outcome(ScriptOutcome),
	/// The call had ended, so the Runner never got it from here.
	Nothing(ScriptEnd),
}

/// Sends the command and waits for its end. `Err` only before it was sent.
async fn dispatch(
	outside: &mut OutsideTx,
	store: &Store,
	run: &Run,
	record: &InvocationRecord,
	admitted: &Admitted,
	artifacts: Vec<ScriptArtifact>,
) -> Result<Sent> {
	let space = admitted
		.pod
		.scratch_space_id()
		.parse::<Uuid>()
		.map_err(|_| Error::Internal("the Task Pod names no Scratch Space".into()))?;
	// A pure script reaches nothing, so it gets no credential either.
	let credential = if admitted.config.declared_effects.is_empty() {
		None
	} else {
		let ttl = Duration::from_secs(COMMAND_SECONDS.get().into()) + CREDENTIAL_GRACE;
		let token = issue_command_credential(
			outside,
			store,
			CommandCredential {
				tenant: &record.tenant,
				space,
				run: run.id,
				invocation: record.id,
				subject: &record.caller_subject,
				ttl,
			},
		)
		.await?;
		Some(EgressCredential(token))
	};
	let scope = TenancyScope::tenant(&record.tenant)?;
	let dispatch = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let dispatch = script_tools::mark_dispatched(
				&mut **tx,
				&record.tenant,
				record.id,
				chrono::Utc::now(),
			)
			.await?;
			// Its ending could not revoke a credential issued after it.
			if matches!(dispatch, Dispatch::Ended(_)) {
				revoke_invocation_credentials_in(&mut **tx, &record.tenant, record.id).await?;
			}
			Ok(dispatch)
		})
		.await?;
	let repeated = match dispatch {
		Dispatch::First => false,
		Dispatch::Repeated => true,
		Dispatch::Ended(ended) => {
			return ScriptEnd::of(&ended)
				.map(Sent::Nothing)
				.ok_or_else(|| Error::Internal("an ended Script tool call still runs".into()));
		}
	};
	let command = ScriptRun {
		profile: ScriptRunProfile::ScriptTool,
		operation_id: record.id,
		scratch_space_id: space,
		run_id: run.id,
		node: record.node.clone(),
		program: program(&admitted.config, artifacts),
		input: record.input.clone(),
		proxy_credential: credential,
		// A file it left behind would reach people no approval names.
		private_files: !admitted.config.data_flows.is_empty(),
		seconds: COMMAND_SECONDS,
	};
	let outcome = run_command(outside, &*admitted.pod.runtime, &command, repeated).await;
	Ok(Sent::Outcome(outcome))
}

/// What an outcome means for the invocation.
#[derive(Debug, Clone, PartialEq)]
struct Decided {
	status: InvocationStatus,
	output: Option<Value>,
	error: Option<String>,
	image_digest: Option<String>,
}

impl Decided {
	/// The end of a call that read data from outside its Node. Its result and
	/// error have no approved destination, so they may only say that it ended.
	fn withheld(self, is_router: bool) -> Self {
		let told = self
			.output
			.as_ref()
			.is_some_and(|output| !flows::says_nothing_for(output, is_router));
		Self {
			status: if told {
				InvocationStatus::Failed
			} else {
				self.status
			},
			error: (told || self.error.is_some()).then(|| {
				"the script read data from outside its Node, so what it returned is not kept".into()
			}),
			output: self.output.filter(|_| !told),
			image_digest: self.image_digest,
		}
	}
}

fn decide(output_schema: &Value, outcome: &ScriptOutcome) -> Decided {
	let failed = |status, error: String, image_digest: Option<String>| Decided {
		status,
		output: None,
		error: Some(error),
		image_digest,
	};
	match outcome {
		ScriptOutcome::Ended(ScriptReceipt {
			output: Some(output),
			image_digest,
			..
		}) => match matches_schema(output, output_schema) {
			Ok(()) => Decided {
				status: InvocationStatus::Succeeded,
				output: Some(output.clone()),
				error: None,
				image_digest: image_digest.clone(),
			},
			Err(reason) => failed(
				InvocationStatus::Failed,
				format!("the script's output does not match its output schema: {reason}"),
				image_digest.clone(),
			),
		},
		ScriptOutcome::Ended(receipt) => failed(
			if receipt.status == ScriptStatus::Cancelled {
				InvocationStatus::Cancelled
			} else {
				InvocationStatus::Failed
			},
			receipt
				.error
				.clone()
				.unwrap_or_else(|| "the script failed".into()),
			receipt.image_digest.clone(),
		),
		ScriptOutcome::Refused(reason) => failed(
			InvocationStatus::Refused,
			format!("the script did not start: {reason}"),
			None,
		),
		// Whether it may be repeated is the replay class's to say, not the status's.
		ScriptOutcome::Unknown(reason) => failed(
			InvocationStatus::Uncertain,
			format!("how the script ended is not known: {reason}"),
			None,
		),
	}
}

/// Records the end and revokes the credential in one transaction. When the
/// Run ended first, its settlement stands and is returned.
async fn settle(
	outside: &mut OutsideTx,
	store: &Store,
	record: &InvocationRecord,
	decided: Decided,
) -> Result<ScriptEnd> {
	let mut attempt = 0;
	let recorded = loop {
		match record_end(outside, store, record, &decided).await {
			Err(error) if error.has_database_code("55P03") && attempt < SETTLE_ATTEMPTS => {
				attempt += 1;
				tokio::time::sleep(SETTLE_PAUSE).await;
			}
			other => break other,
		}
	};
	match recorded {
		Ok(ended) => ScriptEnd::of(&ended)
			.ok_or_else(|| Error::Internal("a settled Script tool call still runs".into())),
		Err(error) => {
			// The end is not recorded, but the command is over: its credential
			// must not outlive it.
			if let Err(revoke) =
				super::revoke_invocation_credentials(outside, store, &record.tenant, record.id)
					.await
			{
				tracing::error!(
					invocation = %record.id,
					error = %revoke,
					"a Script tool credential was not revoked; it ends with its lifetime"
				);
			}
			Err(error)
		}
	}
}

async fn record_end(
	outside: &mut OutsideTx,
	store: &Store,
	record: &InvocationRecord,
	decided: &Decided,
) -> Result<InvocationRecord> {
	let scope = TenancyScope::tenant(&record.tenant)?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let crossed = match record.run_id {
				Some(run) => {
					let own = NodeName::parse(&record.node)?;
					data_flows::crossed(&mut **tx, &record.tenant, &own, run).await?
				}
				None => false,
			};
			let decided = if crossed {
				let is_router = match (record.duty_id, record.task_id) {
					(Some(duty_id), Some(task_id)) => {
						let role: Option<String> = crate::database::native::query_scalar(
							// orm-query-exception: reads only role without loading script source/stdin
							&Query::select()
								.column(Alias::new("role"))
								.from(Alias::new("duty_script_runs"))
								.and_where(Expr::col("tenant").eq(Expr::value(&record.tenant)))
								.and_where(Expr::col("duty_id").eq(Expr::value(duty_id)))
								.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
								.limit(1)
								.to_string(PostgresQueryBuilder),
						)
						.scalar_optional(&mut **tx)
						.await?;
						role.as_deref() == Some("router")
					}
					_ => false,
				};
				decided.clone().withheld(is_router)
			} else {
				decided.clone()
			};
			let ended = settlement::end(
				&mut **tx,
				&record.tenant,
				record.id,
				Ending {
					status: decided.status,
					output: decided.output.as_ref(),
					error: decided.error.as_deref(),
					image_digest: decided.image_digest.as_deref(),
				},
			)
			.await?;
			match ended {
				Some(ended) => Ok(ended),
				None => current(&mut **tx, record).await,
			}
		})
		.await
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;
	use serde_json::json;

	fn schema() -> Value {
		json!({"type":"object","required":["total"],"properties":{"total":{"type":"integer"}}})
	}

	fn receipt(status: ScriptStatus, output: Option<Value>, error: Option<&str>) -> ScriptOutcome {
		ScriptOutcome::Ended(ScriptReceipt {
			operation_id: Uuid::nil(),
			status,
			ok: output.is_some(),
			output,
			error: error.map(str::to_owned),
			image_digest: Some(format!("sha256:{}", "a".repeat(64))),
			termination_confirmed: true,
		})
	}

	#[rstest]
	#[case::nothing(json!([]), InvocationStatus::Succeeded)]
	#[case::acted(json!({"action":"act"}), InvocationStatus::Succeeded)]
	#[case::told(json!({"total":1}), InvocationStatus::Failed)]
	fn a_call_that_read_past_its_node_only_says_that_it_ended(
		#[case] output: Value,
		#[case] expected: InvocationStatus,
	) {
		let end = |output, error: Option<&str>| {
			Decided {
				status: InvocationStatus::Succeeded,
				output,
				error: error.map(str::to_owned),
				image_digest: None,
			}
			.withheld(true)
		};
		let kept = end(Some(output.clone()), None);
		assert_eq!(kept.status, expected);
		let succeeded = expected == InvocationStatus::Succeeded;
		assert_eq!(kept.output, succeeded.then_some(output));
		assert_eq!(kept.error.is_none(), succeeded);
		let failed = end(None, Some("17 Tasks are late")).error.unwrap();
		assert!(!failed.contains("17"));
	}

	#[rstest]
	#[case::matching(
		receipt(ScriptStatus::Completed, Some(json!({"total":1})), None),
		InvocationStatus::Succeeded
	)]
	#[case::wrong_shape(
		receipt(ScriptStatus::Completed, Some(json!({"total":"one"})), None),
		InvocationStatus::Failed
	)]
	#[case::script_error(
		receipt(ScriptStatus::Failed, None, Some("boom")),
		InvocationStatus::Failed
	)]
	#[case::too_long(
		receipt(ScriptStatus::TimedOut, None, Some("timed out")),
		InvocationStatus::Failed
	)]
	#[case::stopped(
		receipt(ScriptStatus::Cancelled, None, Some("stopped")),
		InvocationStatus::Cancelled
	)]
	#[case::never_started(ScriptOutcome::Refused("full".into()), InvocationStatus::Refused)]
	#[case::unknown(ScriptOutcome::Unknown("lost".into()), InvocationStatus::Uncertain)]
	fn a_call_succeeds_only_with_a_checked_output(
		#[case] outcome: ScriptOutcome,
		#[case] expected: InvocationStatus,
	) {
		let decided = decide(&schema(), &outcome);
		assert_eq!(decided.status, expected);
		assert_eq!(
			decided.output.is_some(),
			expected == InvocationStatus::Succeeded
		);
		assert_eq!(decided.error.is_none(), decided.output.is_some());
	}
}
