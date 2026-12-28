use super::*;
use crate::ports::generation::{
	dispatch::DispatchVisibility,
	protocol::{GenerationProtocolLease, GenerationProtocolReservation, OperationEvidence},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	RunControl, Task, TaskStatus,
	context::Context,
	federation::execution::{Definition, Inspection},
	generation::{dispatch::Record, remote::Ancestor},
	registry::{EntityRef, Entry},
	run_state::{RecoveryState, RunState, StateVersion, ThinkingState},
	semantic::remote::{Boundary, Provider},
};

/// The semantic operation a reuse step cites in these tests.
const CITED: Uuid = Uuid::from_u128(107);
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rstest::{fixture, rstest};
use serde_json::Value;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
struct World(Arc<Mutex<State>>);
struct State {
	description: Description,
	run: Run,
	input: Input,
	record: Option<Record>,
	binding: Option<Uuid>,
	ready: bool,
	peer_verified: bool,
	worker_available: bool,
	bad_receipts: bool,
	/// This node's journal record of `CITED`, if any.
	cited: Option<CitedOperation>,
	/// `revoked` or `changed` when the grant's consumed sources are not current.
	sources: Option<&'static str>,
	corpus: String,
	failure: Option<&'static str>,
	pause: Option<&'static str>,
	events: Vec<String>,
	active: usize,
	commits: usize,
	rollbacks: usize,
	denials: usize,
	charges: usize,
}
fn entry(id: &str, kind: &str, config: Value) -> Entry {
	serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":kind,
        "name":{"en":id},"description":{},"config":config}))
	.unwrap()
}

fn reference(id: &str) -> EntityRef {
	EntityRef {
		id: id.into(),
		version: "1.0.0".into(),
	}
}
fn digest() -> String {
	format!("sha256:{}", "a".repeat(64))
}
fn owner(node: &str, id: u128) -> Ancestor {
	Ancestor {
		node_id: node.into(),
		tenant: "tenant".into(),
		request_id: Uuid::from_u128(id),
		policy_id: "policy".into(),
		policy_revision: 4,
		depth: 1,
		expires_at: DateTime::from_timestamp(2000, 0).unwrap(),
	}
}
#[fixture]
fn world() -> World {
	let now = DateTime::<Utc>::from_timestamp(1000, 0).unwrap();
	let run = Run {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: Uuid::from_u128(101),
		task_id: Uuid::from_u128(102),
		thread_id: Uuid::from_u128(103),
		home_node: "aidash://home".into(),
		agent_id: "agent".into(),
		agent_version: "1.0.0".into(),
		state_version: StateVersion::default(),
		state: RunState::Thinking(ThinkingState::default()),
		recovery: RecoveryState::default(),
		control: RunControl::Active,
		context: Context::default(),
		step: 7,
		revision: 1,
		observed_input_seq: 0,
		ledger_worker_ready: true,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: None,
		updated_at: now,
	};
	let model = entry(
		"model",
		"model",
		json!({"provider":"openai_compatible","model_id":"fixture",
        "endpoint":"https://provider.example/v1","context_window":4096,
        "provider_max_output_tokens":1024,"modalities":["text"],"cost":{}}),
	);
	let provider = |node: &str, definition: &Entry| Provider {
		node_id: node.into(),
		entry: reference(&definition.id),
		digest: digest(),
		configuration_digest: aidash_domain::registry::rules::digest(&definition.config),
	};
	let embedding = Provider {
		node_id: run.home_node.clone(),
		entry: reference("embedding"),
		digest: digest(),
		configuration_digest: digest(),
	};
	let description = Description {
		node_handoff: None,
		authorization_details: Vec::new(),
		grant_id: Uuid::from_u128(104),
		source_node: run.home_node.clone(),
		target_node: "aidash://executor".into(),
		source_tenant: "tenant".into(),
		source_subject: "creator".into(),
		task: Task {
			id: run.task_id,
			thread_id: run.thread_id,
			title: "Task".into(),
			description: "Work".into(),
			status: TaskStatus::Running,
			goal: None,
			outcome: None,
			outcome_reason: None,
			requirements: json!({}),
			owner: None,
			created_by: "creator".into(),
			dependencies: vec![],
			parent_id: None,
			task_model: None,
			started_by_duty: None,
			revision: 1,
			created_at: now,
		},
		inspection: Inspection {
			task_model: None,
			binding_snapshot: crate::test_support::snapshot("aidash://receiver", "agent"),
			generation: None,
			lineage: vec![],
			node_id: "aidash://executor".into(),
			authority_digest: digest(),
			agent: entry(
				"agent",
				"agent",
				json!({"bindings":[],"remove_default":[],"model":reference("model"),"exposure":{"version":"deferred@1"},"instructions":"Work"}),
			),
			definitions: [model.clone()]
				.into_iter()
				.map(|metadata| Definition {
					entry: reference(&metadata.id),
					kind: metadata.kind.clone(),
					digest: digest(),
					metadata,
				})
				.collect(),
			semantic_memory: 1,
		},
		expires_at: DateTime::from_timestamp(2000, 0).unwrap(),
		semantic: Binding::RequiredHome {
			native: None,
			home_lineage: vec![owner("aidash://home", 11)],
			execution_lineage: vec![owner("aidash://executor", 22)],
			version: 1,
			index_revision: 3,
			index_digest: digest(),
			embedding: Box::new(embedding),
		},
	};
	let input = Input {
		usage: Usage {
			operation_id: Uuid::from_u128(105),
			attempt_id: Uuid::from_u128(105),
			dispatcher_node: "aidash://executor".into(),
			grant_id: description.grant_id,
			admission_id: run.id,
			purpose: Purpose::Inference,
			provider: provider("aidash://executor", &model),
			input_digest: digest(),
		},
		boundary: json!({"step":run.step}),
	};
	let record = Record {
		usage: json!(input.usage),
		digest: input.usage.digest().unwrap(),
		peer_node: run.home_node.clone(),
		boundary: input.boundary.clone(),
		state: aidash_domain::generation::lifecycle::DispatchState::Preparing,
		finalization: None,
		peer_finalized: false,
	};
	World(Arc::new(Mutex::new(State {
		description,
		run,
		binding: Some(input.usage.admission_id),
		input,
		record: Some(record),
		ready: true,
		peer_verified: true,
		worker_available: true,
		bad_receipts: false,
		cited: Some(CitedOperation {
			admission_id: Uuid::from_u128(101),
			grant_id: Uuid::from_u128(104),
			ready: true,
			step: 5,
			corpus_digest: Some("corpus-1".into()),
		}),
		sources: None,
		corpus: "corpus-1".into(),
		failure: None,
		pause: None,
		events: vec![],
		active: 0,
		commits: 0,
		rollbacks: 0,
		denials: 0,
		charges: 0,
	})))
}
impl State {
	/// What this node's journal says about `operation`.
	fn evidence(&self, operation: &Operation) -> OperationEvidence {
		OperationEvidence {
			record: aidash_domain::semantic::remote::journal::Record {
				id: operation.id,
				home_node: operation.home_node.clone(),
				grant_id: operation.grant_id,
				admission_id: operation.admission_id,
				digest: operation.digest().unwrap(),
				binding: json!({"operation":operation,"semantic":self.description.semantic}),
				state: aidash_domain::semantic::remote::journal::OperationState::Active,
				cycle: 1,
				failures: 0,
				attempt_id: None,
				fence: 1,
				lease_until: None,
				next_attempt: None,
				error: None,
				receipt: None,
			},
			step: self.run.step,
			inputs: vec![],
		}
	}
}
impl World {
	fn input(&self) -> Input {
		self.0.lock().unwrap().input.clone()
	}
	fn events(&self) -> Vec<String> {
		self.0.lock().unwrap().events.clone()
	}
	async fn point(&self, name: &'static str) -> Result<()> {
		let (fail, pause) = {
			let mut state = self.0.lock().unwrap();
			state.events.push(name.into());
			(state.failure == Some(name), state.pause == Some(name))
		};
		if fail {
			return Err(Error::Internal(format!("{name} failed")));
		}
		if pause {
			std::future::pending::<()>().await;
		}
		Ok(())
	}
	fn lease(&self) -> Box<Lease> {
		let description = {
			let mut state = self.0.lock().unwrap();
			state.active += 1;
			state.description.clone()
		};
		Box::new(Lease {
			world: self.clone(),
			description,
			reserved: false,
			finished: false,
		})
	}
	fn embedding_input(&self) -> Input {
		let state = self.0.lock().unwrap();
		let Binding::RequiredHome { embedding, .. } = &state.description.semantic else {
			panic!("fixture binding")
		};
		let operation = Operation {
			id: Uuid::from_u128(106),
			home_node: state.run.home_node.clone(),
			grant_id: state.description.grant_id,
			admission_id: state.run.id,
			boundary: Boundary {
				step: state.run.step,
				input_sequence: 0,
				task_revision: 1,
				inputs_digest: digest(),
			},
			inputs: vec![],
			query: "日本".into(),
			max_tokens: 128,
			metadata: json!({}),
		};
		let mut input = state.input.clone();
		input.usage.purpose = Purpose::Embedding;
		input.usage.operation_id = operation.id;
		input.usage.provider = (**embedding).clone();
		input.usage.dispatcher_node = state.run.home_node.clone();
		input.usage.input_digest = operation.digest().unwrap();
		input.boundary = json!(operation);
		input
	}
}
struct Lease {
	world: World,
	description: Description,
	reserved: bool,
	finished: bool,
}
impl Lease {
	async fn finish<T>(&mut self, result: Result<T>) -> Result<T> {
		self.world.point("lease.finish").await?;
		let mut state = self.world.0.lock().unwrap();
		self.finished = true;
		if result.is_ok() {
			state.commits += 1;
			state.charges += usize::from(self.reserved);
		} else {
			state.rollbacks += 1;
			state.denials += usize::from(matches!(result, Err(Error::ForbiddenBecause(_))));
		}
		result
	}
}
impl Drop for Lease {
	fn drop(&mut self) {
		let mut state = self.world.0.lock().unwrap();
		state.active -= 1;
		if !self.finished {
			state.rollbacks += 1;
		}
	}
}
#[async_trait]
impl GenerationProtocolLease for Lease {
	fn description(&self) -> &Description {
		&self.description
	}
	async fn binding_admission(&mut self, _: Uuid) -> Result<Option<Uuid>> {
		self.world.point("binding").await?;
		Ok(self.world.0.lock().unwrap().binding)
	}
	async fn semantic_sources_current(&mut self, grant: Uuid) -> Result<()> {
		assert_eq!(grant, self.description.grant_id);
		self.world.point("semantic.sources").await?;
		match self.world.0.lock().unwrap().sources {
			Some("revoked") => Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged)),
			Some("changed") => Err(Error::RemoteSemantic(Failure::Invalidated)),
			_ => Ok(()),
		}
	}
	async fn semantic_operation(&mut self, id: Uuid) -> Result<Option<CitedOperation>> {
		self.world.point("semantic.operation").await?;
		let state = self.world.0.lock().unwrap();
		Ok(state.cited.clone().filter(|_| id == CITED))
	}
	async fn corpus_digest(&mut self) -> Result<String> {
		self.world.point("corpus").await?;
		Ok(self.world.0.lock().unwrap().corpus.clone())
	}
	async fn finish_verification(mut self: Box<Self>, result: Result<bool>) -> Result<bool> {
		self.finish(result).await
	}
}
#[async_trait]
impl GenerationProtocolReservation for Lease {
	async fn reserve(&mut self, usage: &Usage) -> Result<Vec<Reserved>> {
		self.world.point("local.reserve").await?;
		self.reserved = true;
		Ok(vec![Reserved {
			owner: owner("aidash://executor", 22),
			attempt_id: usage.attempt_id,
			digest: usage.digest()?,
		}])
	}
	async fn finish_reservations(
		mut self: Box<Self>,
		result: Result<Vec<Reserved>>,
	) -> Result<Vec<Reserved>> {
		self.finish(result).await
	}
}
#[async_trait]
impl GenerationProtocolAuthority for World {
	fn node_id(&self) -> &str {
		"aidash://executor"
	}
	async fn leaf<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
		_: &str,
		_: Uuid,
		_: Uuid,
	) -> Result<Box<dyn GenerationProtocolLease + 'o>> {
		self.point("leaf").await?;
		Ok(self.lease())
	}
	async fn grant<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
		_: &str,
		_: Uuid,
	) -> Result<Box<dyn GenerationProtocolLease + 'o>> {
		self.point("grant").await?;
		Ok(self.lease())
	}
	async fn worker<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
		run: &Run,
	) -> Result<Option<Box<dyn GenerationProtocolReservation + 'o>>> {
		assert_eq!(run.id, self.0.lock().unwrap().run.id);
		self.point("worker").await?;
		let available = self.0.lock().unwrap().worker_available;
		Ok(available.then(|| self.lease() as Box<dyn GenerationProtocolReservation + 'o>))
	}
	async fn operation_evidence(
		&self,
		_outside: &mut crate::OutsideTx,
		operation: &Operation,
	) -> Result<OperationEvidence> {
		assert_eq!(operation.query, "日本");
		self.point("semantic.evidence").await?;
		let state = self.0.lock().unwrap();
		assert_eq!(state.active, 0);
		Ok(state.evidence(operation))
	}
	async fn verify_peer(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		input: &Input,
	) -> Result<bool> {
		assert!(matches!(
			input.usage.purpose,
			Purpose::Inference | Purpose::Summary
		));
		assert_eq!(self.0.lock().unwrap().active, 0);
		self.point("peer.verify").await?;
		Ok(self.0.lock().unwrap().peer_verified)
	}
	async fn reserve_peer(
		&self,
		_outside: &mut crate::OutsideTx,
		home: &str,
		input: &Input,
	) -> Result<Vec<Reserved>> {
		assert_eq!(home, "aidash://home");
		assert_eq!(self.0.lock().unwrap().active, 0);
		self.point("peer.reserve").await?;
		let bad = self.0.lock().unwrap().bad_receipts;
		Ok(vec![Reserved {
			owner: owner(home, 11),
			attempt_id: input.usage.attempt_id,
			digest: if bad {
				"wrong".into()
			} else {
				input.usage.digest()?
			},
		}])
	}
}
#[async_trait]
impl GenerationProtocolRepository for World {
	async fn description(
		&self,
		_outside: &mut crate::OutsideTx,
		run: Uuid,
		home: &str,
	) -> Result<Description> {
		self.point("description").await?;
		let state = self.0.lock().unwrap();
		assert_eq!(run, state.run.id);
		assert_eq!(home, state.run.home_node);
		Ok(state.description.clone())
	}
	async fn run(&self, _outside: &mut crate::OutsideTx, admission: Uuid) -> Result<Run> {
		self.point("run").await?;
		let state = self.0.lock().unwrap();
		assert_eq!(admission, state.run.id);
		Ok(state.run.clone())
	}
	async fn semantic_ready(
		&self,
		_outside: &mut crate::OutsideTx,
		admission: Uuid,
		grant: Uuid,
		step: i32,
	) -> Result<bool> {
		self.point("semantic.ready").await?;
		let state = self.0.lock().unwrap();
		assert_eq!(
			(admission, grant, step),
			(state.run.id, state.description.grant_id, state.run.step)
		);
		Ok(state.ready)
	}
}
struct Visibility(World);
#[async_trait]
impl DispatchVisibility for Visibility {
	async fn terminal_record(
		&mut self,
		_outside: &mut crate::OutsideTx,
		_: Uuid,
	) -> Result<Option<Record>> {
		Ok(self.0.0.lock().unwrap().record.clone())
	}
	async fn abort_stale_preparations(&mut self, _outside: &mut crate::OutsideTx) -> Result<()> {
		panic!("admission does not reconcile")
	}
	async fn pending(&mut self, _outside: &mut crate::OutsideTx) -> Result<Vec<Uuid>> {
		panic!("admission does not reconcile")
	}
}
#[async_trait]
impl GenerationDispatchRepository for World {
	fn node_id(&self) -> &str {
		"aidash://executor"
	}
	async fn prepare(&self, input: &Input, peer: &str, digest: &str) -> Result<()> {
		self.point("prepare.begin").await?;
		self.point("prepare.insert").await?;
		let record = Record {
			usage: json!(input.usage),
			digest: digest.into(),
			peer_node: peer.into(),
			boundary: input.boundary.clone(),
			state: aidash_domain::generation::lifecycle::DispatchState::Preparing,
			finalization: None,
			peer_finalized: false,
		};
		crate::generation::dispatch::verify_prepared(&record, input, peer, digest)?;
		self.point("prepare.commit").await?;
		self.0.lock().unwrap().record = Some(record);
		Ok(())
	}
	async fn record(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<Option<Record>> {
		self.point("dispatch.record").await?;
		Ok(self.0.lock().unwrap().record.clone())
	}
	async fn admit(
		&self,
		_outside: &mut crate::OutsideTx,
		input: &Input,
		receipts: &[Reserved],
	) -> Result<u64> {
		self.point("dispatch.admit").await?;
		assert_eq!(self.0.lock().unwrap().active, 0);
		assert_eq!(receipts.len(), 2);
		assert_eq!(receipts[0].owner.node_id, "aidash://home");
		assert_eq!(receipts[1].owner.node_id, "aidash://executor");
		assert!(
			receipts
				.iter()
				.all(|r| r.digest == input.usage.digest().unwrap())
		);
		self.0.lock().unwrap().record.as_mut().unwrap().state =
			aidash_domain::generation::lifecycle::DispatchState::Dispatched;
		Ok(1)
	}
	async fn finalize(
		&self,
		_outside: &mut crate::OutsideTx,
		_: Uuid,
		from: aidash_domain::generation::lifecycle::DispatchState,
		state: aidash_domain::generation::lifecycle::DispatchState,
		result: &Value,
	) -> Result<u64> {
		self.point("dispatch.finalize").await?;
		let mut data = self.0.lock().unwrap();
		let record = data.record.as_mut().unwrap();
		if record.state != from {
			return Ok(0);
		}
		record.state = state;
		record.finalization = Some(result.clone());
		Ok(1)
	}
	async fn begin_visibility(
		&self,
		_outside: &mut crate::OutsideTx,
	) -> Result<Box<dyn DispatchVisibility>> {
		self.point("visibility").await?;
		Ok(Box::new(Visibility(self.clone())))
	}
	async fn mark_peer_finalized(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<()> {
		self.point("peer.finalized").await?;
		self.0
			.lock()
			.unwrap()
			.record
			.as_mut()
			.unwrap()
			.peer_finalized = true;
		Ok(())
	}
}
#[async_trait]
impl GenerationDispatchSettlement for World {
	async fn local(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Usage,
		result: &Finalization,
	) -> Result<()> {
		assert_eq!(result, &Finalization::Aborted {});
		self.point("local.abort").await
	}
	async fn peer(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		input: &FinalizeInput,
	) -> Result<bool> {
		assert_eq!(input.result, Finalization::Aborted {});
		self.point("peer.abort").await?;
		Ok(true)
	}
}

#[rstest]
#[case("node")]
#[case("entry")]
#[case("definition_digest")]
#[case("configuration_digest")]
fn each_inference_binding_change_is_forbidden(world: World, #[case] changed: &str) {
	let state = world.0.lock().unwrap();
	let mut usage = state.input.usage.clone();
	match changed {
		"node" => usage.provider.node_id = "aidash://other".into(),
		"entry" => usage.provider.entry.version = "2.0.0".into(),
		"definition_digest" => usage.provider.digest = "wrong".into(),
		"configuration_digest" => usage.provider.configuration_digest = "wrong".into(),
		_ => panic!("case"),
	}
	assert!(matches!(
		exact_provider(&state.description, &usage),
		Err(Error::ForbiddenBecause(_))
	));
}
#[rstest]
#[case(Purpose::Embedding)]
fn semantic_provider_must_match_every_pin_and_dispatcher(world: World, #[case] purpose: Purpose) {
	let state = world.0.lock().unwrap();
	let Binding::RequiredHome { embedding, .. } = &state.description.semantic else {
		panic!("binding")
	};
	let mut usage = state.input.usage.clone();
	usage.purpose = purpose;
	usage.provider = (**embedding).clone();
	usage.dispatcher_node = usage.provider.node_id.clone();

	exact_provider(&state.description, &usage).unwrap();
	usage.provider.digest = "wrong".into();
	assert!(matches!(
		exact_provider(&state.description, &usage),
		Err(Error::ForbiddenBecause(_))
	));
	usage.provider = (**embedding).clone();
	usage.dispatcher_node = "aidash://other".into();
	assert!(matches!(
		exact_provider(&state.description, &usage),
		Err(Error::ForbiddenBecause(_))
	));
}
#[rstest]
#[tokio::test]
async fn inference_reservation_verifies_the_peer_before_any_local_charge(world: World) {
	let input = world.input();
	let receipts = crate::OutsideTx::test_root(async |outside| {
		reserve(outside, &world, "aidash://executor", input).await
	})
	.await
	.unwrap();
	assert_eq!(receipts.len(), 1);
	assert_eq!(
		world.events(),
		[
			"grant",
			"binding",
			"lease.finish",
			"peer.verify",
			"grant",
			"binding",
			"local.reserve",
			"lease.finish"
		]
	);
	let state = world.0.lock().unwrap();
	assert_eq!((state.active, state.charges, state.commits), (0, 1, 2));
}
#[rstest]
#[tokio::test]
async fn summary_reservation_follows_the_inference_authority_path(world: World) {
	let mut input = world.input();
	input.usage.purpose = Purpose::Summary;
	let receipts = crate::OutsideTx::test_root(async |outside| {
		reserve(outside, &world, "aidash://executor", input).await
	})
	.await
	.unwrap();
	assert_eq!(receipts.len(), 1);
	assert_eq!(
		world.events(),
		[
			"grant",
			"binding",
			"lease.finish",
			"peer.verify",
			"grant",
			"binding",
			"local.reserve",
			"lease.finish"
		]
	);
	assert_eq!(world.0.lock().unwrap().charges, 1);
}
#[rstest]
#[tokio::test]
async fn embedding_reservation_verifies_the_exact_utf8_body_without_a_callback(world: World) {
	let input = world.embedding_input();
	crate::OutsideTx::test_root(async |outside| {
		reserve(outside, &world, "aidash://home", input).await
	})
	.await
	.unwrap();
	assert_eq!(
		world.events(),
		["semantic.evidence", "leaf", "local.reserve", "lease.finish"]
	);
}
#[rstest]
#[case("id")]
#[case("grant")]
#[case("admission")]
#[case("home")]
#[case("digest")]
#[tokio::test]
async fn embedding_body_mismatch_rolls_back_before_local_charge(world: World, #[case] field: &str) {
	let mut input = world.embedding_input();
	match field {
		"id" => input.boundary["id"] = json!(Uuid::from_u128(999)),
		"grant" => input.boundary["grant_id"] = json!(Uuid::from_u128(999)),
		"admission" => input.boundary["admission_id"] = json!(Uuid::from_u128(999)),
		"home" => input.boundary["home_node"] = json!("aidash://other"),
		"digest" => input.usage.input_digest = format!("sha256:{}", "b".repeat(64)),
		_ => panic!("case"),
	}
	if field != "digest" {
		input.usage.input_digest = aidash_domain::registry::rules::digest(&input.boundary);
	}
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| reserve(
			outside,
			&world,
			"aidash://home",
			input
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(world.events(), ["leaf", "lease.finish"]);
	let state = world.0.lock().unwrap();
	assert_eq!((state.charges, state.rollbacks, state.denials), (0, 1, 1));
}
#[rstest]
#[tokio::test]
async fn an_embedding_for_a_step_the_run_left_never_charges(world: World) {
	let input = world.embedding_input();
	world.0.lock().unwrap().run.step += 1;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| reserve(
			outside,
			&world,
			"aidash://home",
			input
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	let state = world.0.lock().unwrap();
	assert_eq!((state.active, state.charges, state.denials), (0, 0, 1));
}
#[rstest]
#[case("binding")]
#[case("peer")]
#[tokio::test]
async fn rejected_binding_or_peer_never_charges(world: World, #[case] rejected: &str) {
	{
		let mut state = world.0.lock().unwrap();
		if rejected == "binding" {
			state.binding = None;
		} else {
			state.peer_verified = false;
		}
	}
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| reserve(
			outside,
			&world,
			"aidash://executor",
			world.input()
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	let state = world.0.lock().unwrap();
	assert_eq!((state.active, state.charges, state.denials), (0, 0, 1));
}
#[rstest]
#[tokio::test]
async fn a_boundary_that_is_not_a_step_boundary_is_refused(world: World) {
	let mut input = world.input();
	input.boundary = json!("not a step boundary");
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| reserve(
			outside,
			&world,
			"aidash://executor",
			input
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
	assert_eq!(world.0.lock().unwrap().charges, 0);
}
#[rstest]
#[tokio::test]
async fn verification_of_a_boundary_that_is_not_a_step_boundary_is_refused(world: World) {
	let boundary = json!("not a step boundary");
	world.0.lock().unwrap().record.as_mut().unwrap().boundary = boundary.clone();
	let mut input = world.input();
	input.boundary = boundary;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| verify(
			outside,
			&world,
			&world,
			&world,
			"aidash://home",
			input
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
}
#[rstest]
#[case("grant")]
#[case("binding")]
#[case("peer.verify")]
#[case("local.reserve")]
#[case("lease.finish")]
#[tokio::test]
async fn reservation_failures_preserve_adapter_errors_and_no_charge(
	world: World,
	#[case] failed: &'static str,
) {
	world.0.lock().unwrap().failure = Some(failed);
	assert!(
		matches!(crate::OutsideTx::test_root(async |outside|reserve(outside,&world, "aidash://executor", world.input()).await).await,
        Err(Error::Internal(message)) if message == format!("{failed} failed"))
	);
	let state = world.0.lock().unwrap();
	assert_eq!((state.active, state.charges), (0, 0));
}
#[rstest]
#[tokio::test]
async fn wrong_authenticated_dispatcher_is_rejected_before_authority_lookup(world: World) {
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| reserve(
			outside,
			&world,
			"aidash://other",
			world.input()
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(world.events(), Vec::<String>::new());
}
#[rstest]
#[tokio::test]
async fn cancellation_rolls_back_the_owned_lease(world: World) {
	world.0.lock().unwrap().pause = Some("local.reserve");
	assert!(
		tokio::time::timeout(
			std::time::Duration::from_millis(10),
			crate::OutsideTx::test_root(async |outside| reserve(
				outside,
				&world,
				"aidash://executor",
				world.input()
			)
			.await)
		)
		.await
		.is_err()
	);
	let state = world.0.lock().unwrap();
	assert_eq!((state.active, state.charges, state.rollbacks), (0, 0, 1));
}
#[rstest]
#[tokio::test]
async fn verification_decides_about_the_exact_step_and_readiness_under_the_leaf_authority(
	world: World,
) {
	assert!(
		crate::OutsideTx::test_root(async |outside| verify(
			outside,
			&world,
			&world,
			&world,
			"aidash://home",
			world.input()
		)
		.await)
		.await
		.unwrap()
	);
	assert_eq!(
		world.events(),
		[
			"dispatch.record",
			"run",
			"semantic.ready",
			"leaf",
			"lease.finish"
		]
	);
	assert_eq!(world.0.lock().unwrap().active, 0);
}
#[rstest]
#[case("peer")]
#[case("state")]
#[case("step")]
#[case("digest")]
#[tokio::test]
async fn changed_dispatch_binding_never_passes_verification(world: World, #[case] changed: &str) {
	{
		let mut state = world.0.lock().unwrap();
		match changed {
			"peer" => state.record.as_mut().unwrap().peer_node = "aidash://other".into(),
			"state" => {
				state.record.as_mut().unwrap().state =
					aidash_domain::generation::lifecycle::DispatchState::Dispatched
			}
			"step" => state.run.step += 1,
			"digest" => state.record.as_mut().unwrap().digest = "wrong".into(),
			_ => panic!("case"),
		}
	}
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| verify(
			outside,
			&world,
			&world,
			&world,
			"aidash://home",
			world.input()
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	let state = world.0.lock().unwrap();
	assert_eq!((state.active, state.denials, state.charges), (0, 1, 0));
}
#[rstest]
#[tokio::test]
async fn missing_semantic_readiness_preserves_pending_and_rolls_back(world: World) {
	world.0.lock().unwrap().ready = false;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| verify(
			outside,
			&world,
			&world,
			&world,
			"aidash://home",
			world.input()
		)
		.await)
		.await,
		Err(Error::RemoteSemantic(Failure::Pending))
	));
	let state = world.0.lock().unwrap();
	assert_eq!((state.active, state.denials, state.rollbacks), (0, 0, 1));
}
#[rstest]
#[tokio::test]
async fn disabled_semantics_need_no_ready_retrieval(world: World) {
	{
		let mut state = world.0.lock().unwrap();
		state.description.semantic = Binding::Disabled {};
		state.ready = false;
	}
	assert!(
		crate::OutsideTx::test_root(async |outside| verify(
			outside,
			&world,
			&world,
			&world,
			"aidash://home",
			world.input()
		)
		.await)
		.await
		.unwrap()
	);
	assert_eq!(
		world.events(),
		[
			"dispatch.record",
			"run",
			"semantic.ready",
			"leaf",
			"lease.finish"
		]
	);
}
async fn admit_fixture(world: &World) -> Result<Input> {
	let run = world.0.lock().unwrap().run.clone();
	let input = world.input();
	crate::OutsideTx::test_root(async |outside| {
		admit(
			outside,
			world,
			world,
			world,
			world,
			Admission {
				run: &run,
				attempt: input.usage.attempt_id,
				purpose: input.usage.purpose,
				input_digest: input.usage.input_digest,
			},
		)
		.await
	})
	.await
}
#[rstest]
#[tokio::test]
async fn admission_reacquires_authority_only_after_exact_home_receipts(world: World) {
	let expected = world.input();
	let input = admit_fixture(&world).await.unwrap();
	assert_eq!(json!(input), json!(expected));
	assert_eq!(
		world.events(),
		[
			"description",
			"semantic.ready",
			"prepare.begin",
			"prepare.insert",
			"prepare.commit",
			"peer.reserve",
			"worker",
			"local.reserve",
			"lease.finish",
			"dispatch.admit"
		]
	);
	let state = world.0.lock().unwrap();
	assert_eq!((state.active, state.charges), (0, 1));
	assert_eq!(state.record.as_ref().unwrap().state.as_str(), "DISPATCHED");
}
#[rstest]
#[case("receipts")]
#[case("worker")]
#[tokio::test]
async fn unproven_home_or_lost_worker_authority_durably_aborts_before_charge(
	world: World,
	#[case] rejected: &str,
) {
	{
		let mut state = world.0.lock().unwrap();
		if rejected == "receipts" {
			state.bad_receipts = true;
		} else {
			state.worker_available = false;
		}
	}
	let result = admit_fixture(&world).await;
	assert!(matches!(
		result,
		Err(Error::ForbiddenBecause(_)) | Err(Error::RemoteSemantic(Failure::ProviderContract))
	));
	let state = world.0.lock().unwrap();
	assert_eq!((state.active, state.charges), (0, 0));
	let record = state.record.as_ref().unwrap();
	assert_eq!(record.state.as_str(), "ABORTED");
	assert!(record.peer_finalized);
	assert_eq!(record.finalization, Some(json!({"state":"aborted"})));
	if rejected == "receipts" {
		assert!(!state.events.iter().any(|event| event == "worker"));
	}
}
#[rstest]
#[case("peer.reserve")]
#[case("worker")]
#[case("local.reserve")]
#[case("lease.finish")]
#[case("dispatch.admit")]
#[tokio::test]
async fn admission_errors_preserve_the_failure_after_durable_abort(
	world: World,
	#[case] failed: &'static str,
) {
	world.0.lock().unwrap().failure = Some(failed);
	assert!(
		matches!(admit_fixture(&world).await, Err(Error::Internal(message)) if message == format!("{failed} failed"))
	);
	let state = world.0.lock().unwrap();
	assert_eq!(state.active, 0);
	assert_eq!(state.record.as_ref().unwrap().state.as_str(), "ABORTED");
	assert_eq!(
		state.record.as_ref().unwrap().finalization,
		Some(json!({"state":"aborted"}))
	);
}
#[rstest]
#[tokio::test]
async fn cancellation_during_home_rpc_leaves_recoverable_preparation(world: World) {
	world.0.lock().unwrap().pause = Some("peer.reserve");
	assert!(
		tokio::time::timeout(std::time::Duration::from_millis(10), admit_fixture(&world))
			.await
			.is_err()
	);
	let state = world.0.lock().unwrap();
	assert_eq!((state.active, state.charges), (0, 0));
	assert_eq!(state.record.as_ref().unwrap().state.as_str(), "PREPARING");
	assert!(
		!state
			.events
			.iter()
			.any(|event| event == "worker" || event == "dispatch.finalize")
	);
}

/// A reuse step's admission input: the fixture's input citing `CITED`.
fn reuse_input(world: &World) -> Input {
	let mut input = world.input();
	input.boundary = json!({"step":7,"reuses":CITED});
	world.0.lock().unwrap().record.as_mut().unwrap().boundary = input.boundary.clone();
	input
}
#[rstest]
#[tokio::test]
async fn a_reuse_step_cites_the_operation_its_source_observation_reuses(world: World) {
	{
		let mut state = world.0.lock().unwrap();
		state.ready = false;
		state.run.context.source_observation = Some(
			aidash_domain::context::sources::SourceObservation::new(
				"retrieval-key".into(),
				"bindings".into(),
				json!({"memory":null,"semantic_memory":{"operation_id":CITED}}),
			)
			.unwrap(),
		);
	}
	let input = admit_fixture(&world).await.unwrap();
	assert_eq!(input.boundary, json!({"step":7,"reuses":CITED}));
	assert_eq!(
		world.0.lock().unwrap().record.as_ref().unwrap().boundary,
		input.boundary,
		"the cited operation is bound durably before the Home is asked"
	);
}
#[rstest]
#[tokio::test]
async fn a_step_with_its_own_ready_retrieval_cites_nothing(world: World) {
	world.0.lock().unwrap().run.context.source_observation = Some(
		aidash_domain::context::sources::SourceObservation::new(
			"retrieval-key".into(),
			"bindings".into(),
			json!({"memory":null,"semantic_memory":{"operation_id":CITED}}),
		)
		.unwrap(),
	);
	let input = admit_fixture(&world).await.unwrap();
	assert_eq!(input.boundary, json!({"step":7}));
}
#[rstest]
#[tokio::test]
async fn the_home_admits_a_current_citation_before_verifying_the_peer(world: World) {
	let input = reuse_input(&world);
	crate::OutsideTx::test_root(async |outside| {
		reserve(outside, &world, "aidash://executor", input).await
	})
	.await
	.unwrap();
	assert_eq!(
		world.events(),
		[
			"grant",
			"binding",
			"semantic.operation",
			"semantic.sources",
			"corpus",
			"lease.finish",
			"peer.verify",
			"grant",
			"binding",
			"semantic.operation",
			"semantic.sources",
			"corpus",
			"local.reserve",
			"lease.finish"
		]
	);
	assert_eq!(world.0.lock().unwrap().charges, 1);
}
#[rstest]
#[case::unknown_operation(|s: &mut State| s.cited = None)]
#[case::another_run(|s: &mut State| s.cited.as_mut().unwrap().admission_id = Uuid::from_u128(999))]
#[case::another_grant(|s: &mut State| s.cited.as_mut().unwrap().grant_id = Uuid::from_u128(999))]
#[case::not_ready(|s: &mut State| s.cited.as_mut().unwrap().ready = false)]
#[case::future_step(|s: &mut State| s.cited.as_mut().unwrap().step = 8)]
#[case::revoked_grant(|s: &mut State| s.sources = Some("revoked"))]
#[tokio::test]
async fn the_home_refuses_a_foreign_citation_or_revoked_grant(
	world: World,
	#[case] change: fn(&mut State),
) {
	change(&mut world.0.lock().unwrap());
	let input = reuse_input(&world);
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| reserve(
			outside,
			&world,
			"aidash://executor",
			input
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_refused_before_the_peer(&world);
}
#[rstest]
#[case::consumed_source_changed(
	|s: &mut State| { s.sources = Some("changed"); s.corpus = "corpus-2".into(); },
	Failure::Invalidated
)]
#[case::corpus_changed(|s: &mut State| s.corpus = "corpus-2".into(), Failure::Stale)]
#[case::corpus_never_recorded(
	|s: &mut State| s.cited.as_mut().unwrap().corpus_digest = None,
	Failure::Stale
)]
#[tokio::test]
async fn the_home_sends_changed_sources_to_invalidation_and_a_changed_corpus_to_retrieval(
	world: World,
	#[case] change: fn(&mut State),
	#[case] expected: Failure,
) {
	change(&mut world.0.lock().unwrap());
	let input = reuse_input(&world);
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside|
		reserve(outside,&world, "aidash://executor", input).await).await,
		Err(Error::RemoteSemantic(reason)) if reason == expected
	));
	assert_refused_before_the_peer(&world);
}
fn assert_refused_before_the_peer(world: &World) {
	let state = world.0.lock().unwrap();
	assert!(!state.events.iter().any(|event| event == "peer.verify"));
	assert_eq!((state.active, state.charges, state.rollbacks), (0, 0, 1));
}
#[rstest]
#[tokio::test]
async fn the_executing_peer_verifies_its_own_citation_instead_of_the_exact_step(world: World) {
	world.0.lock().unwrap().ready = false;
	let input = reuse_input(&world);
	assert!(
		crate::OutsideTx::test_root(async |outside| verify(
			outside,
			&world,
			&world,
			&world,
			"aidash://home",
			input
		)
		.await)
		.await
		.unwrap()
	);
	assert_eq!(
		world.events(),
		[
			"dispatch.record",
			"run",
			"leaf",
			"semantic.operation",
			"lease.finish"
		]
	);
}
#[rstest]
#[case::unknown_operation(|s: &mut State| s.cited = None)]
#[case::another_run(|s: &mut State| s.cited.as_mut().unwrap().admission_id = Uuid::from_u128(999))]
#[case::another_grant(|s: &mut State| s.cited.as_mut().unwrap().grant_id = Uuid::from_u128(999))]
#[case::not_ready(|s: &mut State| s.cited.as_mut().unwrap().ready = false)]
#[case::future_step(|s: &mut State| s.cited.as_mut().unwrap().step = 8)]
#[tokio::test]
async fn the_executing_peer_refuses_a_foreign_citation(
	world: World,
	#[case] change: fn(&mut State),
) {
	change(&mut world.0.lock().unwrap());
	let input = reuse_input(&world);
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| verify(
			outside,
			&world,
			&world,
			&world,
			"aidash://home",
			input
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	let state = world.0.lock().unwrap();
	assert_eq!((state.active, state.denials), (0, 1));
}
