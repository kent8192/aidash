//! Owned Access scopes retain authority locks, atomic publication and object guards.
use super::{Operation, external_agent_observations as observations};
use crate::apps::execution::capabilities::{
	serializers::contracts::Area as NativeArea,
	services::{service, sessions},
};
use crate::apps::execution::{
	repositories::{external_agent_profiles, work_queue_signals},
	services::acp_control,
};
use crate::{
	Result as NativeResult,
	authorization::{access::Access, identity::SubjectIdentity},
	store::Store,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_application::{
	OutsideTx, Result,
	ports::capabilities::reconciliation::{
		DirectAcpControl, DirectAcpPermission, ExternalAgentPermission, ExternalArtifactWriter,
		Loaded, OperationReconciliationRepository, OperationReconciliationScope, PermissionVerdict,
		SignInEnd, SignInStart, SignInWait,
	},
};
use aidash_domain::{
	Run,
	capabilities::{
		CoreCapabilities,
		operations::{
			OperationState,
			reconciliation::{Area, Limits, Snapshot},
		},
	},
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::{Value, json};
use uuid::Uuid;
pub(crate) struct Repository<'a> {
	pub(crate) store: &'a Store,
}
struct Scope<'a> {
	store: &'a Store,
	access: &'a mut Access,
	run: Option<Run>,
	area: Option<NativeArea>,
	external_agent_phase: Option<&'static str>,
	external_agent_state: Option<OperationState>,
	external_agent_transition: &'a mut Option<observations::Transition>,
	external_agent_wakes: external_agent_profiles::CardWakes,
}
impl Scope<'_> {
	fn timeout_ceiling(&self, kind: &str) -> Option<u64> {
		self.run
			.as_ref()?
			.context
			.binding_snapshot
			.as_ref()?
			.operation(kind)
			.ok()?
			.narrow
			.limits
			.get("timeout_seconds")
			.copied()
	}

	/// The account this Operation's person uses for `harness`.
	fn external_agent_profile(
		&self,
		harness: aidash_domain::external_agent::Harness,
	) -> Result<aidash_domain::external_agent::AcpProfileKey> {
		aidash_domain::external_agent::AcpProfileKey::new(
			self.access.identity.tenant.clone(),
			self.access.identity.subject.clone(),
			harness,
		)
		.map_err(Into::into)
	}
}
fn domain(operation: &Operation) -> Snapshot {
	Snapshot {
		id: operation.id,
		area_id: operation.area_id,
		run_id: operation.run_id,
		tenant: operation.tenant.clone(),
		principal: operation.principal.clone(),
		credential_id: operation.credential_id,
		subjects: operation.subjects.clone(),
		digest: operation.digest.clone(),
		kind: operation.kind.clone(),
		state: operation.state,
		epoch: operation.epoch,
		generation: operation.generation,
		revision: operation.revision,
		policy_revision: operation.policy_revision,
		input: operation.input.clone(),
		result: operation.result.clone(),
		runner_instance: operation.runner_instance.clone(),
	}
}
fn native(operation: &Snapshot) -> Operation {
	Operation {
		id: operation.id,
		area_id: operation.area_id,
		run_id: operation.run_id,
		tenant: operation.tenant.clone(),
		principal: operation.principal.clone(),
		credential_id: operation.credential_id,
		subjects: operation.subjects.clone(),
		digest: operation.digest.clone(),
		kind: operation.kind.clone(),
		state: operation.state,
		epoch: operation.epoch,
		generation: operation.generation,
		revision: operation.revision,
		policy_revision: operation.policy_revision,
		input: operation.input.clone(),
		result: operation.result.clone(),
		runner_instance: operation.runner_instance.clone(),
	}
}
#[async_trait]
impl OperationReconciliationRepository for Repository<'_> {
	async fn snapshot(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<Snapshot> {
		let result: NativeResult<Snapshot> = async {
			let snapshot: Operation = {
				let query_bind_1 = id;
				crate::database::native::query_as(
					&sessions::select("core_operations")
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
				.fetch_one(self.store.pool.in_scope_with(
					outside,
					&TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance),
				))
				.await?
			};
			Ok(domain(&snapshot))
		}
		.await;
		result.map_err(Into::into)
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		snapshot: &'o Snapshot,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn OperationReconciliationScope,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: snapshot.credential_id,
			tenant: snapshot.tenant.clone(),
			subject: snapshot.principal.clone(),
		};
		let subjects_value = snapshot.subjects.clone();
		let store = self.store;
		let fut =
			Access::scoped_boxed_mode(outside, store, &identity, false, move |access, _within| {
				Box::pin(async move {
					access.subjects =
						serde_json::from_value(subjects_value).map_err(crate::Error::from)?;
					let mut transition = None;
					let mut scope = Scope {
						store,
						access,
						run: None,
						area: None,
						external_agent_phase: None,
						external_agent_state: None,
						external_agent_transition: &mut transition,
						external_agent_wakes: Default::default(),
					};
					work(&mut scope, std::marker::PhantomData)
						.await
						.map_err(crate::Error::from)?;
					let wakes = scope.external_agent_wakes;
					Ok((transition, wakes))
				})
			});
		Box::pin(async move {
			let (transition, wakes) = fut.await?;
			wakes.deliver();
			if let Some(transition) = transition {
				transition.record();
			}
			Ok(())
		})
	}
	async fn withdraw(
		&self,
		outside: &mut aidash_application::OutsideTx,
		snapshot: &Snapshot,
	) -> Result<()> {
		aidash_application::capabilities::withdrawal::withdraw(
			outside,
			&crate::bootstrap::operation_withdrawal_repository(
				self.store,
				aidash_application::tenancy::TenancyScope::tenant(&snapshot.tenant)?,
			),
			snapshot.area_id,
			snapshot.id,
		)
		.await
	}
	fn health_profile(
		&self,
	) -> Result<aidash_domain::capabilities::operations::runner::HealthProfile> {
		crate::bootstrap::runner_health_profile(self.store).map_err(Into::into)
	}
	async fn read_external_material(
		&self,
		outside: &mut aidash_application::OutsideTx,
		snapshot: &Snapshot,
		material: &aidash_application::external_agent::ResolvedMaterial,
		offset: u64,
	) -> Result<Vec<u8>> {
		use crate::apps::execution::repositories::stored_files::{StoredBlob, StoredReader};
		use aidash_application::{
			external_agent::MaterialPartPlan, ports::capabilities::files::StoredFiles as _,
		};
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: snapshot.credential_id,
			tenant: snapshot.tenant.clone(),
			subject: snapshot.principal.clone(),
		};
		let subjects: Vec<String> = serde_json::from_value(snapshot.subjects.clone())?;
		let plan = Access::scoped(outside, self.store, &identity, async |access| {
			access.subjects = subjects;
			let mut check = access.rechecking(snapshot.run_id);
			let run = check.run_for_continued_use(snapshot.run_id).await?;
			crate::apps::execution::repositories::subnodes::require_writable(
				check.tx.native_mut(),
				run.thread_id,
			)
			.await?;
			drop(check);
			aidash_application::external_agent::prepare_material_part(
				&mut crate::bootstrap::file_scope(Some(self.store), access, Some(&run)),
				&run.metadata(),
				material,
				offset,
			)
			.await
			.map_err(crate::Error::from)
		})
		.await?;
		match plan {
			MaterialPartPlan::Ready(bytes) => Ok(bytes),
			MaterialPartPlan::Stored {
				file,
				offset,
				limit,
			} => {
				StoredReader::new(self.store, outside, &snapshot.tenant)
					.read_range(&file, offset, limit)
					.await
			}
			MaterialPartPlan::Seat {
				tenant,
				digest,
				size,
				offset,
				limit,
			} => StoredBlob::new(&tenant, &digest, size)
				.read_from(self.store, outside, offset, limit)
				.await?
				.ok_or_else(|| aidash_application::Error::NotFound("file unavailable".into())),
			MaterialPartPlan::Scratch(part) => part.read(outside).await,
		}
	}
	async fn check_external_agent_claude_gateway(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		operation: Uuid,
		tenant: &str,
		subject: &str,
		owner: aidash_domain::external_agent::SecretOwnerScope,
	) -> Result<()> {
		use aidash_domain::external_agent::{CLAUDE_API_KEY_SECRET, CLAUDE_API_ORIGIN};
		let tenant_secrets = self.store.tenant_secrets.as_ref().ok_or_else(|| {
			aidash_application::Error::Invalid(aidash_domain::tenant_secrets::UNAVAILABLE.into())
		})?;
		let (person, secret_owner) =
			crate::apps::execution::repositories::egress::key_of(owner, subject);
		let call =
			crate::apps::execution::repositories::egress::claude_secret_call(operation, tenant);
		tenant_secrets
			.call_secret_for(
				tenant,
				person,
				CLAUDE_API_KEY_SECRET,
				secret_owner,
				CLAUDE_API_ORIGIN,
				call,
			)
			.await?;
		Ok(())
	}
	async fn try_acquire_external_artifact_writer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		job: Uuid,
	) -> Result<Option<ExternalArtifactWriter>> {
		outside.require_disposed("try_acquire_external_artifact_writer")?;
		let writer = self
			.store
			.pool
			.in_flight()
			.try_acquire_artifact_writer(job)
			.await?;
		Ok(writer.map(|guard| Box::new(guard) as ExternalArtifactWriter))
	}
	async fn retain_external_artifacts(
		&self,
		outside: &mut aidash_application::OutsideTx,
		snapshot: &Snapshot,
		runner: &dyn aidash_application::ports::capabilities::runner::RunnerTransport,
		job: Uuid,
		files: &[aidash_application::external_agent::TransferFile],
	) -> Result<Value> {
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: snapshot.credential_id,
			tenant: snapshot.tenant.clone(),
			subject: snapshot.principal.clone(),
		};
		let subjects: Vec<String> = serde_json::from_value(snapshot.subjects.clone())?;
		let run_id = snapshot.run_id;
		// The Run, its Subnode and the file write are checked in the transaction
		// that asks for the Pod and again in the one that takes it.
		let mut rounds = super::pods::Rounds::default();
		let context = Access::scoped(outside, self.store, &identity, async |access| {
			access.subjects.clone_from(&subjects);
			let run = access
				.rechecking(run_id)
				.run_for_continued_use(run_id)
				.await?;
			Ok((run.task_id, run.thread_id, run.node.clone()))
		})
		.await?;
		// While storage is held, neither a Pod is asked for nor, if the hold
		// began during the wait for one, anything written to it.
		let (tenant, task_id) = (snapshot.tenant.as_str(), context.0);
		super::pods::require_app_writable_storage(outside, self.store, tenant, task_id).await?;
		let pod = loop {
			let attempt = Access::scoped(outside, self.store, &identity, async |access| {
				access.subjects.clone_from(&subjects);
				let mut check = access.rechecking(run_id);
				let run = check.run_for_continued_use(run_id).await?;
				crate::apps::execution::repositories::subnodes::require_writable(
					check.tx.native_mut(),
					run.thread_id,
				)
				.await?;
				let area = sessions::for_run(&mut check, &run).await?;
				drop(check);
				sessions::authorize(access, &area, "file.write").await?;
				if (run.task_id, run.thread_id, run.node.clone()) != context {
					return Err(crate::Error::Conflict(
						"SCRATCH_CONTEXT_CHANGED: the Run changed while the Task Pod was placed. Retain the artifacts again.".into(),
					));
				}
				super::pods::tool_context(self.store, access, &run.metadata(), rounds.placed())
					.await
					.map_err(crate::Error::from)
			})
			.await;
			if let std::ops::ControlFlow::Break(pod) =
				rounds.settle(outside, self.store, attempt).await
			{
				break pod;
			}
		}?
		.ok_or_else(|| aidash_application::Error::Conflict("Scratch Space is unavailable".into()))?;
		super::pods::require_app_writable_storage(outside, self.store, tenant, task_id).await?;
		// Fixed when the job was admitted, so an edit goes back where the file came from.
		let materials: Option<Vec<aidash_application::external_agent::ResolvedMaterial>> =
			serde_json::from_value(snapshot.input["materials"].clone())?;
		let profile = snapshot.input["job"]["harness"]
			.as_str()
			.and_then(|raw| acp_control::parse_harness(raw).ok())
			.and_then(|harness| {
				aidash_domain::external_agent::AcpProfileKey::new(
					snapshot.tenant.clone(),
					snapshot.principal.clone(),
					harness,
				)
				.ok()
			});
		super::external_agent_artifacts::retain(
			outside,
			self.store,
			&snapshot.tenant,
			profile.as_ref(),
			runner,
			&pod,
			snapshot.run_id,
			job,
			self.store.capabilities.0.working_bytes,
			files,
			&materials.unwrap_or_default(),
			snapshot.input["output_prefix"].as_str(),
		)
		.await
	}
	#[allow(clippy::too_many_arguments)]
	async fn prepare_external_agent_direct_control(
		&self,
		outside: &mut aidash_application::OutsideTx,
		snapshot: &Snapshot,
		job_id: Uuid,
		profile_mode: aidash_domain::external_agent::AcpProfileMode,
		job: &Value,
		materials: &[aidash_application::external_agent::ResolvedMaterial],
		prior_exchange: Option<Uuid>,
	) -> Result<Option<DirectAcpControl>> {
		let base_url = self
			.store
			.capabilities
			.0
			.runner
			.as_ref()
			.and_then(|runner| runner.acp_control_url.clone())
			.or_else(|| std::env::var("AIDASH_ACP_CONTROL_URL").ok())
			.map(|s| s.trim_end_matches('/').to_owned())
			.filter(|s| !s.is_empty());
		let (Some(base_url), Some(in_process)) = (base_url, self.store.in_process.get()) else {
			return Ok(None);
		};
		let harness_raw = job["harness"]
			.as_str()
			.ok_or_else(|| aidash_application::Error::Invalid("missing ACP harness".into()))?;
		let harness =
			acp_control::parse_harness(harness_raw).map_err(aidash_application::Error::from)?;
		let profile = aidash_domain::external_agent::AcpProfileKey::new(
			snapshot.tenant.clone(),
			snapshot.principal.clone(),
			harness,
		)?;
		// Stage one admitted input at a time through the shared `WorkerSpool`
		// so RAM stays bounded to one chunk and spool usage stays within
		// `AIDASH_WORKER_SPOOL_MAX_BYTES`.
		let mut input_blobs = std::collections::BTreeMap::new();
		let mut files = Vec::with_capacity(materials.len());
		for material in materials {
			use sha2::Digest as _;
			use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};
			let (_spool_guard, mut temp_file) = acp_control::open_acp_spool_file(
				self.store.step_admission.spool(),
				&profile.tenant,
				material.file.size,
				"acp_input_stage",
			)
			.await
			.map_err(aidash_application::Error::from)?;
			let spool_io = |err: std::io::Error| match &_spool_guard {
				Some(guard) => guard.map_io_error(err),
				None => aidash_application::Error::Internal(format!(
					"ACP input spool I/O failed: {err}"
				)),
			};
			let mut hasher = sha2::Sha256::new();
			let mut offset = 0u64;
			while offset < material.file.size {
				let chunk = self
					.read_external_material(outside, snapshot, material, offset)
					.await?;
				if chunk.is_empty() {
					return Err(aidash_application::Error::Conflict("FILE_CHANGED".into()));
				}
				let next_offset = offset
					.checked_add(chunk.len() as u64)
					.ok_or_else(|| aidash_application::Error::Conflict("FILE_CHANGED".into()))?;
				if next_offset > material.file.size {
					return Err(aidash_application::Error::Conflict("FILE_CHANGED".into()));
				}
				hasher.update(&chunk);
				temp_file.write_all(&chunk).await.map_err(spool_io)?;
				offset = next_offset;
			}
			temp_file
				.seek(std::io::SeekFrom::Start(0))
				.await
				.map_err(spool_io)?;
			let digest = aidash_domain::capabilities::Digest::from_bytes(hasher.finalize().into());
			if digest.to_string() != material.file.digest {
				return Err(aidash_application::Error::Conflict("FILE_CHANGED".into()));
			}
			let holder_id = format!("{job_id}/{}", material.file.id);
			let entry = acp_control::put_raw_blob_from_reader(
				outside,
				self.store,
				&profile.tenant,
				"acp_input",
				&holder_id,
				digest,
				offset,
				Box::pin(temp_file),
			)
			.await
			.map_err(aidash_application::Error::from)?;
			input_blobs.insert(material.file.id, entry);
			files.push(serde_json::to_value(&material.file)?);
		}
		let token = acp_control::prepare_job(
			outside,
			self.store,
			&in_process.config.transaction_seed_key,
			&profile,
			snapshot.run_id,
			job_id,
			profile_mode,
			job.clone(),
			files,
			input_blobs,
			prior_exchange,
		)
		.await
		.map_err(aidash_application::Error::from)?;
		Ok(Some(DirectAcpControl {
			url: format!("{base_url}/internal/acp/v1/jobs/{job_id}"),
			token,
			egress_ip: None,
			egress_port: None,
		}))
	}
	async fn reattach_external_agent_direct_control(
		&self,
		outside: &mut OutsideTx,
		snapshot: &Snapshot,
		job_id: Uuid,
	) -> Result<Option<DirectAcpControl>> {
		let base_url = self
			.store
			.capabilities
			.0
			.runner
			.as_ref()
			.and_then(|runner| runner.acp_control_url.clone())
			.or_else(|| std::env::var("AIDASH_ACP_CONTROL_URL").ok())
			.map(|s| s.trim_end_matches('/').to_owned())
			.filter(|s| !s.is_empty());
		let (Some(base_url), Some(in_process), Some(profile)) = (
			base_url,
			self.store.in_process.get(),
			snapshot_profile(snapshot),
		) else {
			return Ok(None);
		};
		let Some(token) = acp_control::refresh_job_token(
			outside,
			self.store,
			&in_process.config.transaction_seed_key,
			&profile,
			snapshot.run_id,
			job_id,
		)
		.await
		.map_err(aidash_application::Error::from)?
		else {
			return Ok(None);
		};
		Ok(Some(DirectAcpControl {
			url: format!("{base_url}/internal/acp/v1/jobs/{job_id}"),
			token,
			egress_ip: None,
			egress_port: None,
		}))
	}
	async fn direct_control_pending_permissions(
		&self,
		outside: &mut OutsideTx,
		snapshot: &Snapshot,
		job_id: Uuid,
	) -> Result<Vec<DirectAcpPermission>> {
		let Some(profile) = snapshot_profile(snapshot) else {
			return Ok(Vec::new());
		};
		acp_control::pending_permissions(outside, self.store, &profile, job_id)
			.await
			.map_err(Into::into)
	}
	async fn direct_control_answer_permission(
		&self,
		outside: &mut OutsideTx,
		snapshot: &Snapshot,
		job_id: Uuid,
		permission_id: &str,
		answer: &str,
	) -> Result<bool> {
		let Some(profile) = snapshot_profile(snapshot) else {
			return Ok(false);
		};
		acp_control::answer_permission(outside, self.store, &profile, job_id, permission_id, answer)
			.await
			.map_err(Into::into)
	}
	async fn direct_control_sign_in_challenge(
		&self,
		outside: &mut OutsideTx,
		snapshot: &Snapshot,
		job_id: Uuid,
	) -> Result<Option<Result<Value>>> {
		let Some(profile) = snapshot_profile(snapshot) else {
			return Ok(None);
		};
		let Some(outcome) = acp_control::sign_in_challenge(outside, self.store, &profile, job_id)
			.await
			.map_err(aidash_application::Error::from)?
		else {
			return Ok(None);
		};
		Ok(Some(match outcome {
			Ok(challenge) => serde_json::to_value(challenge).map_err(Into::into),
			Err(err) => Err(err.into()),
		}))
	}
	async fn direct_control_completion(
		&self,
		outside: &mut OutsideTx,
		snapshot: &Snapshot,
		job_id: Uuid,
	) -> Result<Option<Value>> {
		let Some(profile) = snapshot_profile(snapshot) else {
			return Ok(None);
		};
		acp_control::completion(outside, self.store, &profile, job_id)
			.await
			.map_err(Into::into)
	}
	async fn direct_control_finish(
		&self,
		outside: &mut OutsideTx,
		snapshot: &Snapshot,
		job_id: Uuid,
	) -> Result<()> {
		let Some(profile) = snapshot_profile(snapshot) else {
			return Ok(());
		};
		acp_control::finish_job(outside, self.store, &profile, job_id)
			.await
			.map_err(Into::into)
	}
}

fn snapshot_profile(snapshot: &Snapshot) -> Option<aidash_domain::external_agent::AcpProfileKey> {
	let raw = snapshot.input["job"]["harness"].as_str()?;
	let harness = acp_control::parse_harness(raw).ok()?;
	aidash_domain::external_agent::AcpProfileKey::new(
		snapshot.tenant.clone(),
		snapshot.principal.clone(),
		harness,
	)
	.ok()
}
#[async_trait]
impl OperationReconciliationScope for Scope<'_> {
	fn external_agent_permission_wait_seconds(&self) -> Option<u64> {
		Some(self.store.capabilities.0.approval_seconds)
	}
	async fn schedule_direct_control_cleanup(
		&mut self,
		snapshot: &Snapshot,
		job_id: Uuid,
	) -> Result<()> {
		let Some(profile) = snapshot_profile(snapshot) else {
			return Ok(());
		};
		external_agent_profiles::enqueue_cleanup(
			self.access.tx.as_mut(),
			&profile,
			job_id,
			chrono::Utc::now(),
		)
		.await
		.map_err(Into::into)
	}
	async fn external_agent_permission(
		&mut self,
		request: ExternalAgentPermission,
	) -> Result<PermissionVerdict> {
		use aidash_application::capabilities::approvals::{
			ToolCallApproval, ToolCallRequest, ToolCallTarget, tool_call,
		};
		let run = self.run.clone().ok_or_else(|| {
			aidash_application::Error::Internal("reconciliation scope loaded".into())
		})?;
		let area = self.area.as_ref().map(|area| area.id);
		// The approval is the ordinary Tool call approval of the person the Run's
		// chain starts at, naming the External Agent as the tool and the mapped
		// Aidash action as its operation, so their Approval Rules and mode, the
		// Thread's approval prompt and the approval record all apply unchanged.
		let key = format!("{}:{}", request.job, request.request);
		let tool = ToolCallTarget::Registry(aidash_domain::registry::EntityRef {
			id: format!("external_agent.{}", request.harness),
			version: "acp".into(),
		});
		let call = aidash_domain::provider::ToolCall {
			id: key.clone(),
			name: "external_agent_permission".into(),
			arguments: json!({
				"harness": request.harness, "kind": request.kind, "title": request.title,
				"locations": request.locations, "job": request.job,
			}),
		};
		let mut scope = crate::bootstrap::approval_scope(Some(self.store), self.access);
		scope.run = Some(Box::new(run.clone()));
		let outcome = tool_call(
			&mut scope,
			&run.metadata(),
			ToolCallRequest {
				key,
				tool,
				operation: request.action.name().into(),
				call,
				area,
				read_only: false,
				host: None,
				context_revision: None,
				ask_person: !request.action.decidable_in_advance(),
			},
		)
		.await?;
		Ok(match outcome {
			ToolCallApproval::Approved { .. } => PermissionVerdict::Allow,
			ToolCallApproval::Pending { .. } => PermissionVerdict::Pending,
			ToolCallApproval::Refused(_) => PermissionVerdict::Reject,
		})
	}
	fn limits(&self) -> Limits {
		let profile = &self.store.capabilities.0;
		Limits {
			admission: profile.admission,
			working_bytes: profile.working_bytes,
			output_bytes: profile.output_bytes,
			read_bytes: crate::apps::execution::repositories::files::run_read_bytes(
				self.run.as_ref(),
			),
			maximum_seconds: profile.maximum_seconds,
		}
	}
	async fn load(&mut self, id: Uuid, run: Uuid) -> Result<Loaded> {
		// The Read Recheck runs on its own 30 second loop (`read_recheck`), so this
		// pass does not walk what the Run has read. Loading is this pass's
		// Continuation Check, whose repeated allows add no row (ADR 0116). What the
		// pass does with the loaded operation is not part of it. It still refuses once
		// the Run may no longer use what its Binding names (the Use Recheck, #769).
		let mut check = self.access.rechecking(run);
		let run = check.run_for_continued_use(run).await?;
		crate::apps::execution::repositories::subnodes::require_writable(
			check.tx.native_mut(),
			run.thread_id,
		)
		.await?;
		let area = sessions::for_run(&mut check, &run).await?;
		let operation = super::get(&mut check, id).await?;
		drop(check);
		let result = Loaded {
			run: run.metadata(),
			area: Area {
				id: area.id,
				thread_id: area.thread_id,
				generation: area.generation,
				revision: area.revision,
				epoch: area.epoch,
				manifest: json!([]),
			},
			operation: domain(&operation),
		};
		if result.operation.kind == aidash_domain::external_agent::TOOL {
			self.external_agent_phase = Some(observations::phase(&result.operation));
			self.external_agent_state = Some(result.operation.state);
		}
		self.run = Some(run);
		self.area = Some(area);
		Ok(result)
	}
	async fn configuration(&mut self) -> Result<CoreCapabilities> {
		let run = self.run.as_ref().expect("reconciliation scope loaded");
		// The Agent's own Catalog Approval is part of the Continuation Check too.
		service::settings(&mut self.access.rechecking(run.id), run)
			.await
			.map(|config| config.core_capabilities)
			.map_err(Into::into)
	}
	async fn require_builtin(&mut self, kind: &str) -> Result<()> {
		let run = self.run.as_ref().expect("reconciliation scope loaded");
		let snapshot = run.context.binding_snapshot.as_ref().ok_or_else(|| {
			aidash_application::Error::Invalid("Run has no admitted Binding snapshot".into())
		})?;
		let resource = self.access.resource(
			"tool",
			snapshot
				.operation(if kind == "python" {
					"code_interpreter"
				} else {
					kind
				})?
				.identity
				.resource_id(),
			json!({}),
		);
		self.access
			.require(&resource, "tool.invoke")
			.await
			.map_err(Into::into)
	}
	async fn external_agent_authorization_basis(
		&mut self,
	) -> Result<aidash_domain::external_agent::ExternalAgentAuthorizationBasis> {
		Ok(self
			.run
			.as_ref()
			.and_then(|run| run.context.external_agent_seat.as_ref())
			.map_or(
				aidash_domain::external_agent::ExternalAgentAuthorizationBasis::ToolDelegation,
				|seat| seat.authorization.clone(),
			))
	}
	async fn require_external_agent_seat(&mut self) -> Result<()> {
		let run = self.run.as_ref().expect("reconciliation scope loaded");
		crate::authorization::execution::conductor::teams::require_current_seat(self.access, run)
			.await?;
		if crate::apps::identity::repositories::execution::guard::use_block(
			self.access,
			&run.metadata(),
			false,
		)
		.await?
		.is_some()
		{
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(())
	}
	async fn set_area(&mut self, state: &str) -> Result<()> {
		super::set_area(
			self.access,
			self.area.as_ref().unwrap().id,
			state,
			self.area.as_ref().unwrap().epoch,
		)
		.await
		.map_err(Into::into)
	}
	async fn persist(&mut self, operation: &Snapshot) -> Result<()> {
		super::persist(self.access, &native(operation)).await?;
		if let Some(previous) = self.external_agent_phase {
			let current = observations::phase(operation);
			if current != previous {
				*self.external_agent_transition =
					Some(observations::Transition::new(operation, previous, current));
			}
			let was_settled = self
				.external_agent_state
				.is_some_and(|state| !state.active());
			if !was_settled
				&& let Some(kind) = work_queue_signals::AcpSignalKind::of(
					operation.state.as_str(),
					&operation.result,
				) {
				let tenant = self.access.identity.tenant.clone();
				work_queue_signals::record_acp_signal(
					self.access.tx.as_mut(),
					&tenant,
					operation.run_id,
					operation.id,
					kind,
					operation.result["retry_after_secs"]
						.as_u64()
						.map(std::time::Duration::from_secs),
				)
				.await?;
			}
			if !was_settled
				&& operation.state == OperationState::Completed
				&& let Ok(harness) =
					serde_json::from_value(operation.input["job"]["harness"].clone())
			{
				let profile = self.external_agent_profile(harness)?;
				let wakes = external_agent_profiles::account_answered(
					self.store,
					self.access.tx.as_mut(),
					&profile,
					operation.id,
				)
				.await?;
				self.external_agent_wakes.extend(wakes);
			}
			self.external_agent_state = Some(operation.state);
			self.external_agent_phase = Some(current);
		}
		Ok(())
	}
	async fn record_external_agent_history(
		&mut self,
		run: Uuid,
		exchange: Uuid,
		records: Vec<Value>,
	) -> Result<()> {
		use crate::apps::execution::repositories::external_agent_history;
		let tenant = self.access.identity.tenant.clone();
		external_agent_history::capture(&mut self.access.tx, &tenant, run, exchange, records)
			.await
			.map_err(Into::into)
	}
	async fn open_external_agent_sign_in(
		&mut self,
		operation: Uuid,
		job: Uuid,
		harness: &str,
	) -> Result<Uuid> {
		use crate::apps::execution::services::human_interaction::ExternalAgentSignInFacts;
		use aidash_domain::external_agent::Harness;
		let run = self.run.as_ref().expect("reconciliation scope loaded");
		let (harness, product) = match harness {
			"codex" => (Harness::Codex, "ChatGPT (Codex)"),
			"claude_code" => (Harness::ClaudeCode, "Claude Code"),
			"antigravity" => (Harness::Antigravity, "Antigravity"),
			_ => {
				return Err(aidash_application::Error::Invalid(
					"unknown External Agent".into(),
				));
			}
		};
		let facts = ExternalAgentSignInFacts {
			reason: format!("Sign in to {product} using the account you want this Task to use."),
			run_id: run.id.to_string(),
			harness,
			external_agent_operation: operation,
			external_agent_job: job,
		};
		let resource = self.access.resource("run", run.id, json!({}));
		self.access.require(&resource, "human.request").await?;
		let tx = self.access.tx.as_mut();
		crate::apps::execution::models::HumanRequest::require_active_run(tx, run.id).await?;
		let request = self
			.store
			.human_request_in(
				tx,
				run,
				aidash_domain::external_agent::SIGN_IN_REQUEST_KIND,
				&serde_json::to_string(&facts)?,
				&format!("external-agent-login:{job}"),
			)
			.await?;
		let profile = self.external_agent_profile(harness)?;
		external_agent_profiles::sign_in_asked(self.access.tx.as_mut(), &profile, job, request.id)
			.await?;
		Ok(request.id)
	}
	async fn external_agent_begin_sign_in(
		&mut self,
		job: Uuid,
		harness: aidash_domain::external_agent::Harness,
		observed_generation: u64,
	) -> Result<SignInStart> {
		let profile = self.external_agent_profile(harness)?;
		external_agent_profiles::begin_sign_in(
			self.store,
			self.access.tx.as_mut(),
			&profile,
			job,
			observed_generation,
		)
		.await
		.map_err(Into::into)
	}
	async fn external_agent_sign_in_ended(
		&mut self,
		job: Uuid,
		request: Option<Uuid>,
		harness: aidash_domain::external_agent::Harness,
		end: SignInEnd,
	) -> Result<()> {
		let profile = self.external_agent_profile(harness)?;
		let wakes = external_agent_profiles::sign_in_ended(
			self.store,
			self.access.tx.as_mut(),
			&profile,
			job,
			request,
			end,
		)
		.await?;
		self.external_agent_wakes.extend(wakes);
		Ok(())
	}
	async fn external_agent_join_sign_in(
		&mut self,
		operation: Uuid,
		harness: aidash_domain::external_agent::Harness,
		observed_generation: u64,
	) -> Result<()> {
		let profile = self.external_agent_profile(harness)?;
		let run = self.run.as_ref().expect("reconciliation scope loaded").id;
		external_agent_profiles::open_or_join_sign_in(
			self.access.tx.as_mut(),
			&profile,
			observed_generation,
			external_agent_profiles::WaitSubscriptionTarget::seat(run, operation),
		)
		.await?;
		Ok(())
	}
	async fn external_agent_await_sign_in(
		&mut self,
		operation: Uuid,
		job: Uuid,
		harness: aidash_domain::external_agent::Harness,
		observed_generation: u64,
	) -> Result<SignInWait> {
		let profile = self.external_agent_profile(harness)?;
		let run = self.run.as_ref().expect("reconciliation scope loaded").id;
		external_agent_profiles::await_sign_in(
			self.store,
			self.access.tx.as_mut(),
			&profile,
			run,
			operation,
			job,
			observed_generation,
		)
		.await
		.map_err(Into::into)
	}
	async fn external_agent_leave_sign_in(&mut self, operation: Uuid) -> Result<()> {
		let tenant = self.access.identity.tenant.clone();
		external_agent_profiles::end_operation_wait(self.access.tx.as_mut(), &tenant, operation)
			.await
			.map_err(Into::into)
	}
	async fn external_agent_credential_generation(
		&mut self,
		harness: aidash_domain::external_agent::Harness,
	) -> Result<u64> {
		external_agent_profiles::credential_generation_for(self.access, harness)
			.await
			.map_err(Into::into)
	}
	async fn external_agent_sign_in_declined(&mut self, request: Uuid) -> Result<bool> {
		let tx = self.access.tx.as_mut();
		use crate::apps::execution::models::HumanRequest as HumanRequestRecord;
		Ok(HumanRequestRecord::read_in(tx, request, false)
			.await?
			.is_some_and(|row| {
				row.response
					.as_ref()
					.is_some_and(|value| value == &json!({"done": false}))
			}))
	}
	fn external_agent_claude_auth_mode(&self) -> aidash_domain::external_agent::ClaudeAuthMode {
		aidash_domain::external_agent::ClaudeAuthMode::for_offering(self.store.offering)
	}
	async fn external_agent_claude_gateway_target(
		&mut self,
		pinned: Option<aidash_domain::external_agent::SecretOwnerScope>,
	) -> Result<
		Option<aidash_application::ports::capabilities::reconciliation::ExternalAgentGatewayTarget>,
	> {
		use aidash_domain::external_agent::TOOL;
		let tenant = self.access.identity.tenant.clone();
		let subject = self.access.identity.subject.clone();
		let unavailable = || {
			aidash_application::Error::Invalid(aidash_domain::tenant_secrets::UNAVAILABLE.into())
		};
		let owner = match pinned {
			Some(owner) => owner,
			None => {
				external_agent_profiles::effective_api_key(
					self.access.tx.as_mut(),
					&tenant,
					&subject,
				)
				.await?
				.ok_or_else(unavailable)?
				.owner
			}
		};
		let timeout_seconds = self
			.timeout_ceiling(TOOL)
			.unwrap_or(self.store.capabilities.0.maximum_seconds)
			.clamp(1, 3600);
		Ok(Some(
			aidash_application::ports::capabilities::reconciliation::ExternalAgentGatewayTarget {
				tenant,
				subject,
				owner,
				timeout_seconds,
			},
		))
	}
	async fn external_agent_claude_gateway_token(
		&mut self,
		operation: Uuid,
		target: &aidash_application::ports::capabilities::reconciliation::ExternalAgentGatewayTarget,
	) -> Result<Option<aidash_application::external_agent::ExternalAgentGateway>> {
		use aidash_domain::external_agent::GATEWAY_HEADER;
		let origin = crate::apps::execution::repositories::egress::external_agent_gateway_origin(
			self.store,
			&target.tenant,
		)?;
		let exp = chrono::Utc::now().timestamp()
			+ i64::try_from(target.timeout_seconds).unwrap_or(3600)
			+ 120;
		let token = crate::apps::execution::repositories::egress::mint_gateway_token(
			&mut self.access.tx,
			operation,
			self.run
				.as_ref()
				.ok_or(aidash_application::Error::Internal(
					"the Claude gateway has no Run".into(),
				))?
				.id,
			&target.tenant,
			&target.subject,
			target.owner,
			exp,
		)
		.await?;
		Ok(Some(
			aidash_application::external_agent::ExternalAgentGateway {
				base_url: format!("{origin}/v3/external-agent-gateway/{operation}"),
				headers: [(GATEWAY_HEADER.to_owned(), token)].into(),
			},
		))
	}
	async fn event(&mut self, data: Value) -> Result<()> {
		self.store
			.event(
				&mut self.access.tx,
				self.store
					.event_thread(self.run.as_ref(), self.area.as_ref().unwrap().thread_id),
				"capability.operation_changed",
				data,
			)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
}
