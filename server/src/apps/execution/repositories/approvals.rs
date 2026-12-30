//! Native approval adapters retain row locks, ownership updates and event atomicity.
use super::capability_records::{domain, native};
use crate::apps::execution::capabilities::{
	serializers::{
		approvals::{
			ApprovalChoice as NativeChoice, ApprovalDecision as NativeDecision,
			Outbound as NativeOutbound, Revoke as NativeRevoke,
		},
		contracts::FileEntry,
	},
	services::{
		records::{self, Record as NativeRecord},
		sessions,
	},
};
use crate::apps::identity::repositories::approval_preferences as identity;
use crate::{Result as NativeResult, authorization::access::Access, domain::Run, store::Store};
use aidash_application::{
	Error, Result,
	capabilities::approvals::KINDS,
	ports::capabilities::approvals::{ApprovalScope, Creation, Limits},
};
use aidash_domain::capabilities::approvals::ApprovalState;
use aidash_domain::{
	RunMetadata,
	approval_rules::{ApprovalRule, AutoBlocks, Settings},
	capabilities::{
		approvals::{ApprovalChoice, ApprovalDecision, Outbound, Revoke},
		operations::MountedFile,
		records::Record,
	},
	policy::{Evaluation, PolicyBundle, Resource},
	run_input::RunInput,
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, QueryStatementBuilder as _,
	SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;
pub(crate) struct Scope<'a> {
	pub(crate) store: Option<&'a Store>,
	pub(crate) access: &'a mut Access,
	pub(crate) run: Option<Box<Run>>,
	pub(crate) external_agent_approval: bool,
	pub(crate) external_agent_wait: Option<ExternalAgentWait>,
}

pub(crate) struct ExternalAgentWait {
	approval: Uuid,
	wait_ms: u64,
	product: &'static str,
	requested_model: &'static str,
	outcome: &'static str,
}

impl ExternalAgentWait {
	fn from_decision(record: &Record) -> Option<Self> {
		if record.kind != aidash_application::capabilities::approvals::TOOL_CALL {
			return None;
		}
		let outcome = match record.approval_state().ok()? {
			ApprovalState::Approved => "allowed",
			ApprovalState::Denied => "denied",
			_ => return None,
		};
		let started_at = record.data["external_agent_requested_at_ms"].as_i64()?;
		let decided_at: chrono::DateTime<chrono::Utc> =
			record.data["decided_at"].as_str()?.parse().ok()?;
		let wait_ms = u64::try_from(decided_at.timestamp_millis().checked_sub(started_at)?).ok()?;
		let arguments = &record.data["call"]["arguments"];
		Some(Self {
			approval: record.id,
			wait_ms,
			product: aidash_application::external_agent::metric_product(
				arguments["harness"].as_str(),
			),
			requested_model: aidash_application::external_agent::metric_model_family(
				arguments["model"].as_str(),
			),
			outcome,
		})
	}

	pub(crate) fn record(self) {
		metrics::histogram!("aidash_external_agent_approval_wait_seconds",
			"product" => self.product, "requested_model" => self.requested_model, "outcome" => self.outcome)
		.record(self.wait_ms as f64 / 1000.0);
		tracing::info!(approval_id = %self.approval, product = self.product,
			requested_model = self.requested_model, outcome = self.outcome, wait_ms = self.wait_ms,
			"External Agent tool approval decided");
	}
}
fn missing() -> Error {
	Error::Internal("approval repository scope invariant".into())
}
impl From<NativeOutbound> for Outbound {
	fn from(value: NativeOutbound) -> Self {
		Self {
			idempotency_key: value.idempotency_key,
			url: value.url,
		}
	}
}
impl From<NativeRevoke> for Revoke {
	fn from(value: NativeRevoke) -> Self {
		Self {
			idempotency_key: value.idempotency_key,
			expected_revision: value.expected_revision,
		}
	}
}
impl From<NativeDecision> for ApprovalDecision {
	fn from(value: NativeDecision) -> Self {
		Self {
			idempotency_key: value.idempotency_key,
			expected_revision: value.expected_revision,
			choice: match value.choice {
				NativeChoice::AllowOnce => ApprovalChoice::AllowOnce,
				NativeChoice::AllowRun => ApprovalChoice::AllowRun,
				NativeChoice::AllowAlways => ApprovalChoice::AllowAlways,
				NativeChoice::Deny => ApprovalChoice::Deny,
			},
			targets: value.targets,
			expires_at: value.expires_at,
		}
	}
}
#[async_trait]
impl ApprovalScope for Scope<'_> {
	fn principal(&self) -> &str {
		&self.access.identity.subject
	}
	fn credential(&self) -> Uuid {
		self.access.identity.credential_id
	}
	fn subjects(&self) -> &[String] {
		&self.access.subjects
	}
	fn replace_subjects(&mut self, subjects: Vec<String>) -> Vec<String> {
		std::mem::replace(&mut self.access.subjects, subjects)
	}
	fn policy_revision(&self) -> i64 {
		self.access.snapshot.revision
	}
	fn bundle(&self) -> &PolicyBundle {
		&self.access.snapshot.bundle
	}
	fn evaluation(&self, subject: &str, target: &Resource, action: &str) -> Evaluation {
		self.access.evaluation(subject, target, action)
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	fn limits(&self) -> Result<Limits> {
		let profile = &self.store.ok_or_else(missing)?.capabilities.0;
		Ok(Limits {
			admission: profile.admission,
			origins: profile.outbound_origins.clone(),
			approval_seconds: profile.approval_seconds,
			grant_seconds: profile.grant_seconds,
		})
	}
	async fn fills_person_seat(
		&mut self,
		thread: Uuid,
		assignments: &[aidash_domain::tool::conductor::PersonAssignment],
	) -> Result<bool> {
		crate::authorization::execution::conductor::plan::fills_person_seat(
			self.access,
			thread,
			assignments,
		)
		.await
		.map_err(Into::into)
	}
	async fn confirmed_team_edit(&mut self, run: &RunMetadata, input: &Value) -> Result<bool> {
		crate::apps::workspaces::repositories::topology_requests::confirmed(self.access, run, input)
			.await
			.map_err(Into::into)
	}
	async fn run_context(&mut self, id: Uuid) -> Result<RunMetadata> {
		let result: NativeResult<Run> = async {
			let run: Run = {
				let query_bind_1 = id;
				aidash_server::database::query_as(
					&sessions::select("task_executions")
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **self.access.tx)
				.await?
			}
			.ok_or_else(|| Error::NotFound("approval unavailable".into()))?;
			let thread = self.access.thread(run.thread_id).await?;
			self.access.context = thread.attributes.clone();
			Ok(run)
		}
		.await;
		let run = result?;
		let metadata = run.metadata();
		self.run = Some(Box::new(run));
		Ok(metadata)
	}
	async fn interaction_run(&mut self, id: Uuid) -> Result<RunMetadata> {
		// An outbound request acts for the Run: it also stops once the Run may no longer use its
		// Agent or anything its Binding names (the Use Recheck, #769).
		let run = self.access.run_for_action(id).await?;
		let metadata = run.metadata();
		self.run = Some(Box::new(run));
		Ok(metadata)
	}
	async fn context_authority(&mut self) -> Result<()> {
		sessions::context_authority(self.access, self.run.as_deref().ok_or_else(missing)?)
			.await
			.map_err(Into::into)
	}
	async fn require(&mut self, target: &Resource, action: &str) -> Result<()> {
		self.access
			.require(target, action)
			.await
			.map_err(Into::into)
	}
	async fn load(&mut self, id: Uuid, kind: &str) -> Result<Record> {
		records::get_with_grant(self.access, id, kind)
			.await
			.map(domain)
			.map_err(Into::into)
	}
	async fn grants(&mut self, run: Uuid) -> Result<Vec<Record>> {
		let result: NativeResult<Vec<NativeRecord>> = async {
			let grants: Vec<NativeRecord> = {
				let query_bind_1 = &self.access.identity.tenant;
				let query_bind_2 = &self.access.identity.subject;
				let query_bind_3 = run.to_string();
				crate::database::native::query_as(
					&sessions::select("core_records")
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("tenant"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("owner"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_2.to_owned()).into()],
								),
							),
						)
						.and_where(
							Expr::col(Alias::new("kind"))
								.eq(reinhardt::query::Expr::value("grant")),
						)
						.and_where(Expr::col(Alias::new("state")).eq(
							reinhardt::query::Expr::value(ApprovalState::Active.as_str()),
						))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("expires_at")))
								.gt(Expr::current_timestamp()),
						)
						.and_where(SimpleExpr::CustomWithExpr(
							"(data->>'run_id' = ?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						))
						.order_by(Alias::new("id"), Order::Asc)
						.limit(64)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **self.access.tx)
				.await?
			};
			Ok(grants)
		}
		.await;
		result
			.map(|records| records.into_iter().map(domain).collect())
			.map_err(Into::into)
	}

	async fn insert(&mut self, mut creation: Creation) -> Result<Record> {
		if self.external_agent_approval
			&& creation.kind == aidash_application::capabilities::approvals::TOOL_CALL
			&& creation.state == ApprovalState::Pending
		{
			creation.data["external_agent_requested_at_ms"] =
				serde_json::json!(chrono::Utc::now().timestamp_millis());
		}
		let record = records::insert(
			self.access,
			creation.id,
			creation.area,
			creation.kind,
			creation.state.as_str(),
			creation.data,
			creation.expires,
		)
		.await?;
		Ok(domain(record))
	}

	async fn transfer_owner(&mut self, id: Uuid, owner: &str) -> Result<()> {
		let result: NativeResult<()> = async {
			{
				let query_bind_1 = id;
				let query_bind_2 = owner;
				crate::database::native::query(
					&reinhardt::query::Query::update()
						.table(Alias::new("core_records"))
						.value_expr(
							Alias::new("owner"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						)
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **self.access.tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn update(&mut self, record: &mut Record) -> Result<()> {
		let mut current = native(record);
		records::update(self.access, &mut current).await?;
		record.revision = current.revision;
		self.external_agent_wait = ExternalAgentWait::from_decision(record);
		Ok(())
	}
	async fn cached(&mut self, key: Uuid, digest: &str) -> Result<Option<Value>> {
		sessions::cached(self.access, key, digest)
			.await
			.map_err(Into::into)
	}
	async fn cache(&mut self, key: Uuid, digest: &str, value: &Value) -> Result<()> {
		sessions::cache(self.access, key, digest, value)
			.await
			.map_err(Into::into)
	}
	async fn event(&mut self, thread: Uuid, kind: &str, data: Value) -> Result<()> {
		let store = self.store.ok_or_else(missing)?;
		store
			.event(
				&mut self.access.tx,
				store.event_thread(self.run.as_deref(), thread),
				kind,
				data,
			)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn read(&mut self, file: &MountedFile) -> Result<Vec<u8>> {
		self.store
			.ok_or_else(missing)?
			.capabilities
			.read(self.access, &FileEntry::from(file.clone()))
			.await
			.map_err(Into::into)
	}
	async fn approval_settings(&mut self, run: &RunMetadata) -> Result<Option<Settings>> {
		// Without the Store this scope does not know its Node, so no Run is
		// known to execute on its home Node.
		let Some(store) = self.store else {
			return Ok(None);
		};
		let access = &mut *self.access;
		identity::settings_for_run(
			&mut *access.tx,
			&access.snapshot.bundle,
			&access.identity.tenant,
			store.deployment.as_str(),
			access.subjects.first().map(String::as_str),
			run,
		)
		.await
		.map_err(Into::into)
	}
	async fn create_rule(&mut self, owner: &str, rule: ApprovalRule) -> Result<Uuid> {
		let tenant = self.access.identity.tenant.clone();
		let tx = &mut *self.access.tx;
		identity::lock_owner(tx, &tenant, owner).await?;
		Ok(identity::add_rule(tx, &tenant, owner, &rule).await?)
	}
	async fn approval_records(&mut self, run: &RunMetadata) -> Result<Vec<Record>> {
		let result: NativeResult<Vec<NativeRecord>> = async {
			let records: Vec<NativeRecord> = {
				let query_bind_1 = &self.access.identity.tenant;
				let query_bind_2 = run.id.to_string();
				crate::database::native::query_as(
					&sessions::select("core_records")
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("tenant"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.and_where(Expr::col(Alias::new("kind")).is_in(KINDS))
						.and_where(SimpleExpr::CustomWithExpr(
							"(data->>'run_id' = ?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						))
						.order_by(Alias::new("id"), Order::Asc)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **self.access.tx)
				.await?
			};
			Ok(records)
		}
		.await;
		result
			.map(|records| records.into_iter().map(domain).collect())
			.map_err(Into::into)
	}
	async fn run_inputs(&mut self, run: &RunMetadata) -> Result<Vec<RunInput>> {
		crate::apps::execution::models::RunInput::for_run(&mut *self.access.tx, run.id)
			.await
			.map_err(Into::into)
	}
	/// One query that reads only what decided an approval, for every record of
	/// the Run that a person, a rule, a mode or the Decider decided; the counts
	/// are then the domain's, so there is one definition of them.
	async fn auto_blocks(&mut self, run: &RunMetadata) -> Result<AutoBlocks> {
		let result: NativeResult<Vec<Value>> = async {
			let decisions: Vec<Value> = {
				let query_bind_1 = &self.access.identity.tenant;
				let query_bind_2 = run.id.to_string();
				crate::database::native::query_scalar(
					&reinhardt::query::Query::select()
						.expr(Expr::cust(
							"jsonb_build_object('decided_at', data->'decided_at', 'given_by', data->'given_by', 'refused_by', data->'refused_by', 'approval_mode', data->'approval_mode')",
						))
						.from(Alias::new("core_records"))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("tenant"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.and_where(Expr::col(Alias::new("kind")).is_in(KINDS))
						.and_where(SimpleExpr::CustomWithExpr(
							"(data->>'run_id' = ?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						))
						.and_where(Expr::cust(
							"(data->>'decided_at' IS NOT NULL AND (data#>>'{given_by,mode}' = 'auto' OR data#>>'{refused_by,mode}' = 'auto' OR data->>'approval_mode' IN ('allow_once', 'allow_run')))",
						))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_all(&mut **self.access.tx)
				.await?
			};
			Ok(decisions)
		}
		.await;
		let decisions = result.map_err(Error::from)?;
		Ok(AutoBlocks::from_data(&decisions))
	}
}
