use super::*;
use crate::{
	database::{test_database::pool_of, test_root},
	registry::tests::{participant, publish, skill_package},
	store::WorkspaceLimits,
	testing::{connect, in_tenant, tenant_of, workspace},
	worker::host,
};
use aidash_application::{
	plugins::{disable, pin, save_and_enable},
	registry::{ConnectionState, INFERENCE, SkillDraft},
};
use aidash_domain::{
	PluginSource, WorkspaceId,
	agent_result::AgentResult,
	external_agent::Harness,
	ids::IdentityId,
	provider::ToolCall,
	task::{
		AgentRef, GoalText, NewTask, TaskLimits,
		specialist::{NewSpecialist, WorkingSet},
	},
};
use aidash_harness::Runtime as _;
use chrono::TimeDelta;
use reinhardt::db::orm::AtomicTransaction;
use std::num::NonZeroU16;
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;

/// A provider that answers every call with this status.
struct Refuses(u16);

#[async_trait]
impl ModelProvider for Refuses {
	async fn infer(
		&self,
		_: &mut OutsideTx,
		_: ModelRequest,
		_: &dyn InferenceProgressSink,
	) -> Result<ModelResponse> {
		Err(Error::ProviderRejected {
			status: self.0,
			reason: "upstream rejected the request".into(),
		})
	}
}

/// Without this a Run goes on asking with a key that nobody knows, and no person hears of it.
#[rstest::rstest]
#[case::the_key(401, 0, ConnectionState::NeedsReconnection)]
#[case::the_model(404, 0, ConnectionState::Active)]
#[case::a_key_that_was_replaced_meanwhile(401, 1, ConnectionState::Active)]
#[tokio::test]
async fn a_key_that_a_provider_refuses_is_not_sent_again(
	#[case] status: u16,
	#[case] seconds_before_the_key: i64,
	#[case] state: ConnectionState,
) {
	let (database, store, ws, _) = workspace().await;
	let mut worker = store.clone();
	worker.pool = pool_of(&database, "aidash_worker", 2).await;
	test_root(async |outside| {
		let connection = ConnectionId::from(Uuid::new_v4());
		connect(
			&store,
			outside,
			ws,
			connection,
			"api.anthropic.com",
			INFERENCE,
		)
		.await;
		let key_given_at = in_tenant(&store, outside, ws, move |tenant, _| {
			Ok(tenant.registry.connection(connection)?.updated_at)
		})
		.await;
		let watch = KeyWatch {
			tenant: tenant_of(&store, outside, ws).await,
			store: worker.clone(),
			connection,
			bound_at: key_given_at - TimeDelta::seconds(seconds_before_the_key),
			provider: Arc::new(Refuses(status)),
		};
		let answer = watch
			.infer(outside, ModelRequest::default(), &NoProgress)
			.await;
		assert!(
			matches!(answer, Err(Error::ProviderRejected { status: told, .. }) if told == status)
		);
		let now = in_tenant(&store, outside, ws, move |tenant, _| {
			Ok(tenant.registry.connection(connection)?.state)
		})
		.await;
		assert_eq!(now, state);
	})
	.await;
	worker.pool.close().await;
}

/// Limits of a distribution: how many Slots it leaves to this Worker, if it can tell.
struct Slots(Option<u64>);

#[async_trait]
impl WorkspaceLimits for Slots {
	async fn admit(
		&self,
		_: &mut AtomicTransaction,
		_: &WorkspaceState,
		_: &WorkspaceState,
		_: DateTime<Utc>,
	) -> Result<()> {
		Ok(())
	}

	fn slots(&self) -> Result<u64> {
		self.0
			.ok_or_else(|| Error::Unavailable("The plan is unknown".into()))
	}
}

/// A Worker with 4 Slots, of which 2 are taken, offers no more than its limits leave it.
#[tokio::test]
async fn a_worker_offers_the_slots_that_its_limits_leave_free() {
	let (_database, store, ..) = workspace().await;
	let free = |limits: Option<Slots>, stops: bool| {
		let mut store = store.clone();
		store.limits = limits.map(|limits| Arc::new(limits) as Arc<dyn WorkspaceLimits>);
		let (_stopping, drain) = watch::channel(stops);
		let worker = Runtime {
			slots: Arc::new(Semaphore::new(2)),
			capacity: NonZeroU16::new(4).unwrap(),
			drain,
			..host(&store).unwrap()
		};
		worker.free_slots()
	};
	for (limits, expected) in [
		(None, 2),
		(Some(Slots(Some(10))), 2),
		(Some(Slots(Some(3))), 1),
		(Some(Slots(Some(1))), 0),
		(Some(Slots(None)), 0),
	] {
		let told = limits.as_ref().map(|limits| limits.0);
		assert_eq!(free(limits, false), expected, "{told:?}");
	}
	assert_eq!(free(None, true), 0, "a Worker that stops takes nothing new");
}

/// What the Run of `auth` starts its next turn with.
async fn bound(store: &Store, outside: &mut OutsideTx, auth: RunAuthority) -> Result<Binding> {
	let run = store
		.read_workspace(outside, auth.workspace_id, move |state, _| {
			Ok(state.task(auth.task_id)?.runs[&auth.run_id].clone())
		})
		.await?;
	host(store)?
		.bind(outside, &run, AttemptId::from(Uuid::new_v4()))
		.await
}

#[tokio::test]
async fn an_agent_is_told_of_what_it_uses_until_that_is_turned_off() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let connection = ConnectionId::from(Uuid::new_v4());
		connect(&store, outside, ws, connection, "tracker.example", "POST").await;
		let (skill, skill_key) = in_tenant(&store, outside, ws, move |state, now| {
			let draft = SkillDraft {
				name: "Tone".into(),
				description: "How to write.".into(),
				instructions: "Write short sentences.".into(),
			};
			let skill = state.write_skill(person, draft, now)?;
			let key = format!("{}@{}", skill.definition.id, skill.definition.version);
			Ok((skill.id, key))
		})
		.await;
		let artifact = publish(&store, outside, ws, person, &skill_package()).await;
		let access = store
			.read_workspace(outside, ws, move |state, _| state.access(person))
			.await
			.unwrap();
		let registrar = in_tenant(&store, outside, ws, move |state, _| state.access(person)).await;
		let source = PluginSource::Artifact {
			artifact_id: artifact.id,
			version: artifact.version,
		};
		let plugin = pin(outside, &store, registrar, source, Some(access))
			.await
			.unwrap();
		save_and_enable(&store, registrar, plugin.id, None)
			.await
			.unwrap();
		let uses = WorkingSet {
			base_image: None,
			skills: [skill_key].into(),
			plugins: [plugin.id.to_string()].into(),
			connections: [connection].into(),
		};
		let auth = participant(&store, outside, ws, person, "writer", uses).await;

		let told = |binding: &Binding| {
			let said = |text: &str| binding.instructions.contains(text);
			let reads_skills = binding
				.tools
				.iter()
				.any(|tool| tool.name == "skill_asset_read");
			[
				said("Write short sentences."),
				said("tracker.example"),
				said("Search docs."),
				reads_skills,
			]
		};
		let binding = bound(&store, outside, auth).await.unwrap();
		assert_eq!(binding.route.model, "Local");
		assert!(binding.instructions.starts_with("Prepare a Plugin package"));
		assert_eq!(told(&binding), [true; 4]);

		in_tenant(&store, outside, ws, move |state, now| {
			state.disable_skill(person, skill)?;
			state.revoke_connection(person, connection, now)
		})
		.await;
		disable(&store, registrar, plugin.id).await.unwrap();
		let binding = bound(&store, outside, auth).await.unwrap();
		assert_eq!(told(&binding), [false; 4]);

		// The Agent keeps the tools that need nothing from the Registry.
		let invocation = Invocation {
			id: Uuid::new_v4(),
			authority: auth,
			call: ToolCall {
				id: "call".into(),
				name: "file_search".into(),
				arguments: serde_json::json!({}),
			},
			investigating: None,
			started_in: Some(auth.generation),
		};
		let answer = host(&store).unwrap().invoke(outside, invocation).await;
		let Ok(ToolOutcome::Returned(AgentResult::Done { data })) = answer else {
			panic!("a search is answered at once");
		};
		assert_eq!(data["files"], serde_json::json!([]));
	})
	.await;
}

/// The Run of an Agent that works in a harness of its vendor.
async fn external_agent(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	person: IdentityId,
) -> RunAuthority {
	use aidash_application::ports::WorkspaceRepository;
	let connection = ConnectionId::from(Uuid::new_v4());
	connect(
		store,
		outside,
		ws,
		connection,
		"api.anthropic.com",
		INFERENCE,
	)
	.await;
	let agent = in_tenant(store, outside, ws, move |state, now| {
		let agent = NewSpecialist {
			agent: AgentRef {
				agent_id: "visitor".into(),
				agent_version: "1.0.0".into(),
			},
			name: "visitor".into(),
			instructions: "Read the report.".into(),
			engine: AgentEngine::ExternalAcp {
				harness: Harness::ClaudeCode,
				model: None,
				connection_id: Some(connection),
			},
			uses: Default::default(),
		};
		state.register_agent(person, agent, now)
	})
	.await;
	store
		.transact(outside, ws, move |state, now| {
			let new = NewTask {
				id: Uuid::new_v4().into(),
				workspace_id: ws,
				requester: person,
				title: "Read".into(),
				goal: GoalText::parse("Read the report.")?,
				limits: TaskLimits {
					initial_participants: 1,
					..Default::default()
				},
				duty_event_id: None,
			};
			let task = state.start_task(new, &[agent], now)?;
			let run = *state.task(task)?.runs.keys().next().unwrap();
			state.acquire(task, run, "worker", TimeDelta::minutes(5), now)
		})
		.await
		.unwrap()
}

/// Its harness pays for its calls itself, so Aidash must not make one in its name.
#[tokio::test]
async fn an_external_agent_gets_no_model_from_aidash() {
	let (_database, mut store, ws, person) = workspace().await;
	store.runner = Some(crate::registry::Runner::with_gateway_only());
	test_root(async |outside| {
		let auth = external_agent(&store, outside, ws, person).await;
		let refused = bound(&store, outside, auth).await.map(drop);
		assert!(
			matches!(&refused, Err(Error::Invalid(why)) if why.contains("External Agent")),
			"{refused:?}"
		);
	})
	.await;
}

/// Every model call asks this right before it leaves, also while others change the Tenant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_call_is_checked_without_waiting_for_the_tenant() {
	use aidash_application::ports::WorkspaceRepository;
	use aidash_domain::budgets::{NewReservation, Purpose};
	let (_database, store, ws, person) = workspace().await;
	let attempt = AttemptId::from(Uuid::new_v4());
	let route = InferenceRoute {
		model: "Local".into(),
		connection_id: None,
	};
	let (context, endpoint) = test_root(async |outside| {
		let auth = crate::testing::running(&store, outside, ws, person).await;
		let (tenant, model) = store
			.transact(outside, ws, |state, now| {
				let new = NewReservation {
					attempt_id: attempt,
					tenant_id: state.tenant.id,
					authority: auth,
					purpose: Purpose::Participant,
					request_digest: aidash_domain::registry::digest(&serde_json::json!({})),
					payment: route.payment(),
				};
				state.reserve_inference(new, route.clone(), now)?;
				let run = state.admit(auth, now)?;
				Ok((state.tenant.id, model(state, run)?.definition.clone()))
			})
			.await
			.unwrap();
		let context = aidash_integrations::inference::run_context(
			tenant,
			auth,
			attempt,
			None,
			Default::default(),
			&model.model_id,
		)
		.unwrap();
		(context, model.endpoint)
	})
	.await;
	let origin = reqwest::Url::parse(&endpoint)
		.unwrap()
		.origin()
		.ascii_serialization();
	let policy = AccessPolicy {
		store: store.clone(),
		route,
		keyless: KeylessAccess::permitting(PermittedOrigins::parse([&origin]).unwrap()),
	};
	let rival = crate::testing::rival(&store, ws).await;
	test_root(async |outside| {
		let checked = policy.check(outside, &context, &endpoint, &Source::Keyless);
		tokio::time::timeout(crate::testing::PATIENCE, checked).await
	})
	.await
	.expect("waited for the lock of the Tenant")
	.unwrap();
	rival.rollback().await.unwrap();
}
