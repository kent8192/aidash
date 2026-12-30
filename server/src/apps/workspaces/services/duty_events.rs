//! Duty Triggers other than the clock and the events they bring (#1011, ADR
//! 0142). A webhook event and another Duty's Task ending are input, never a
//! requester: each starts or wakes a Task that acts for the Duty's requester,
//! and its content reaches the Agent as data.
use super::access::Lease;
use super::duties::{Adapter, Work, requester_refused, start_with};
use crate::apps::workspaces::repositories::{
	duties as duty_repository, duty_events as repository, duty_seats,
};
use crate::{
	Error, Result,
	authorization::{
		access::Access,
		identity::{Actor, SubjectIdentity},
	},
	federation::Federation,
};
use aidash_application::duties as app;
use aidash_domain::duties::{
	Duty, Halt, Tick, TickStatus,
	events::{
		self, CreateTrigger, DutyEvent, DutyTrigger, EventOutcome, EventSource, TriggerKind,
		WhileBusy,
	},
};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::Sha256;
use uuid::Uuid;

/// The path a webhook trigger receives events at.
pub(crate) const WEBHOOK_PREFIX: &str = "/hooks/duties/";

/// Events a Duty's page shows.
const EVENT_HISTORY: u32 = 50;

enum WebhookSecrets<'a> {
	Postgres(&'a crate::apps::identity::repositories::secret_store::PostgresStore),
	Managed(&'a dyn app::ManagedWebhookSecrets),
}

fn webhook_store(f: &Federation) -> Result<WebhookSecrets<'_>> {
	use aidash_domain::offering::Offering;
	let secrets = match f.store.offering {
		Offering::SelfHosted => f
			.store
			.duty_webhook_secrets
			.as_deref()
			.map(WebhookSecrets::Postgres),
		Offering::Cloud | Offering::Dedicated => f
			.store
			.managed_webhook_secrets
			.as_deref()
			.map(WebhookSecrets::Managed),
	};
	secrets.ok_or_else(|| {
		Error::Unavailable("Duty webhooks require a Secret Store that can verify signatures".into())
	})
}

fn generate_webhook_secret() -> Result<String> {
	let mut bytes = [0; 32];
	getrandom::fill(&mut bytes).map_err(|error| Error::Unavailable(error.to_string()))?;
	Ok(hex(&bytes))
}

async fn create_managed_webhook(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	store: &dyn app::ManagedWebhookSecrets,
	id: Uuid,
	input: CreateTrigger,
) -> Result<Value> {
	let tenant = identity.tenant.clone();
	let trigger_id = Uuid::now_v7();
	// TX 1: authorize and validate before calling the external Secret Store.
	Access::scoped(outside, &f.store, identity, async |access| {
		let now = Utc::now();
		let mut scope = Adapter {
			access,
			store: &f.store,
			scratch_policy: &f.config.scratch_policy,
			now,
		};
		let duty = app::editable(&mut scope, id).await?;
		refuse_seat_trigger(&mut scope, duty.id).await
	})
	.await?;
	let secret = generate_webhook_secret()?;
	let value = secret.clone().into();
	let version = store
		.add_version(outside, &tenant, trigger_id, &value)
		.await?;
	// TX 2: re-check authorization and publish the staged secret version.
	let committed = Access::scoped(outside, &f.store, identity, async |access| {
		let now = Utc::now();
		let subject = access.identity.subject.clone();
		let mut scope = Adapter {
			access,
			store: &f.store,
			scratch_policy: &f.config.scratch_policy,
			now,
		};
		let duty = app::editable(&mut scope, id).await?;
		let trigger = DutyTrigger {
			id: trigger_id,
			duty_id: duty.id,
			kind: input.kind,
			while_busy: input.while_busy,
			allow_own_events: input.allow_own_events,
			created_at: now,
			created_by: subject,
		};
		repository::insert_trigger(&mut *scope.access.tx, &tenant, duty.thread_id, &trigger)
			.await?;
		repository::publish_webhook_version(&mut *scope.access.tx, &tenant, trigger.id, &version)
			.await?;
		let node = duty_node(f, &mut *scope.access.tx, &tenant, &duty).await?;
		Ok(serde_json::to_value(view(
			f,
			trigger,
			Some(secret),
			true,
			&node,
		))?)
	})
	.await;
	let cleanup = if committed.is_ok() {
		store
			.retire_older(outside, &tenant, trigger_id, &version, None)
			.await
	} else if outside.is_usable() {
		let scope = aidash_application::tenancy::TenancyScope::tenant(&tenant)?;
		let published = f
			.store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				repository::webhook_version(tx.as_mut(), &tenant, trigger_id).await
			})
			.await;
		match published {
			// Refused with its trigger: nothing will name this secret.
			Ok(None) => store.delete(outside, &tenant, trigger_id).await,
			Ok(Some(published)) if published.as_ref() != Some(&version) => {
				store.destroy(outside, &tenant, trigger_id, &version).await
			}
			Ok(Some(_)) => Ok(()),
			Err(error) => Err(error.into()),
		}
	} else {
		// The change may have committed, so the version may be in use.
		// The next replacement disables it if it is not.
		Ok(())
	};
	if cleanup.is_err() {
		tracing::warn!(%tenant, trigger = %trigger_id, "an unused Duty webhook signing version remains");
	}
	committed
}

async fn replace_managed_webhook_secret(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	store: &dyn app::ManagedWebhookSecrets,
	id: Uuid,
	trigger_id: Uuid,
) -> Result<Value> {
	let tenant = identity.tenant.clone();
	// TX 1: authorize and capture the current version before external I/O.
	let expected_previous = Access::scoped(outside, &f.store, identity, async |access| {
		let now = Utc::now();
		let mut scope = Adapter {
			access,
			store: &f.store,
			scratch_policy: &f.config.scratch_policy,
			now,
		};
		let duty = app::editable(&mut scope, id).await?;
		let (_, previous) =
			repository::lock_webhook(&mut *scope.access.tx, &tenant, duty.id, trigger_id)
				.await?
				.ok_or_else(|| Error::NotFound("webhook not found".into()))?;
		Ok(previous)
	})
	.await?;
	let secret = generate_webhook_secret()?;
	let value = secret.clone().into();
	let version = store
		.add_version(outside, &tenant, trigger_id, &value)
		.await?;
	// TX 2: re-check authorization and fence against concurrent rotation.
	let committed = Access::scoped(outside, &f.store, identity, async |access| {
		let now = Utc::now();
		let mut scope = Adapter {
			access,
			store: &f.store,
			scratch_policy: &f.config.scratch_policy,
			now,
		};
		let duty = app::editable(&mut scope, id).await?;
		let (trigger, previous) =
			repository::lock_webhook(&mut *scope.access.tx, &tenant, duty.id, trigger_id)
				.await?
				.ok_or_else(|| Error::NotFound("webhook not found".into()))?;
		if previous != expected_previous {
			return Err(Error::Conflict("webhook secret changed".into()));
		}
		let node = duty_node(f, &mut *scope.access.tx, &tenant, &duty).await?;
		repository::publish_webhook_version(&mut *scope.access.tx, &tenant, trigger.id, &version)
			.await?;
		Ok((
			serde_json::to_value(view(f, trigger, Some(secret), true, &node))?,
			previous,
		))
	})
	.await;
	let cleanup = match &committed {
		Ok((_, previous)) => {
			store
				.retire_older(outside, &tenant, trigger_id, &version, previous.as_deref())
				.await
		}
		Err(_) if outside.is_usable() => {
			let scope = aidash_application::tenancy::TenancyScope::tenant(&tenant)?;
			let published = f
				.store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					repository::webhook_version(tx.as_mut(), &tenant, trigger_id).await
				})
				.await;
			match published {
				Ok(None) => store.delete(outside, &tenant, trigger_id).await,
				Ok(Some(published)) if published.as_ref() != Some(&version) => {
					store.destroy(outside, &tenant, trigger_id, &version).await
				}
				Ok(Some(_)) => Ok(()),
				Err(error) => Err(error.into()),
			}
		}
		Err(_) => Ok(()),
	};
	if cleanup.is_err() {
		tracing::warn!(%tenant, trigger = %trigger_id, "an unused Duty webhook signing version remains");
	}
	committed.map(|(value, _)| value)
}

async fn replace_postgres_secret(
	store: &crate::apps::identity::repositories::secret_store::PostgresStore,
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	trigger: Uuid,
) -> Result<String> {
	let secret = generate_webhook_secret()?;
	let value = secret.clone().into();
	store.replace_webhook(tx, tenant, trigger, &value).await?;
	Ok(secret)
}

fn hex(bytes: &[u8]) -> String {
	bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A Duty Trigger as its Duty's page shows it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TriggerView {
	#[serde(flatten)]
	pub trigger: DutyTrigger,
	/// Where a webhook trigger receives events.
	pub url: Option<String>,
	/// The webhook's signing secret, shown once on creation or replacement. The
	/// Tenant Configurator never receives it (#1675).
	pub secret: Option<String>,
	/// Whether a webhook has a signing secret. It refuses every request until a
	/// person issues one.
	pub secret_issued: Option<bool>,
	/// Where another Node sends a `node_event` trigger's events: the Duty's
	/// Node, which a sender names with the trigger's id (#1013).
	pub node_id: Option<String>,
}

/// What a person asks of a Duty's triggers.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Operation {
	Create(Uuid, CreateTrigger),
	List(Uuid),
	Delete(Uuid, Uuid),
	ReplaceSecret(Uuid, Uuid),
	Events(Uuid, Option<i64>),
	Redeliver(Uuid, Uuid),
}

fn view(
	f: &Federation,
	trigger: DutyTrigger,
	secret: Option<String>,
	issued: bool,
	node: &str,
) -> TriggerView {
	let webhook = matches!(trigger.kind, TriggerKind::Webhook);
	let node_event = matches!(trigger.kind, TriggerKind::NodeEvent { .. });
	TriggerView {
		url: webhook.then(|| format!("{}{WEBHOOK_PREFIX}{}", f.config.endpoint, trigger.id)),
		secret,
		secret_issued: webhook.then_some(issued),
		node_id: node_event.then(|| node.to_owned()),
		trigger,
	}
}

/// The address of the Node a Duty's Thread belongs to.
async fn duty_node(
	f: &Federation,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	duty: &Duty,
) -> Result<String> {
	let node = duty_repository::thread_node(tx, tenant, duty.thread_id).await?;
	Ok(f.config
		.deployment
		.node(aidash_domain::nodes::NodeName::parse(&node)?)
		.to_string())
}

/// Takes the subscription fence of every Collection these triggers watch, for
/// readers of its Node. A caller does this before it locks or registers the
/// Duty, so that each Record write commits wholly before or after it (#1655).
pub(crate) async fn fence_data_changes(
	scope: &mut Adapter<'_>,
	triggers: &[CreateTrigger],
) -> Result<()> {
	let mut watched = Vec::new();
	for trigger in triggers {
		if let TriggerKind::DataChange {
			node, collection, ..
		} = &trigger.kind
		{
			let node = check_node_permission(scope.access, node, "node.read").await?;
			watched.push((node, collection.as_str()));
		}
	}
	let tenant = scope.access.identity.tenant.clone();
	repository::lock_data_change_subscriptions_exclusive(&mut *scope.access.tx, &tenant, &watched)
		.await
}

/// Adds a checked trigger to a Duty the scope's person may edit, after
/// [`fence_data_changes`]. A webhook still needs its secret.
pub(crate) async fn add_trigger(
	scope: &mut Adapter<'_>,
	duty: &Duty,
	input: CreateTrigger,
) -> Result<DutyTrigger> {
	refuse_seat_trigger(scope, duty.id).await?;
	match &input.kind {
		TriggerKind::DutyCompleted { source_duty_id } => {
			if *source_duty_id == duty.id {
				return Err(Error::Invalid("a Duty cannot wake on its own Tasks".into()));
			}
			// The Requester must see the Duty whose Tasks wake this one.
			app::detail(scope, *source_duty_id).await?;
		}
		TriggerKind::Topic { node, .. } | TriggerKind::DataChange { node, .. } => {
			check_node_permission(scope.access, node, "node.read").await?;
		}
		_ => {}
	}
	let trigger = DutyTrigger {
		id: Uuid::now_v7(),
		duty_id: duty.id,
		kind: input.kind,
		while_busy: input.while_busy,
		allow_own_events: input.allow_own_events,
		created_at: scope.now,
		created_by: scope.access.identity.subject.clone(),
	};
	let tenant = scope.access.identity.tenant.clone();
	repository::insert_trigger(&mut *scope.access.tx, &tenant, duty.thread_id, &trigger).await?;
	#[cfg(test)]
	if let TriggerKind::DataChange {
		node, collection, ..
	} = &trigger.kind
	{
		repository::test_hooks::pause(
			repository::test_hooks::Point::AfterTriggerInsert,
			&tenant,
			node,
			collection,
		)
		.await;
	}
	Ok(trigger)
}

/// A Duty Seat keeps the triggers its document writes: what a person sets up
/// would end with the Thread (#1659, ADR 0266).
async fn refuse_seat_trigger(scope: &mut Adapter<'_>, duty: Uuid) -> Result<()> {
	let tenant = scope.access.identity.tenant.clone();
	if crate::apps::workspaces::repositories::duty_seats::created(
		&mut **scope.access.tx,
		&tenant,
		duty,
	)
	.await?
	{
		return Err(Error::Invalid(
			"a Thread created this Duty and ends it, so it takes no other trigger; create a Duty of your own and name it in the Topology"
				.into(),
		));
	}
	Ok(())
}

/// Blanks what the Conductor reached for a person who may not read the Thread it
/// worked in: whoever sees a Duty sees its events, but not the Threads its work
/// opened (#1659).
async fn hide_unreadable_result(access: &mut Access, event: &mut DutyEvent) -> Result<()> {
	if !may_read_result(access, event).await? {
		hide_result(event);
	}
	Ok(())
}

/// Whether the person may read the Thread whose work `event` reports. True for
/// any event that is no work result.
async fn may_read_result(access: &mut Access, event: &DutyEvent) -> Result<bool> {
	if !event.source.is_work_result() {
		return Ok(true);
	}
	let thread: Option<Uuid> = serde_json::from_value(event.payload["thread_id"].clone()).ok();
	let readable = match thread {
		Some(thread) => access.require_thread(thread, "thread.read").await,
		None => Err(Error::NotFound("thread".into())),
	};
	match readable {
		Ok(()) => Ok(true),
		Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => Ok(false),
		Err(error) => Err(error),
	}
}

/// Blanks the result an event carries, with what its Router may have copied from
/// it into its decision or its error.
fn hide_result(event: &mut DutyEvent) {
	event.payload = Value::Null;
	event.payload_visible = false;
	event.router = None;
	if event
		.reason
		.as_deref()
		.is_some_and(|reason| reason.starts_with("Router: "))
	{
		event.reason = Some("Router: the reason is hidden with the result".into());
	}
}

/// Whether the person may read what `event` says the Conductor reached. True for
/// any other event. Asked before the Duty's row is locked: the Threads a person
/// may read come before it in the lock order.
pub(super) async fn result_readable(access: &mut Access, event: Uuid) -> Result<bool> {
	let tenant = access.identity.tenant.clone();
	match repository::peek_event(&mut **access.tx, &tenant, event).await? {
		Some(event) => may_read_result(access, &event).await,
		None => Ok(true),
	}
}

/// Which of the work results that woke `run` the person it works for may no
/// longer read. The Router's decision was allowed when it was made, but the Run
/// reads the result only at its next Thread wait (#1659 decision 20). One that
/// was delivered to `run` is recorded as failed; one that `run` only observed
/// keeps what its Duty made of it.
pub(crate) async fn unreadable_results(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	run: &aidash_domain::Run,
	results: Vec<Uuid>,
) -> Result<Vec<Uuid>> {
	use aidash_application::ports::authorization::ExecutionGrantRepository;
	let grant = if run.is_local(store.deployment.as_str()) {
		crate::apps::identity::repositories::execution::Grants { store }
			.grant(outside, run.id)
			.await?
	} else {
		None
	};
	let Some(grant) = grant else {
		return Ok(results);
	};
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: grant.credential_id,
		tenant: grant.tenant,
		subject: grant.root_subject,
	};
	Access::scoped(outside, store, &identity, async |access| {
		let tenant = access.identity.tenant.clone();
		let mut refused = std::collections::BTreeMap::new();
		for id in &results {
			let event = repository::peek_event(&mut **access.tx, &tenant, *id).await?;
			if let Some(event) = event
				&& !may_read_result(access, &event).await?
			{
				refused.insert(event.id, event);
			}
		}
		let duties: std::collections::BTreeSet<Uuid> =
			refused.values().map(|event| event.duty_id).collect();
		for duty in duties {
			duty_repository::load(&mut **access.tx, &tenant, duty, true).await?;
		}
		for event in refused.values() {
			repository::fail_delivery(
				&mut **access.tx,
				&tenant,
				(event.id, run.id),
				aidash_domain::duties::skip::RESULT_UNREADABLE,
			)
			.await?;
		}
		Ok(refused.into_keys().collect())
	})
	.await
}

/// Unlocked authorization precheck matching `app::editable`, run before taking
/// an exclusive `AdvisoryDataChangeSubscription` fence so an unauthorized
/// caller cannot block writers on a Collection. Callers still re-verify under
/// the `Duties` row lock via `app::editable`.
async fn precheck_editable_unlocked(scope: &mut Adapter<'_>, id: Uuid) -> Result<()> {
	use aidash_application::duties::DutyScope as _;
	let tenant = scope.access.identity.tenant.clone();
	let Some(duty) = duty_repository::load(&mut *scope.access.tx, &tenant, id, false).await? else {
		return Err(Error::NotFound("duty not found".into()));
	};
	let subject = scope.access.identity.subject.clone();
	let visible = duty.requester == subject
		|| duty.successor.as_deref() == Some(subject.as_str())
		|| scope.sees_thread(duty.thread_id).await?
		|| match duty.origin_thread_id {
			Some(origin) => scope.sees_thread(origin).await?,
			None => false,
		} || scope.administers().await?;
	if !visible {
		return Err(Error::NotFound("duty not found".into()));
	}
	aidash_domain::duties::permit(
		aidash_domain::duties::Actor {
			subject: &subject,
			administers: false,
		},
		duty.standing(),
		aidash_domain::duties::Change::Edit,
	)?;
	Ok(())
}

/// Runs one person's trigger operation. Only the Requester adds or removes a
/// Duty's triggers; whoever sees the Duty sees them and its events.
///
/// One boxed future for every endpoint here, so that each handler does not
/// carry all operations in its own type (#2245).
pub(crate) fn execute(
	f: &Federation,
	actor: Actor,
	op: Operation,
) -> futures_util::future::BoxFuture<'_, Result<Value>> {
	Box::pin(execute_inner(f, actor, op))
}

async fn execute_inner(f: &Federation, actor: Actor, op: Operation) -> Result<Value> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			// A secret issued to the Tenant Configurator would stay in the Run's
			// history, so the person issues it on the Duty's screen (#1675).
			let by_configurator =
				crate::apps::identity::services::configurator::current(&identity).is_some();
			let op = match op {
				Operation::Create(id, mut input) => {
					input.normalize();
					input.validate()?;
					if matches!(input.kind, TriggerKind::Webhook)
						&& !by_configurator
						&& let WebhookSecrets::Managed(store) = webhook_store(f)?
					{
						return create_managed_webhook(outside, f, &identity, store, id, input)
							.await;
					}
					Operation::Create(id, input)
				}
				Operation::ReplaceSecret(id, trigger) => {
					if let WebhookSecrets::Managed(store) = webhook_store(f)? {
						return replace_managed_webhook_secret(
							outside, f, &identity, store, id, trigger,
						)
						.await;
					}
					Operation::ReplaceSecret(id, trigger)
				}
				other => other,
			};
			let mut redeliver: Option<(Uuid, DutyEvent)> = None;
			let mut hidden = false;
			let tenant = identity.tenant.clone();
			let value = Access::scoped(outside, &f.store, &identity, async |access| {
				let now = Utc::now();
				let subject = access.identity.subject.clone();
				let mut scope = Adapter {
					access,
					store: &f.store,
					scratch_policy: &f.config.scratch_policy,
					now,
				};
				match op {
					Operation::Create(id, input) => {
						if matches!(input.kind, TriggerKind::DataChange { .. }) {
							precheck_editable_unlocked(&mut scope, id).await?;
						}
						fence_data_changes(&mut scope, std::slice::from_ref(&input)).await?;
						let duty = app::editable(&mut scope, id).await?;
						let trigger = add_trigger(&mut scope, &duty, input).await?;
						let node = duty_node(f, &mut *scope.access.tx, &tenant, &duty).await?;
						let secret =
							if matches!(trigger.kind, TriggerKind::Webhook) && !by_configurator {
								match webhook_store(f)? {
									WebhookSecrets::Postgres(store) => Some(
										replace_postgres_secret(
											store,
											&mut *scope.access.tx,
											&tenant,
											trigger.id,
										)
										.await?,
									),
									WebhookSecrets::Managed(_) => {
										unreachable!("managed webhook creation handled outside tx")
									}
								}
							} else {
								None
							};
						let issued = secret.is_some();
						Ok(serde_json::to_value(view(
							f, trigger, secret, issued, &node,
						))?)
					}
					Operation::List(id) => {
						let detail = app::detail(&mut scope, id).await?;
						let triggers =
							repository::triggers(&mut *scope.access.tx, &tenant, detail.duty.id)
								.await?;
						let issued =
							repository::issued_webhooks(&mut *scope.access.tx, &tenant, &triggers)
								.await?;
						let node =
							duty_node(f, &mut *scope.access.tx, &tenant, &detail.duty).await?;
						Ok(serde_json::to_value(
							triggers
								.into_iter()
								.map(|trigger| {
									let issued = issued.contains(&trigger.id);
									view(f, trigger, None, issued, &node)
								})
								.collect::<Vec<_>>(),
						)?)
					}
					Operation::ReplaceSecret(id, trigger) => {
						let duty = app::editable(&mut scope, id).await?;
						let (trigger, _previous) = repository::lock_webhook(
							&mut *scope.access.tx,
							&tenant,
							duty.id,
							trigger,
						)
						.await?
						.ok_or_else(|| Error::NotFound("webhook not found".into()))?;
						let node = duty_node(f, &mut *scope.access.tx, &tenant, &duty).await?;
						let secret = match webhook_store(f)? {
							WebhookSecrets::Postgres(store) => {
								replace_postgres_secret(
									store,
									&mut *scope.access.tx,
									&tenant,
									trigger.id,
								)
								.await?
							}
							WebhookSecrets::Managed(_) => {
								unreachable!("managed webhook rotation handled outside tx")
							}
						};
						Ok(serde_json::to_value(view(
							f,
							trigger,
							Some(secret),
							true,
							&node,
						))?)
					}
					Operation::Delete(id, trigger) => {
						if let Some((node, collection)) = repository::data_change_trigger_target(
							&mut *scope.access.tx,
							&tenant,
							id,
							trigger,
						)
						.await?
						{
							precheck_editable_unlocked(&mut scope, id).await?;
							repository::lock_data_change_subscription_exclusive(
								&mut *scope.access.tx,
								&tenant,
								&node,
								&collection,
							)
							.await?;
						}
						let duty = app::editable(&mut scope, id).await?;
						repository::delete_trigger(
							&mut *scope.access.tx,
							&tenant,
							duty.id,
							trigger,
						)
						.await?;
						Ok(json!({"deleted": trigger}))
					}
					Operation::Events(id, before_seq) => {
						let detail = app::detail(&mut scope, id).await?;
						let mut events = repository::events(
							&mut *scope.access.tx,
							&tenant,
							detail.duty.id,
							before_seq,
							EVENT_HISTORY,
						)
						.await?;
						for event in &mut events {
							if !event.payload_visible {
								event.payload = Value::Null;
							}
							hide_unreadable_result(scope.access, event).await?;
						}
						Ok(serde_json::to_value(events)?)
					}
					Operation::Redeliver(id, event_row_id) => {
						let detail = app::detail(&mut scope, id).await?;
						if detail.duty.requester != subject && !detail.may_administer {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::WrongScope,
							));
						}
						hidden = !result_readable(scope.access, event_row_id).await?;
						let Some(_) = duty_repository::load(
							&mut *scope.access.tx,
							&tenant,
							detail.duty.id,
							true,
						)
						.await?
						else {
							return Err(Error::NotFound("duty not found".into()));
						};
						let Some(source_event) = repository::lock_duty_event(
							&mut *scope.access.tx,
							&tenant,
							detail.duty.id,
							event_row_id,
						)
						.await?
						else {
							return Err(Error::NotFound("event not found".into()));
						};
						if matches!(
							source_event.outcome,
							EventOutcome::Pending | EventOutcome::Routing
						) {
							return Err(Error::Invalid(
								"a pending or routing event cannot be redelivered".into(),
							));
						}
						if source_event.chain_depth > events::MAX_CHAIN_DEPTH {
							return Err(Error::Invalid(
								"an event exceeding maximum chain depth cannot be redelivered"
									.into(),
							));
						}
						if source_event.outcome == EventOutcome::Skipped
							&& source_event.payload.is_null()
							&& source_event
								.reason
								.as_deref()
								.is_some_and(|reason| reason.starts_with("STORAGE_QUOTA"))
						{
							return Err(Error::Invalid(
						"a quota-skipped event whose payload was discarded cannot be redelivered"
							.into(),
					));
						}
						let new_id = Uuid::now_v7();
						let mut replay = DutyEvent {
							id: new_id,
							duty_id: detail.duty.id,
							trigger_id: source_event.trigger_id,
							seq: 0,
							source: source_event.source,
							topic: source_event.topic,
							event_key: source_event.event_key,
							event_id: source_event.event_id,
							cause_task_id: source_event.cause_task_id,
							cause_duty_id: source_event.cause_duty_id,
							chain_depth: source_event.chain_depth,
							redelivered_from: Some(source_event.id),
							attempts: 0,
							next_retry_at: None,
							received_at: now,
							payload: source_event.payload,
							payload_visible: source_event.source.readable_on_arrival(),
							outcome: EventOutcome::Pending,
							reason: None,
							task_id: None,
							router: None,
						};
						let seq = repository::insert_event(
							&mut *scope.access.tx,
							&tenant,
							detail.duty.thread_id,
							&replay,
							None,
							repository::StorageCheck::Refuse,
						)
						.await?;
						replay.seq = seq;
						redeliver = Some((detail.duty.id, replay));
						Ok(Value::Null)
					}
				}
			})
			.await?;
			if let Some((duty_id, mut replay)) = redeliver {
				if let Err(error) = process_duty(outside, f, &tenant, duty_id, Utc::now()).await {
					tracing::warn!(
						%error,
						duty = %duty_id,
						event = %replay.id,
						"redelivered Duty event processing deferred; staying pending",
					);
					if !outside.is_usable() {
						return Err(error);
					}
				}
				f.notify.notify_waiters();
				if let Some(updated) =
					repository::event_by_id(outside, &f.store.pool, &tenant, replay.id).await?
				{
					replay = updated;
				}
				if hidden {
					hide_result(&mut replay);
				} else if !replay.payload_visible {
					replay.payload = Value::Null;
				}
				return Ok(serde_json::to_value(replay)?);
			}
			Ok(value)
		},
	))
	.await
}

/// The longest delivery id a sender may name; a longer one is not kept.
const MAX_DELIVERY_ID: usize = 256;

/// What a webhook trigger remembers of one request: the SHA-256 of its body,
/// which the signature covers, and the delivery id its sender named
/// (`X-GitHub-Delivery`, `X-Aidash-Delivery` or `X-Request-Id`). The id is not
/// signed, so the body decides: the same body is the same delivery whatever
/// id it carries.
pub(crate) fn delivery(body: &[u8], id: Option<&str>) -> repository::Delivery {
	use sha2::Digest as _;
	repository::Delivery {
		digest: hex(&Sha256::digest(body)),
		id: id
			.map(str::trim)
			.filter(|id| !id.is_empty() && id.len() <= MAX_DELIVERY_ID)
			.map(str::to_owned),
	}
}

/// A request to a webhook trigger. An unknown trigger and a wrong signature
/// are refused alike, so the endpoint tells nobody which triggers exist. A
/// delivery the trigger already took, the same body or the same delivery id
/// within [`repository::DELIVERY_RETENTION_DAYS`] days, is answered with the
/// first one's receipt and starts nothing (#1011).
pub(crate) async fn receive(
	f: &Federation,
	trigger: Uuid,
	(signature, delivery_id): (Option<&str>, Option<&str>),
	body: &[u8],
) -> Result<Value> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		let Some((tenant, trigger, version)) =
			repository::locate(outside, &f.store.pool, trigger).await?
		else {
			return Err(Error::NotFound("webhook not found".into()));
		};
		if !matches!(trigger.kind, TriggerKind::Webhook) {
			return Err(Error::NotFound("webhook not found".into()));
		}
		let valid = match webhook_store(f)? {
			WebhookSecrets::Postgres(store) => {
				store
					.verify_webhook(outside, &tenant, trigger.id, body, signature)
					.await?
			}
			WebhookSecrets::Managed(store) => {
				if body.len() > events::MAX_EVENT_BYTES {
					return Err(Error::Invalid(format!(
						"an event body may be at most {} bytes",
						events::MAX_EVENT_BYTES
					)));
				}
				match version {
					Some(version) => {
						store
							.verify(&tenant, trigger.id, &version, body, signature)
							.await?
					}
					None => false,
				}
			}
		};
		if !valid {
			return Err(Error::NotFound("webhook not found".into()));
		}
		let payload = events::payload_of(body)?;
		let delivery = delivery(body, delivery_id);
		let event = deliver(
			outside,
			f,
			&tenant,
			&trigger,
			payload,
			Some(&delivery),
			None,
		)
		.await?;
		f.notify.notify_waiters();
		Ok(serde_json::to_value(
			crate::apps::workspaces::serializers::duties::DutyEventReceipt {
				event_id: event.id,
				outcome: event.outcome,
			},
		)?)
	}))
	.await
}

/// An event another Node sends to a `node_event` trigger (#1013, ADR 0142).
///
/// Which Node may send was decided when the request was accepted: a Node of
/// this Tenant only for a subject the Tenant's policy lets use this Node, a
/// Node of another Tenant only through this Tenant's Node Registration (and
/// its Peer Mapping, when the sender names a subject). Per Duty, a trigger
/// that names the sending Node (`from_node`) takes its events; an open trigger
/// takes only a same-Tenant subject who may read the Duty, never another
/// Tenant's Node. The sender is the Node the
/// Federation token proved, never the body. The event is input, never a
/// requester: the Duty starts or wakes its Task as its own Requester, and the
/// sender's identity never reaches that Task's authority. An unknown trigger,
/// one of another kind or Node, and one that names another sender are refused
/// alike, so a sender learns nothing of the triggers it may not use.
pub(crate) async fn receive_from_node(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	admitted: aidash_application::federation::inbound::Admitted,
	trigger: Uuid,
	data: Value,
	cause: Option<crate::apps::workspaces::serializers::duties::NodeEventCause>,
) -> Result<Value> {
	use aidash_application::federation::inbound::Acting;
	let tenant = admitted.tenant.as_str().to_owned();
	// Only a sender of this Tenant names Duties and Tasks of this Tenant, so
	// only its cause reaches the loop guard (#1656 decision 9).
	let cause = match (&admitted.acting, cause) {
		(Acting::SameTenant { .. }, Some(cause)) => Some(repository::EventCause {
			cause_task_id: cause.cause_task_id,
			cause_duty_id: cause.cause_duty_id,
			chain_depth: cause.chain_depth.max(0),
		}),
		_ => None,
	};
	if matches!(admitted.acting, Acting::Node)
		&& admitted.sender.deployment == f.config.deployment
		&& f.node_tenant_of(outside, &admitted.sender.node).await? == admitted.tenant
	{
		// A Node of this Tenant names the subject it sends for, so the
		// Tenant's policy decides.
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	let payload = events::node_event_payload(&admitted.sender, data)?;
	let not_found = || Error::NotFound("trigger not found".into());
	let Some((found, trigger, _)) = repository::locate(outside, &f.store.pool, trigger).await?
	else {
		return Err(not_found());
	};
	if found != tenant || !trigger.kind.admits(&admitted.sender) {
		return Err(not_found());
	}
	// The trigger must belong to a Duty of the receiving Node.
	let scope = aidash_application::tenancy::TenancyScope::tenant(&tenant)?;
	let node = f
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let Some(duty) =
				duty_repository::load(&mut **tx, &tenant, trigger.duty_id, false).await?
			else {
				return Ok(None);
			};
			duty_repository::thread_node(&mut **tx, &tenant, duty.thread_id)
				.await
				.map(Some)
		})
		.await?;
	if node.as_deref() != Some(admitted.receiver.node.as_str()) {
		return Err(not_found());
	}
	// Per Duty: a trigger that names the sender takes its events. Otherwise
	// only a sender of this Tenant whose subject may read the Duty (its
	// Requester or successor, `thread.read` on its Thread, or
	// `duty.administer`) may wake it; another Tenant's Node never reaches an
	// open trigger.
	if !trigger.kind.names(&admitted.sender) {
		if !matches!(admitted.acting, Acting::SameTenant { .. }) {
			return Err(not_found());
		}
		let duty_id = trigger.duty_id;
		let readable = crate::authorization::peer::with_access(
			outside,
			f,
			&admitted,
			false,
			move |access, _within| {
				Box::pin(async move {
					let mut scope = Adapter {
						access,
						store: &f.store,
						scratch_policy: &f.config.scratch_policy,
						now: Utc::now(),
					};
					match app::detail(&mut scope, duty_id).await {
						Ok(_) => Ok(true),
						Err(
							aidash_application::Error::NotFound(_)
							| aidash_application::Error::ForbiddenBecause(_),
						) => Ok(false),
						Err(error) => Err(error.into()),
					}
				})
			},
		)
		.await?;
		if !readable {
			return Err(not_found());
		}
	}
	let event = deliver(outside, f, &tenant, &trigger, payload, None, cause.as_ref()).await?;
	f.notify.notify_waiters();
	Ok(serde_json::to_value(
		crate::apps::workspaces::serializers::duties::DutyEventReceipt {
			event_id: event.id,
			outcome: event.outcome,
		},
	)?)
}

/// `duty_notify`: an Agent sends an event to a Duty on another Node (#1013).
/// It sends from the Run's Node through a route its Tenant set up: to a Node
/// of its own Tenant as the person at the root of the Run's chain, whom that
/// Tenant's policy judges there; to a Node of another Tenant as the Node
/// itself, which that Tenant registered. A Run that arrived through
/// Federation, or whose chain starts at no person, sends none. Its approval
/// was already decided by that person's Approval Mode and Approval Rules.
pub async fn notify(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	run: &aidash_domain::Run,
	input: Value,
) -> Result<Value> {
	use aidash_application::ports::authorization::ExecutionGrantRepository;
	use aidash_domain::coordination::call::CallRefusal;
	let input: aidash_application::duties::tool::Notify =
		serde_json::from_value(input).map_err(|error| Error::Invalid(error.to_string()))?;
	if !run.is_local(f.config.deployment.as_str()) {
		return Err(Error::Invalid(
			"a Run that arrived through Federation cannot send Duty events".into(),
		));
	}
	let target = aidash_domain::nodes::NodeAddress::parse(&input.node_id)?;
	// Refuse an oversized event before anything leaves this Node.
	events::node_event_payload(&target, input.payload.clone())?;
	let grant = crate::apps::identity::repositories::execution::Grants { store: &f.store }
		.grant(outside, run.id)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let person = crate::apps::identity::repositories::oauth_connections::owner_of_run(
		outside, &f.store, run,
	)
	.await?
	.map(|owner| owner.subject)
	.ok_or_else(|| {
		Error::Invalid("this Run's delegation chain does not start at a person".into())
	})?;
	let tenant = aidash_domain::tenancy::TenantName::new(&grant.tenant)?;
	let same_tenant = target.deployment == f.config.deployment
		&& f.node_tenant_of(outside, &target.node).await.ok().as_ref() == Some(&tenant);
	let mut body = json!({"trigger_id": input.trigger_id, "payload": input.payload});
	if same_tenant {
		// Decision 9 of #1656: the receiver of this Tenant applies the loop
		// guard to the chain of Duty Tasks this Run belongs to. A Run whose
		// ancestry cannot be resolved sends as before this guard (decision
		// 20 keeps `duty_notify` unchanged); another Tenant gets no cause.
		let scope = aidash_application::tenancy::TenancyScope::tenant(&grant.tenant)?;
		match f
			.store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				repository::resolve_cause(&mut **tx, &grant.tenant, run.task_id).await
			})
			.await
		{
			Ok(cause) => {
				body["cause"] = json!({
					"cause_task_id": cause.cause_task_id,
					"cause_duty_id": cause.cause_duty_id,
					"chain_depth": cause.chain_depth,
				});
			}
			Err(Error::Invalid(reason)) => {
				tracing::warn!(%reason, run = %run.id, "duty_notify sends without a cause");
			}
			Err(error) => return Err(error),
		}
	}
	// The last look at the Run's authority before the event leaves this Node.
	with_caller_access(
		outside,
		&f.store,
		run,
		("send", "duty_notify"),
		async |_| Ok(()),
	)
	.await?;
	// Federation has no route back to the sending Node. Only this case
	// follows from the caller's own address, without probing another Node.
	if target == f.config.deployment.node(run.node.clone()) {
		return Err(Error::ToolRefused(
			CallRefusal::DutyNotifySameNode.refused(),
		));
	}
	let sender = aidash_domain::federation::route::Sender {
		tenant,
		node: Some(run.node.clone()),
		subject: same_tenant.then_some(person),
	};
	f.request::<Value>(
		&sender,
		&target.to_string(),
		reqwest::Method::POST,
		NODE_EVENTS,
		Some(&body),
	)
	.await
}

/// Where a Node receives events for its Duties, under `/federation/v0.1`.
pub(crate) const NODE_EVENTS: &str = "/scoped/duty-events";

async fn check_node_permission(
	access: &mut Access,
	node_name: &str,
	action: &str,
) -> Result<String> {
	let parsed = aidash_domain::nodes::NodeName::parse(node_name)?;
	let tenant = access.identity.tenant.clone();
	let node = crate::apps::identity::repositories::nodes::get_live(
		&mut **access.tx,
		&tenant,
		parsed.as_str(),
	)
	.await?;
	let resource = access.resource(
		"node",
		node.name.as_str(),
		json!({"label": node.label, "default": node.default}),
	);
	access.require(&resource, action).await?;
	Ok(node.name.as_str().to_owned())
}

fn deterministic_event_id(run_id: Uuid, key: &str) -> Uuid {
	use sha2::Digest as _;
	let mut hasher = Sha256::new();
	hasher.update(b"aidash.event_emit:");
	hasher.update(run_id.as_bytes());
	hasher.update(b":");
	hasher.update(key.as_bytes());
	let digest = hasher.finalize();
	let mut bytes = [0_u8; 16];
	bytes.copy_from_slice(&digest[..16]);
	bytes[6] = (bytes[6] & 0x0f) | 0x50;
	bytes[8] = (bytes[8] & 0x3f) | 0x80;
	Uuid::from_bytes(bytes)
}

async fn with_caller_access<T>(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	run: &aidash_domain::Run,
	(verb, operation): (&str, &str),
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> Result<T>,
) -> Result<T> {
	use aidash_application::ports::authorization::ExecutionGrantRepository;
	if !run.is_local(store.deployment.as_str()) {
		return Err(Error::Invalid(format!(
			"a Run that arrived through Federation cannot {verb} Duty events"
		)));
	}
	let grant = crate::apps::identity::repositories::execution::Grants { store }
		.grant(outside, run.id)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let person =
		crate::apps::identity::repositories::oauth_connections::owner_of_run(outside, store, run)
			.await?
			.map(|owner| owner.subject)
			.ok_or_else(|| {
				Error::Invalid("this Run's delegation chain does not start at a person".into())
			})?;
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: grant.credential_id,
		tenant: grant.tenant,
		subject: person,
	};
	Access::scoped(outside, store, &identity, async |access| {
		crate::authorization::execution::recheck_run_tool(access, store, run, operation).await?;
		work(access).await
	})
	.await
}

/// `event_emit`: emits an event onto a topic of a Node in the caller's Tenant
/// (#1656, ADR 0214). Checks `node.use`, enforces idempotency via `(run.id, key)`,
/// walks Task/Thread ancestry for loop guard (`allow_own_events` + depth 8),
/// records durable `duty_events` rows inside the sender's tx, and delivers
/// best-effort only after commit (Section E).
pub async fn emit(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	run: &aidash_domain::Run,
	call_key: &str,
	input: Value,
) -> Result<Value> {
	let input: aidash_application::duties::tool::EventEmit =
		serde_json::from_value(input).map_err(|error| Error::Invalid(error.to_string()))?;
	let topic = input.topic.trim();
	if topic.is_empty() || topic.len() > events::MAX_TOPIC_BYTES {
		return Err(Error::Invalid(format!(
			"topic must be 1 to {} bytes",
			events::MAX_TOPIC_BYTES
		)));
	}
	let key = events::normalize_event_key(input.key.as_deref())?;
	if serde_json::to_vec(&input.payload)?.len() > events::MAX_EVENT_BYTES {
		return Err(Error::Invalid(format!(
			"an event may be at most {} bytes",
			events::MAX_EVENT_BYTES
		)));
	}
	let event_id = deterministic_event_id(run.id, call_key);
	let now = Utc::now();
	if let Some(deliver_at) = input.deliver_at {
		let key =
			key.ok_or_else(|| Error::Invalid("delayed events require a non-empty key".into()))?;
		let requested_node = input.node.as_deref().unwrap_or(run.node.as_str());
		with_caller_access(
			outside,
			&f.store,
			run,
			("emit", "event_emit"),
			async |access| {
				let tenant = access.identity.tenant.clone();
				let node = check_node_permission(access, requested_node, "node.use").await?;
				let cause =
					repository::resolve_cause(&mut **access.tx, &tenant, run.task_id).await?;
				repository::upsert_delayed_event(
					&mut **access.tx,
					&tenant,
					&node,
					topic,
					&key,
					event_id,
					input.payload.clone(),
					deliver_at,
					&cause,
					now,
				)
				.await?;
				Ok(())
			},
		)
		.await?;
		return Ok(json!({
			"event_id": event_id,
			"delayed": true,
			"deliver_at": deliver_at,
		}));
	}
	let requested_node = input.node.as_deref().unwrap_or(run.node.as_str());
	let (tenant, delivered) = with_caller_access(
		outside,
		&f.store,
		run,
		("emit", "event_emit"),
		async |access| {
			let tenant = access.identity.tenant.clone();
			let node = check_node_permission(access, requested_node, "node.use").await?;
			let existing =
				repository::count_by_event_id(&mut **access.tx, &tenant, event_id).await?;
			if existing > 0 {
				let known = repository::Delivered {
					receivers: existing,
					recorded: 0,
					wake: Vec::new(),
				};
				return Ok((tenant, known));
			}
			let cause = repository::resolve_cause(&mut **access.tx, &tenant, run.task_id).await?;
			let delivered = repository::deliver_topic(
				&mut **access.tx,
				&tenant,
				&repository::TopicEvent {
					node: &node,
					topic,
					key: key.as_deref(),
					event_id,
					payload: &input.payload,
					source: EventSource::Topic,
					received_at: now,
					storage: repository::StorageCheck::Refuse,
				},
				&cause,
			)
			.await?;
			Ok((tenant, delivered))
		},
	)
	.await?;
	let receivers = delivered.receivers;
	after_topic(outside, f, &tenant, event_id, delivered).await;
	Ok(json!({"event_id": event_id, "receivers": receivers}))
}

/// Counts an event nobody took, or starts what its receivers do now. Events are
/// never delivered inside the sender's transaction (Section E); one that fails
/// here stays pending.
pub(crate) async fn after_topic(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	event_id: Uuid,
	delivered: repository::Delivered,
) {
	if delivered.receivers == 0 {
		metrics::counter!("aidash_duty_unreceived_events_total", "source" => "topic").increment(1);
		return;
	}
	for duty_id in delivered.wake {
		if let Err(error) = process_duty(outside, f, tenant, duty_id, Utc::now()).await {
			tracing::warn!(
				%error,
				%duty_id,
				%event_id,
				"topic event delivery deferred; staying pending",
			);
			if !outside.is_usable() {
				break;
			}
		}
	}
	f.notify.notify_waiters();
}

/// `event_cancel`: cancels a scheduled Delayed Event identified by `(node,
/// topic, key)` (#1656).
pub async fn cancel(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	run: &aidash_domain::Run,
	input: Value,
) -> Result<Value> {
	let input: aidash_application::duties::tool::EventCancel =
		serde_json::from_value(input).map_err(|error| Error::Invalid(error.to_string()))?;
	let topic = input.topic.trim();
	if topic.is_empty() || topic.len() > events::MAX_TOPIC_BYTES {
		return Err(Error::Invalid(
			"event_cancel requires non-empty topic and key".into(),
		));
	}
	let key = events::normalize_event_key(Some(&input.key))?
		.ok_or_else(|| Error::Invalid("event_cancel requires non-empty topic and key".into()))?;
	let requested_node = input.node.as_deref().unwrap_or(run.node.as_str());
	let cancelled = with_caller_access(
		outside,
		&f.store,
		run,
		("cancel", "event_cancel"),
		async |access| {
			let tenant = access.identity.tenant.clone();
			let node = check_node_permission(access, requested_node, "node.use").await?;
			repository::cancel_delayed_event(&mut **access.tx, &tenant, &node, topic, &key).await
		},
	)
	.await?;
	Ok(json!({"cancelled": cancelled}))
}

/// Fires Delayed Events whose `deliver_at <= now` on the 15 s scheduler pass
/// (#1656). Returns how many events were fanned out into `duty_events`.
pub(super) async fn deliver_due_delayed(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	now: DateTime<Utc>,
) -> Result<usize> {
	const BATCH: u64 = 256;
	let mut after = None;
	let mut fired = 0;
	loop {
		let due = repository::due_delayed_events(outside, &f.store.pool, now, after, BATCH).await?;
		let last_page = due.len() < BATCH as usize;
		for item in due {
			after = Some((item.deliver_at, item.id));
			match fire_delayed_event(outside, f, &item.tenant, item.id, now).await {
				Ok(true) => fired += 1,
				Ok(false) => {}
				Err(error) => {
					tracing::warn!(%error, delayed = %item.id, "due delayed Duty event failed to fan out");
					outside.continue_after(error)?;
				}
			}
		}
		if last_page {
			break;
		}
	}
	Ok(fired)
}

async fn fire_delayed_event(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	delayed_id: Uuid,
	now: DateTime<Utc>,
) -> Result<bool> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let (fired, unreceived) = f
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			// Read first: the receiving Duties rank before the event (ADR 0256).
			let Some((node, topic, key)) =
				repository::delayed_event_address(&mut **tx, tenant, delayed_id).await?
			else {
				return Ok((false, false));
			};
			let subscribers =
				repository::topic_subscribers(&mut **tx, tenant, &node, &topic).await?;
			let receivers = repository::lock_receivers(&mut **tx, tenant, subscribers).await?;
			let Some(delayed) = repository::take_delayed_event(
				&mut **tx,
				tenant,
				(&node, &topic, &key),
				delayed_id,
				now,
			)
			.await?
			else {
				return Ok((false, false));
			};
			if !receivers.is_empty() {
				repository::lock_retained_quota_if_capped(&mut **tx, tenant).await?;
			}
			let delivered = repository::deliver_to(
				&mut **tx,
				tenant,
				receivers,
				&repository::TopicEvent {
					node: &delayed.node,
					topic: &delayed.topic,
					key: Some(&delayed.event_key),
					event_id: delayed.event_id,
					payload: &delayed.payload.0,
					source: EventSource::Delayed,
					received_at: delayed.deliver_at,
					storage: repository::StorageCheck::Unchecked,
				},
				&repository::EventCause {
					cause_task_id: delayed.cause_task_id,
					cause_duty_id: delayed.cause_duty_id,
					chain_depth: delayed.chain_depth,
				},
			)
			.await?;
			// The first copy takes the place of the pending one. More copies need
			// room: without it nothing is written, and the event stays pending
			// for a later pass.
			if delivered.recorded > 1 {
				repository::enforce_retained_total(&mut **tx, tenant).await?;
			}
			Ok((true, delivered.receivers == 0))
		})
		.await?;
	if unreceived {
		metrics::counter!("aidash_duty_unreceived_events_total", "source" => "delayed")
			.increment(1);
	}
	Ok(fired)
}

/// Queues the deliveries of a Duty's ended Task before its tick settles.
pub(super) async fn enqueue_completion(
	tx: &mut dyn TransactionExecutor,
	ended: &duty_repository::Ended,
	now: DateTime<Utc>,
) -> Result<()> {
	let tenant = &ended.tenant;
	let triggers = repository::triggers_on_completion(tx, tenant, ended.duty).await?;
	if triggers.is_empty() {
		return Ok(());
	}
	let cause = repository::resolve_cause(tx, tenant, ended.task).await?;
	let event_id = Uuid::now_v7();
	let payload =
		json!({"duty_id": ended.duty, "task_id": ended.task, "status": ended.status.as_str()});
	// One completion is one logical event; if a Duty holds multiple completion
	// triggers for the same source, keep only the trigger with the lowest id.
	let mut seen_duties = std::collections::BTreeSet::new();
	for (trigger, thread_id) in triggers {
		if !seen_duties.insert(trigger.duty_id) {
			continue;
		}
		repository::enqueue(
			tx,
			tenant,
			thread_id,
			trigger.duty_id,
			Some(trigger.id),
			EventSource::DutyCompleted,
			Some(event_id),
			now,
			payload.clone(),
			Some(&cause),
		)
		.await?;
	}
	Ok(())
}

/// Reports to the Duty what the Conductor reached with work it handed over, for
/// its Router to decide what follows (#1659 decision 1). The caller holds the
/// Duty's row.
pub(super) async fn enqueue_conductor_result(
	tx: &mut dyn TransactionExecutor,
	ended: &duty_repository::Ended,
	duty: &Duty,
	now: DateTime<Utc>,
) -> Result<()> {
	use crate::apps::workspaces::repositories::{duty_scripts, goals};
	let tenant = &ended.tenant;
	let cause = repository::resolve_cause(&mut *tx, tenant, ended.task).await?;
	let task = goals::task(&mut *tx, ended.task, false).await?;
	let key = duty_scripts::work_key(&mut *tx, tenant, ended.task).await?;
	let (result, error) = duty_scripts::outcome(&mut *tx, tenant, ended.task).await?;
	let payload = events::ConductorResult {
		task_id: ended.task,
		thread_id: task.thread_id,
		key: key.as_deref(),
		goal: task.goal.as_deref(),
		status: ended.status,
		result: result.as_deref(),
		error: error.as_deref(),
	}
	.payload();
	repository::enqueue(
		tx,
		tenant,
		duty.thread_id,
		duty.id,
		None,
		EventSource::ConductorResult,
		None,
		now,
		payload,
		Some(&cause),
	)
	.await
}

/// Brings a standing Duty what a team that names it reached (#1659, ADR 0266).
/// The caller holds the Duty's row.
pub(super) async fn enqueue_thread_result(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: &Duty,
	task: &aidash_domain::Task,
	status: aidash_domain::duties::TickStatus,
	cause: &repository::EventCause,
	now: DateTime<Utc>,
) -> Result<()> {
	let (result, error) =
		crate::apps::workspaces::repositories::duty_scripts::outcome(&mut *tx, tenant, task.id)
			.await?;
	let payload = events::ConductorResult {
		task_id: task.id,
		thread_id: task.thread_id,
		key: None,
		goal: task.goal.as_deref(),
		status,
		result: result.as_deref(),
		error: error.as_deref(),
	}
	.payload();
	repository::enqueue(
		tx,
		tenant,
		duty.thread_id,
		duty.id,
		None,
		EventSource::ThreadResult,
		None,
		now,
		payload,
		Some(cause),
	)
	.await
}

/// Marks the `duty_events` row whose started Task ended `Failed` as `failed`
/// (#1656 Section G).
pub(super) async fn mark_task_failed(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task_id: Uuid,
) -> Result<()> {
	repository::mark_task_failed(tx, tenant, task_id).await
}

/// Processes durable `pending` events in `duty_events` per Duty in `seq` order.
/// Returns whether any event was updated or processed.
pub(super) async fn deliver_pending(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	now: DateTime<Utc>,
) -> Result<bool> {
	const BATCH: u64 = 256;
	let mut after_seq = None;
	let mut delivered = 0;
	loop {
		let page =
			repository::pending_duties(outside, &f.store.pool, now, after_seq, BATCH).await?;
		let last_page = page.len() < BATCH as usize;
		for pending in page {
			after_seq = Some(pending.min_seq);
			match process_duty(outside, f, &pending.tenant, pending.duty_id, now).await {
				Ok(count) => delivered += count,
				Err(error) => {
					tracing::warn!(%error, duty = %pending.duty_id, "pending Duty event delivery will retry");
					outside.continue_after(error)?;
				}
			}
			if delivered >= BATCH as usize {
				return Ok(true);
			}
		}
		if last_page {
			return Ok(delivered > 0);
		}
	}
}

/// Gives each new wait of a document the events that were delivered while the document
/// was being applied (#1659). Whether one answered. A wait that fails stays behind, and
/// paging past it tries each at most once per pass.
pub(super) async fn catch_up_waits(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
) -> Result<bool> {
	const BATCH: u64 = 256;
	let mut answered = false;
	let mut after = None;
	loop {
		let page = repository::waits_behind(outside, &f.store.pool, after, BATCH).await?;
		let last_page = page.len() < BATCH as usize;
		for (tenant, duty, wait) in page {
			after = Some(wait);
			match catch_up_wait(outside, f, &tenant, duty, wait).await {
				Ok(woken) => answered |= woken,
				Err(error) => {
					tracing::warn!(%error, %wait, "a wait for a Duty's event could not be caught up");
					outside.continue_after(error)?;
				}
			}
		}
		if last_page {
			return Ok(answered);
		}
	}
}

enum CatchUp {
	Done(bool),
	Retry,
}

/// Compares `wait` once with events that were delivered while its document was being
/// applied, re-checking requester authority and event visibility before locking the
/// Duty row so live and catch-up paths share the same lock order and visibility fence.
async fn catch_up_wait(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	duty_id: Uuid,
	wait: Uuid,
) -> Result<bool> {
	use std::collections::{BTreeMap, BTreeSet};

	for _ in 0..3 {
		match with_requester_lease(outside, f, tenant, duty_id, async |lease, attempted| {
			let Some((wait_requester, after_seq)) =
				repository::behind_wait(lease.tx(), tenant, wait).await?
			else {
				return Ok(CatchUp::Done(false));
			};
			let Some(preview_duty) =
				duty_repository::load(lease.tx(), tenant, duty_id, false).await?
			else {
				return Ok(CatchUp::Done(false));
			};
			if !attempted.matches(&preview_duty) {
				return Ok(CatchUp::Retry);
			}
			let candidates = if preview_duty.halt.is_none()
				&& preview_duty.requester == wait_requester
			{
				repository::observed_events_after(lease.tx(), tenant, duty_id, after_seq).await?
			} else {
				Vec::new()
			};

			// Check Node and Thread permissions in strict rank order (Nodes <
			// AuthorizationThreads < Duties) before taking the Duty row lock.
			let mut event_nodes = BTreeMap::<Uuid, Option<String>>::new();
			let mut nodes = BTreeSet::<String>::new();
			for event in &candidates {
				if matches!(
					event.source,
					EventSource::Topic | EventSource::Delayed | EventSource::DataChange
				) {
					let node = match resolve_trigger(lease.tx(), tenant, &preview_duty, event)
						.await?
					{
						Some((
							TriggerKind::Topic { node, .. } | TriggerKind::DataChange { node, .. },
							_,
						)) => {
							nodes.insert(node.clone());
							Some(node)
						}
						_ => None,
					};
					event_nodes.insert(event.id, node);
				}
			}
			let mut readable_nodes = BTreeMap::<String, bool>::new();
			for node in nodes {
				let allowed = match check_node_permission(lease.access_mut(), &node, "node.read")
					.await
				{
					Ok(_) => true,
					Err(error) if super::duties::refused(&error) || requester_refused(&error) => {
						false
					}
					Err(error) => return Err(error),
				};
				readable_nodes.insert(node, allowed);
			}

			let mut threads = BTreeSet::<Uuid>::new();
			threads.insert(preview_duty.thread_id);
			let mut result_threads = BTreeMap::<Uuid, Option<Uuid>>::new();
			for event in &candidates {
				if event.source.is_work_result() {
					let thread: Option<Uuid> =
						serde_json::from_value(event.payload["thread_id"].clone()).ok();
					if let Some(thread) = thread {
						threads.insert(thread);
					}
					result_threads.insert(event.id, thread);
				}
			}
			let mut readable_threads = BTreeMap::<Uuid, bool>::new();
			for thread in threads {
				let allowed = match lease.access_mut().allowed(thread, "thread.read").await {
					Ok(allowed) => allowed,
					Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => false,
					Err(error) => return Err(error),
				};
				readable_threads.insert(thread, allowed);
			}
			let duty_readable = readable_threads
				.get(&preview_duty.thread_id)
				.copied()
				.unwrap_or(false);
			let mut allowed_events = BTreeMap::<Uuid, bool>::new();
			for event in &candidates {
				let allowed = if !duty_readable {
					false
				} else if event.source.is_work_result() {
					result_threads
						.get(&event.id)
						.copied()
						.flatten()
						.and_then(|thread| readable_threads.get(&thread).copied())
						.unwrap_or(false)
				} else if let Some(node) = event_nodes.get(&event.id) {
					node.as_deref()
						.and_then(|name| readable_nodes.get(name).copied())
						.unwrap_or(false)
				} else {
					true
				};
				allowed_events.insert(event.id, allowed);
			}

			let Some(duty) = duty_repository::load(lease.tx(), tenant, duty_id, true).await? else {
				return Ok(CatchUp::Done(false));
			};
			if !attempted.matches(&duty) {
				return Ok(CatchUp::Retry);
			}
			if duty.halt.is_some() || !duty_readable || duty.requester != wait_requester {
				repository::claim_wait_catch_up(lease.tx(), tenant, wait).await?;
				return Ok(CatchUp::Done(false));
			}
			let missed =
				repository::observed_events_after(lease.tx(), tenant, duty.id, after_seq).await?;
			if missed
				.iter()
				.any(|event| !allowed_events.contains_key(&event.id))
			{
				return Ok(CatchUp::Retry);
			}
			let Some(_) = repository::claim_wait_catch_up(lease.tx(), tenant, wait).await? else {
				return Ok(CatchUp::Done(false));
			};
			for event in missed {
				if allowed_events.get(&event.id).copied().unwrap_or(false)
					&& repository::answer_waits(lease.tx(), tenant, &event, Some(wait)).await?
				{
					return Ok(CatchUp::Done(true));
				}
			}
			Ok(CatchUp::Done(false))
		})
		.await?
		{
			RequesterOutcome::Ready(CatchUp::Done(woken)) => return Ok(woken),
			RequesterOutcome::Ready(CatchUp::Retry) => continue,
			RequesterOutcome::Gone => {
				let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
				f.store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						duty_repository::load(&mut *tx, tenant, duty_id, true).await?;
						repository::claim_wait_catch_up(&mut *tx, tenant, wait).await?;
						Ok(())
					})
					.await?;
				return Ok(false);
			}
			RequesterOutcome::Refused { attempted, .. } => {
				let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
				match f
					.store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						let Some(duty) =
							duty_repository::load(&mut *tx, tenant, duty_id, true).await?
						else {
							repository::claim_wait_catch_up(&mut *tx, tenant, wait).await?;
							return Ok(CatchUp::Done(false));
						};
						if !attempted.matches(&duty) {
							return Ok(CatchUp::Retry);
						}
						repository::claim_wait_catch_up(&mut *tx, tenant, wait).await?;
						Ok(CatchUp::Done(false))
					})
					.await?
				{
					CatchUp::Done(woken) => return Ok(woken),
					CatchUp::Retry => continue,
				}
			}
		}
	}
	Ok(false)
}

/// Whether a webhook sender should send an event again: it was not recorded
/// because something that may pass stopped it, such as a policy change racing
/// the start or an unavailable peer, which would otherwise answer 409 or 500.
/// A database outage already answers 503.
pub(crate) fn sender_retries(error: &Error) -> bool {
	(matches!(error, Error::Conflict(_)) || error.is_external()) && !super::duties::refused(error)
}

enum Recorded {
	Pending(DutyEvent),
	Repeat(DutyEvent),
	Gone,
}

enum HeadStep {
	ProcessedContinue,
	ProcessedHold,
	Continue,
	Hold,
	Done,
}

fn new_pending_event(
	duty_id: Uuid,
	trigger_id: Uuid,
	source: EventSource,
	received_at: DateTime<Utc>,
	payload: Value,
) -> DutyEvent {
	let id = Uuid::now_v7();
	DutyEvent {
		id,
		duty_id,
		trigger_id,
		seq: 0,
		source,
		topic: None,
		event_key: None,
		event_id: id,
		cause_task_id: None,
		cause_duty_id: None,
		chain_depth: 0,
		redelivered_from: None,
		attempts: 0,
		next_retry_at: None,
		received_at,
		payload,
		payload_visible: source.readable_on_arrival(),
		outcome: EventOutcome::Pending,
		reason: None,
		task_id: None,
		router: None,
	}
}

/// Records an incoming event as `pending` in `duty_events` under the Duty's
/// row lock, checking webhook replay deduplication before inserting.
async fn record_pending(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	trigger: &DutyTrigger,
	payload: Value,
	delivery: Option<&repository::Delivery>,
	cause: Option<&repository::EventCause>,
) -> Result<Recorded> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let mut event = new_pending_event(
		trigger.duty_id,
		trigger.id,
		EventSource::from_trigger_kind(&trigger.kind),
		Utc::now(),
		payload,
	);
	if let Some(cause) = cause {
		event.cause_task_id = cause.cause_task_id;
		event.cause_duty_id = cause.cause_duty_id;
		event.chain_depth = cause.chain_depth;
		// Decision 9: a Duty does not take events its own Tasks caused unless
		// the trigger opts in. The sender still gets a receipt that says so.
		if cause.cause_duty_id == Some(trigger.duty_id) && !trigger.allow_own_events {
			event.outcome = EventOutcome::Skipped;
			event.reason = Some(aidash_domain::duties::skip::OWN_EVENT.into());
		}
	}
	f.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let Some(duty) =
				duty_repository::load(&mut **tx, tenant, trigger.duty_id, true).await?
			else {
				return Ok(Recorded::Gone);
			};
			if let Some(delivery) = delivery
				&& let Some(first) =
					repository::delivered(&mut **tx, tenant, trigger.id, delivery).await?
			{
				return Ok(Recorded::Repeat(first));
			}
			let seq = repository::insert_event(
				&mut **tx,
				tenant,
				duty.thread_id,
				&event,
				None,
				repository::StorageCheck::Refuse,
			)
			.await?;
			event.seq = seq;
			if let Some(delivery) = delivery {
				repository::record_delivery(&mut **tx, tenant, &event, delivery).await?;
			}
			Ok(Recorded::Pending(event))
		})
		.await
}

/// Records one webhook or `node_event` durably first, commits under the
/// Duty's lock, then processes it in the same request so the sender learns the
/// decided outcome (or `pending` if processing hit a transient error).
async fn deliver(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	trigger: &DutyTrigger,
	payload: Value,
	delivery: Option<&repository::Delivery>,
	cause: Option<&repository::EventCause>,
) -> Result<DutyEvent> {
	let recorded =
		match record_pending(outside, f, tenant, trigger, payload, delivery, cause).await? {
			Recorded::Pending(event) => event,
			Recorded::Repeat(first) => return Ok(first),
			Recorded::Gone => return Err(Error::NotFound("duty not found".into())),
		};
	let (recorded, event) = async {
		if let Err(error) = process_duty(outside, f, tenant, trigger.duty_id, Utc::now()).await {
			tracing::warn!(
				%error,
				duty = %trigger.duty_id,
				event = %recorded.id,
				"recorded Duty event processing failed transiently; staying pending",
			);
			return Ok::<_, Error>((recorded.clone(), None));
		}
		let event = repository::event_by_id(outside, &f.store.pool, tenant, recorded.id).await?;
		Ok((recorded.clone(), event))
	}
	.await?;
	Ok(event.unwrap_or(recorded))
}

pub(crate) async fn process_duty(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	duty_id: Uuid,
	now: DateTime<Utc>,
) -> Result<usize> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let mut processed = 0;
	// Phase 1 (Section D): start from bookings; for each booked trigger of the
	// Duty, deliver its oldest due pending event (LIMIT 1) out of order.
	let booked_triggers = f
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			repository::booked_triggers_for_duty(&mut **tx, tenant, duty_id).await
		})
		.await?;
	for trigger_id in booked_triggers {
		let Some(event_id) = f
			.store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				repository::oldest_due_pending_for_trigger(
					&mut **tx, tenant, duty_id, trigger_id, now,
				)
				.await
			})
			.await?
		else {
			continue;
		};
		match deliver_if_booked(outside, f, tenant, duty_id, event_id).await {
			Ok(true) => processed += 1,
			Ok(false) => {}
			Err(error) => {
				let _ = reschedule_retry(outside, f, tenant, event_id, now).await;
				return Err(error);
			}
		}
	}
	// Phase 2 (Section C + Section D): advance strictly at the head (`seq` ASC).
	loop {
		let head = f
			.store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				repository::head_pending_event(&mut **tx, tenant, duty_id).await
			})
			.await?;
		let Some(head_id) = head else {
			break;
		};
		match advance_head_event(outside, f, tenant, duty_id, head_id, now).await {
			Ok(HeadStep::ProcessedContinue) => processed += 1,
			Ok(HeadStep::ProcessedHold) => {
				processed += 1;
				break;
			}
			Ok(HeadStep::Continue) => {}
			Ok(HeadStep::Hold) => {
				match skip_behind_held_head(outside, f, tenant, duty_id, now).await {
					Ok(skipped) => processed += skipped,
					Err(error) => {
						tracing::warn!(%error, duty = %duty_id, "skipping events behind a held Duty event will retry");
					}
				}
				break;
			}
			Ok(HeadStep::Done) => break,
			Err(error) => {
				let _ = reschedule_retry(outside, f, tenant, head_id, now).await;
				return Err(error);
			}
		}
	}
	Ok(processed)
}

/// Decision 22 of #1656: while an `all` or `latest_per_key` event at the head
/// waits for a paused, stopped, busy or over-Budget Duty, the `skip` events
/// queued behind it are still skipped at once with their reason, as before the
/// intake. Order is kept only among waiting events. The sweep never starts a
/// Task, leaves a booked trigger's event to its booking, and does nothing for a
/// Duty with a Router, which takes every event in order (decision 19).
async fn skip_behind_held_head(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	duty_id: Uuid,
	now: DateTime<Utc>,
) -> Result<usize> {
	const BATCH: u64 = 256;
	let result = with_requester_lease(outside, f, tenant, duty_id, async |lease, _| {
		let Some(duty) = duty_repository::load(lease.tx(), tenant, duty_id, true).await? else {
			return Ok(0);
		};
		if duty.definition.router_program().is_some() {
			return Ok(0);
		}
		// The same checks, in the same order, as the head path.
		let reason = if duty.halt.is_some() {
			format!("the Duty is {}", duty.status())
		} else if duty_repository::running(lease.tx(), tenant, duty.id).await? {
			aidash_domain::duties::skip::OVERLAP.to_owned()
		} else if let Some(reason) = super::duties::budget_skip(lease, tenant, &duty, now).await? {
			reason
		} else {
			return Ok(0);
		};
		let mut skipping: Vec<Uuid> = repository::triggers(lease.tx(), tenant, duty.id)
			.await?
			.into_iter()
			.filter(|trigger| trigger.while_busy == WhileBusy::Skip)
			.map(|trigger| trigger.id)
			.collect();
		let watcher_skips = duty
			.definition
			.watcher
			.as_ref()
			.map_or(WhileBusy::Skip, |watcher| watcher.while_busy)
			== WhileBusy::Skip;
		if watcher_skips {
			// Watcher events name the Duty itself as their trigger.
			skipping.push(duty.id);
		}
		let ids = repository::due_pending_for_triggers(
			lease.tx(),
			tenant,
			duty.id,
			&skipping,
			now,
			BATCH,
		)
		.await?;
		let mut skipped = 0;
		for id in ids {
			let Some(mut event) = repository::lock_pending_event(lease.tx(), tenant, id).await?
			else {
				continue;
			};
			if repository::has_booking(lease.tx(), tenant, event.trigger_id).await? {
				continue;
			}
			event.outcome = EventOutcome::Skipped;
			event.reason = Some(if event.chain_depth > events::MAX_CHAIN_DEPTH {
				aidash_domain::duties::skip::CHAIN_TOO_DEEP.to_owned()
			} else {
				reason.clone()
			});
			repository::update_event(lease.tx(), tenant, &event, None).await?;
			if event.payload_visible
				&& duty.halt.is_none()
				&& lease
					.access_mut()
					.allowed(duty.thread_id, "thread.read")
					.await?
			{
				repository::fanout_observation(lease.tx(), tenant, &event).await?;
			}
			skipped += 1;
		}
		Ok(skipped)
	})
	.await?;
	match result {
		RequesterOutcome::Ready(skipped) => Ok(skipped),
		// The head path settles a Duty that is gone or whose Requester lost access.
		RequesterOutcome::Gone | RequesterOutcome::Refused { .. } => Ok(0),
	}
}

async fn reschedule_retry(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	event_id: Uuid,
	now: DateTime<Utc>,
) -> Result<()> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	f.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			repository::reschedule_retry(&mut **tx, tenant, event_id, now).await
		})
		.await
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RequesterSnapshot {
	requester: String,
	credential_id: Uuid,
	thread_id: Uuid,
}

impl RequesterSnapshot {
	fn of(duty: &Duty) -> Self {
		Self {
			requester: duty.requester.clone(),
			credential_id: duty.credential_id,
			thread_id: duty.thread_id,
		}
	}

	fn matches(&self, duty: &Duty) -> bool {
		self.requester == duty.requester
			&& self.credential_id == duty.credential_id
			&& self.thread_id == duty.thread_id
	}
}

enum RequesterOutcome<T> {
	Ready(T),
	Gone,
	Refused {
		reason: String,
		attempted: RequesterSnapshot,
	},
}

async fn with_requester_lease<T>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	duty_id: Uuid,
	work: impl for<'l, 's, 'r> AsyncFnOnce(&'l mut Lease<'s>, &'r RequesterSnapshot) -> Result<T>,
) -> Result<RequesterOutcome<T>> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let Some(duty) = f
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			duty_repository::load(&mut **tx, tenant, duty_id, false).await
		})
		.await?
	else {
		return Ok(RequesterOutcome::Gone);
	};
	let attempted = RequesterSnapshot::of(&duty);
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: attempted.credential_id,
		tenant: tenant.to_owned(),
		subject: attempted.requester.clone(),
	};
	let mut authorized = false;
	match Access::scoped(outside, &f.store, &identity, async |access| {
		authorized = true;
		let mut lease = Lease::from_borrowed(access);
		work(&mut lease, &attempted).await
	})
	.await
	{
		Ok(value) => Ok(RequesterOutcome::Ready(value)),
		Err(error) if !authorized && requester_refused(&error) => Ok(RequesterOutcome::Refused {
			reason: "the Requester lost access".into(),
			attempted,
		}),
		Err(error) => Err(error),
	}
}

async fn resolve_trigger(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: &Duty,
	event: &DutyEvent,
) -> Result<Option<(TriggerKind, WhileBusy)>> {
	// What the Conductor reached waits for a paused Duty rather than get lost.
	if event.source == EventSource::ConductorResult {
		return Ok(Some((TriggerKind::ConductorResult, WhileBusy::All)));
	}
	if event.source == EventSource::ThreadResult {
		return Ok(Some((TriggerKind::ThreadResult, WhileBusy::All)));
	}
	if event.source == EventSource::Watcher || event.trigger_id == duty.id {
		let while_busy = duty
			.definition
			.watcher
			.as_ref()
			.map_or(WhileBusy::Skip, |watcher| watcher.while_busy);
		return Ok(Some((TriggerKind::Watcher, while_busy)));
	}
	Ok(repository::trigger_for(tx, tenant, event.trigger_id)
		.await?
		.filter(|trigger| trigger.duty_id == duty.id && event.duty_id == duty.id)
		.map(|trigger| (trigger.kind, trigger.while_busy)))
}

enum PayloadVisibility {
	Visible,
	Filtered(String),
	Refused(String),
}

/// Checks Section B `node.read` visibility before handover on `topic`,
/// `delayed`, or `data_change` events, and evaluates optional `filter_json`
/// against the referenced record version for `data_change` events. A
/// work result is handed over only while the Requester may read the
/// Thread that reached it: a Duty may have changed hands since. Only a
/// definite refusal marks the row `failed`; transient errors propagate so the
/// event stays `pending` and retries.
async fn ensure_payload_visible(
	lease: &mut Lease<'_>,
	kind: &TriggerKind,
	event: &mut DutyEvent,
	result_readable: bool,
) -> Result<PayloadVisibility> {
	if event.source.is_work_result() && !result_readable {
		return Ok(PayloadVisibility::Refused(
			aidash_domain::duties::skip::RESULT_UNREADABLE.into(),
		));
	}
	if matches!(event.source, EventSource::Topic | EventSource::Delayed) && !event.payload_visible {
		let TriggerKind::Topic { node, .. } = kind else {
			return Ok(PayloadVisibility::Refused(
				"topic or delayed event has no topic trigger".into(),
			));
		};
		match check_node_permission(lease.access_mut(), node, "node.read").await {
			Ok(_) => {
				event.payload_visible = true;
			}
			Err(error) if super::duties::refused(&error) || requester_refused(&error) => {
				return Ok(PayloadVisibility::Refused(error.to_string()));
			}
			Err(error) => return Err(error),
		}
	} else if event.source == EventSource::DataChange && !event.payload_visible {
		let TriggerKind::DataChange { node, filter, .. } = kind else {
			return Ok(PayloadVisibility::Refused(
				"data_change event has no data_change trigger".into(),
			));
		};
		match check_node_permission(lease.access_mut(), node, "node.read").await {
			Ok(_) => {
				event.payload_visible = true;
			}
			Err(error) if super::duties::refused(&error) || requester_refused(&error) => {
				return Ok(PayloadVisibility::Refused(error.to_string()));
			}
			Err(error) => return Err(error),
		}
		if let Some(expr) = filter {
			use crate::apps::collections::models::RecordVersionRow;
			let tenant = lease.access_mut().identity.tenant.clone();
			let Some(collection_id) = event
				.payload
				.get("collection_id")
				.and_then(Value::as_str)
				.and_then(|s| Uuid::parse_str(s).ok())
			else {
				return Ok(PayloadVisibility::Refused(
					"data_change event is missing collection_id".into(),
				));
			};
			let Some(record_id) = event
				.payload
				.get("record_id")
				.and_then(Value::as_str)
				.and_then(|s| Uuid::parse_str(s).ok())
			else {
				return Ok(PayloadVisibility::Refused(
					"data_change event is missing record_id".into(),
				));
			};
			let Some(version) = event.payload.get("version").and_then(Value::as_i64) else {
				return Ok(PayloadVisibility::Refused(
					"data_change event is missing version".into(),
				));
			};
			let row = RecordVersionRow::objects()
				.filter(RecordVersionRow::field_tenant().eq(tenant))
				.filter(RecordVersionRow::field_node().eq(node.clone()))
				.filter(RecordVersionRow::field_collection_id().eq(collection_id))
				.filter(RecordVersionRow::field_record_id().eq(record_id))
				.filter(RecordVersionRow::field_version().eq(version))
				.limit(1)
				.all_with_executor(lease.tx())
				.await
				.map_err(|e| Error::from(reinhardt::core::exception::Error::from(e)))?
				.pop();
			let Some(row) = row else {
				return Ok(PayloadVisibility::Refused(
					"record version is no longer available for filter evaluation".into(),
				));
			};
			if !aidash_domain::collections::matches_filter(&row.data.0, expr) {
				return Ok(PayloadVisibility::Filtered(
					"event did not match data_change trigger filter".into(),
				));
			}
		}
	}
	Ok(PayloadVisibility::Visible)
}

async fn deliver_if_booked(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	duty_id: Uuid,
	event_id: Uuid,
) -> Result<bool> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let has_booking = f
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let Some(event) = repository::lock_pending_event(&mut **tx, tenant, event_id).await?
			else {
				return Ok(false);
			};
			repository::has_booking(&mut **tx, tenant, event.trigger_id).await
		})
		.await?;
	if !has_booking {
		return Ok(false);
	}
	match with_requester_lease(outside, f, tenant, duty_id, async |lease, _| {
		let Some(duty) = duty_repository::load(lease.tx(), tenant, duty_id, true).await? else {
			return Ok(false);
		};
		let Some(mut event) = repository::lock_pending_event(lease.tx(), tenant, event_id).await?
		else {
			return Ok(false);
		};
		let Some((kind, _)) = resolve_trigger(lease.tx(), tenant, &duty, &event).await? else {
			return Ok(false);
		};
		if !repository::has_booking(lease.tx(), tenant, event.trigger_id).await? {
			return Ok(false);
		}
		match ensure_payload_visible(lease, &kind, &mut event, false).await? {
			PayloadVisibility::Visible => {}
			PayloadVisibility::Filtered(reason) => {
				event.outcome = EventOutcome::Filtered;
				event.reason = Some(reason);
				repository::update_event(lease.tx(), tenant, &event, None).await?;
				return Ok(true);
			}
			PayloadVisibility::Refused(reason) => {
				event.outcome = EventOutcome::Failed;
				event.reason = Some(reason);
				repository::update_event(lease.tx(), tenant, &event, None).await?;
				return Ok(true);
			}
		}
		let Some((task, booked)) =
			repository::take_booking(lease.tx(), tenant, event.trigger_id).await?
		else {
			return Ok(false);
		};
		event.outcome = EventOutcome::Delivered;
		event.task_id = Some(task);
		repository::update_event(lease.tx(), tenant, &event, Some(booked)).await?;
		if event.payload_visible
			&& duty.halt.is_none()
			&& lease
				.access_mut()
				.allowed(duty.thread_id, "thread.read")
				.await?
		{
			repository::fanout_observation(lease.tx(), tenant, &event).await?;
		}
		repository::wake(lease.tx(), booked, event.id).await?;
		Ok(true)
	})
	.await
	{
		Ok(RequesterOutcome::Ready(value)) => Ok(value),
		Ok(RequesterOutcome::Gone) => Ok(false),
		Ok(RequesterOutcome::Refused { reason, attempted }) => {
			let step = mark_pending_outcome(
				outside,
				f,
				tenant,
				duty_id,
				event_id,
				EventOutcome::Skipped,
				Some(reason),
				Some(&attempted),
			)
			.await?;
			Ok(matches!(step, HeadStep::ProcessedContinue))
		}
		Err(error) if super::duties::refused(&error) => {
			mark_pending_outcome(
				outside,
				f,
				tenant,
				duty_id,
				event_id,
				EventOutcome::Failed,
				Some(super::duties::recorded_reason(&error)),
				None,
			)
			.await?;
			Ok(true)
		}
		Err(error) => Err(error),
	}
}

async fn advance_head_event(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	duty_id: Uuid,
	event_id: Uuid,
	now: DateTime<Utc>,
) -> Result<HeadStep> {
	match with_requester_lease(outside, f, tenant, duty_id, async |lease, _| {
		let readable = result_readable(lease.access_mut(), event_id).await?;
		let Some(duty) = duty_repository::load(lease.tx(), tenant, duty_id, true).await? else {
			return Ok(HeadStep::Done);
		};
		let Some(mut event) = repository::lock_pending_event(lease.tx(), tenant, event_id).await?
		else {
			return Ok(HeadStep::Continue);
		};
		if event.chain_depth > events::MAX_CHAIN_DEPTH {
			event.outcome = EventOutcome::Skipped;
			event.reason = Some(aidash_domain::duties::skip::CHAIN_TOO_DEEP.into());
			repository::update_event(lease.tx(), tenant, &event, None).await?;
			return Ok(HeadStep::ProcessedContinue);
		}
		// Its Thread ended, so nothing it could start is wanted any more.
		if duty.halt == Some(Halt::ThreadEnded)
			|| duty_seats::is_over(lease.tx(), tenant, duty.id).await?
		{
			event.outcome = EventOutcome::Skipped;
			event.reason = Some(aidash_domain::duties::skip::THREAD_ENDED.into());
			repository::update_event(lease.tx(), tenant, &event, None).await?;
			return Ok(HeadStep::ProcessedContinue);
		}
		use aidash_domain::duties::delivery::{Delivery, subscription};
		let trigger = resolve_trigger(lease.tx(), tenant, &duty, &event).await?;
		let hold_when_blocked =
			match subscription(event.outcome, trigger.as_ref().map(|(_, policy)| *policy)) {
				Delivery::Cancelled => {
					event.outcome = EventOutcome::Skipped;
					event.reason = Some(aidash_domain::duties::skip::TRIGGER_REMOVED.into());
					repository::update_event(lease.tx(), tenant, &event, None).await?;
					return Ok(HeadStep::ProcessedContinue);
				}
				Delivery::Duplicate => return Ok(HeadStep::Continue),
				Delivery::Dispatch { hold_when_blocked } => hold_when_blocked,
			};
		let (kind, while_busy) = trigger.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		// Section C: enforce latest_per_key under the Duty's lock when an
		// event reaches head and before the Router sees it.
		if while_busy == WhileBusy::LatestPerKey
			&& let Some(key) = event.event_key.as_deref()
			&& let Some(newer_id) = repository::latest_superseder(
				lease.tx(),
				tenant,
				duty.id,
				event.trigger_id,
				key,
				event.seq,
			)
			.await?
		{
			event.outcome = EventOutcome::Superseded;
			event.reason = Some(format!("superseded by {newer_id}"));
			repository::update_event(lease.tx(), tenant, &event, None).await?;
			return Ok(HeadStep::ProcessedContinue);
		}
		if event.next_retry_at.is_some_and(|retry_at| retry_at > now) {
			return Ok(HeadStep::Hold);
		}
		let mut run = None;
		if repository::has_booking(lease.tx(), tenant, event.trigger_id).await? {
			match ensure_payload_visible(lease, &kind, &mut event, readable).await? {
				PayloadVisibility::Visible => {}
				PayloadVisibility::Filtered(reason) => {
					event.outcome = EventOutcome::Filtered;
					event.reason = Some(reason);
					repository::update_event(lease.tx(), tenant, &event, None).await?;
					return Ok(HeadStep::ProcessedContinue);
				}
				PayloadVisibility::Refused(reason) => {
					event.outcome = EventOutcome::Failed;
					event.reason = Some(reason);
					repository::update_event(lease.tx(), tenant, &event, None).await?;
					return Ok(HeadStep::ProcessedContinue);
				}
			}
			if let Some((task, booked)) =
				repository::take_booking(lease.tx(), tenant, event.trigger_id).await?
			{
				event.outcome = EventOutcome::Delivered;
				event.task_id = Some(task);
				run = Some(booked);
			}
		}
		let mut next_step = HeadStep::ProcessedContinue;
		if run.is_none() {
			repository::lock_open_waits(lease.tx(), tenant, duty.id).await?;
			// Only a Router acts on the Conductor's result: the Duty's own work
			// started for it would report again, without end (#1659).
			if event.source == EventSource::ConductorResult
				&& duty.definition.router_program().is_none()
			{
				event.outcome = EventOutcome::Skipped;
				event.reason = Some(aidash_domain::duties::skip::RESULT_WITHOUT_ROUTER.into());
			// Section D (1): halted
			} else if duty.halt.is_some() {
				if hold_when_blocked {
					return Ok(HeadStep::Hold);
				}
				event.outcome = EventOutcome::Skipped;
				event.reason = Some(format!("the Duty is {}", duty.status()));
			// Section D (2): Router (one at a time)
			} else if let Some(router) = duty.definition.router_program() {
				if repository::has_routing_event(lease.tx(), tenant, duty.id).await? {
					return Ok(HeadStep::Hold);
				}
				if hold_when_blocked
					&& super::duties::budget_skip(lease, tenant, &duty, now)
						.await?
						.is_some()
				{
					return Ok(HeadStep::Hold);
				}
				match ensure_payload_visible(lease, &kind, &mut event, readable).await? {
					PayloadVisibility::Visible => {}
					PayloadVisibility::Filtered(reason) => {
						event.outcome = EventOutcome::Filtered;
						event.reason = Some(reason);
						repository::update_event(lease.tx(), tenant, &event, None).await?;
						return Ok(HeadStep::ProcessedContinue);
					}
					PayloadVisibility::Refused(reason) => {
						event.outcome = EventOutcome::Failed;
						event.reason = Some(reason);
						repository::update_event(lease.tx(), tenant, &event, None).await?;
						return Ok(HeadStep::ProcessedContinue);
					}
				}
				event.outcome = EventOutcome::Routing;
				super::duty_scripts::route(f, lease, &duty, router, (&kind, &event), now).await?;
				next_step = HeadStep::ProcessedHold;
			// Section D (3): busy
			} else if duty_repository::running(lease.tx(), tenant, duty.id).await? {
				if hold_when_blocked {
					return Ok(HeadStep::Hold);
				}
				event.outcome = EventOutcome::Skipped;
				event.reason = Some(aidash_domain::duties::skip::OVERLAP.into());
			// Section D (4): Budget
			} else if let Some(reason) =
				super::duties::budget_skip(lease, tenant, &duty, now).await?
			{
				if hold_when_blocked {
					return Ok(HeadStep::Hold);
				}
				event.outcome = EventOutcome::Skipped;
				event.reason = Some(reason);
			// Section D (5): start Task
			} else {
				match ensure_payload_visible(lease, &kind, &mut event, readable).await? {
					PayloadVisibility::Visible => {}
					PayloadVisibility::Filtered(reason) => {
						event.outcome = EventOutcome::Filtered;
						event.reason = Some(reason);
						repository::update_event(lease.tx(), tenant, &event, None).await?;
						return Ok(HeadStep::ProcessedContinue);
					}
					PayloadVisibility::Refused(reason) => {
						event.outcome = EventOutcome::Failed;
						event.reason = Some(reason);
						repository::update_event(lease.tx(), tenant, &event, None).await?;
						return Ok(HeadStep::ProcessedContinue);
					}
				}
				let description =
					events::event_task_description(&duty.definition.mission, &event, &kind, None);
				let title = duty.definition.title.clone();
				let task = start_with(
					f,
					lease,
					&duty,
					(now, ""),
					(title, description),
					Work::Target,
				)
				.await?;
				event.outcome = EventOutcome::Started;
				event.task_id = Some(task);
				duty_repository::insert_tick(
					lease.tx(),
					tenant,
					duty.thread_id,
					&Tick {
						id: Uuid::new_v4(),
						duty_id: duty.id,
						scheduled_at: now,
						recorded_at: now,
						status: TickStatus::Started,
						reason: Some(format!("event: {}", kind.as_str())),
						task_id: Some(task),
						started_by: None,
						conductor: duty.definition.conductor,
					},
				)
				.await?;
			}
		}
		repository::update_event(lease.tx(), tenant, &event, run).await?;
		if event.payload_visible
			&& readable
			&& duty.halt.is_none()
			&& lease
				.access_mut()
				.allowed(duty.thread_id, "thread.read")
				.await?
		{
			repository::fanout_observation(lease.tx(), tenant, &event).await?;
		}
		if let Some(run) = run {
			repository::wake(lease.tx(), run, event.id).await?;
		}
		Ok(next_step)
	})
	.await
	{
		Ok(RequesterOutcome::Ready(step)) => Ok(step),
		Ok(RequesterOutcome::Gone) => Ok(HeadStep::Done),
		Ok(RequesterOutcome::Refused { reason, attempted }) => {
			mark_pending_outcome(
				outside,
				f,
				tenant,
				duty_id,
				event_id,
				EventOutcome::Skipped,
				Some(reason),
				Some(&attempted),
			)
			.await
		}
		// A definite refusal is a failed event with its reason, never retried.
		Err(error) if super::duties::refused(&error) => {
			mark_pending_outcome(
				outside,
				f,
				tenant,
				duty_id,
				event_id,
				EventOutcome::Failed,
				Some(super::duties::recorded_reason(&error)),
				None,
			)
			.await
		}
		Err(error) => Err(error),
	}
}

#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
async fn mark_pending_outcome(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	duty_id: Uuid,
	event_id: Uuid,
	outcome: EventOutcome,
	reason: Option<String>,
	expected: Option<&RequesterSnapshot>,
) -> Result<HeadStep> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	f.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let Some(duty) = duty_repository::load(&mut **tx, tenant, duty_id, true).await? else {
				return Ok(HeadStep::Done);
			};
			if let Some(expected) = expected
				&& !expected.matches(&duty)
			{
				return Ok(HeadStep::Hold);
			}
			let Some(mut event) =
				repository::lock_pending_event(&mut **tx, tenant, event_id).await?
			else {
				return Ok(HeadStep::Continue);
			};
			event.outcome = outcome;
			event.reason = reason;
			event.task_id = None;
			repository::update_event(&mut **tx, tenant, &event, None).await?;
			Ok(HeadStep::ProcessedContinue)
		})
		.await
}

/// Books the next event of a trigger for the Run's Task (#1011, decision B):
/// that event wakes this Run instead of starting a new Task. A team member
/// books for the Conductor of its Card, which that event wakes (ADR 0176). Only a trigger of
/// a Duty of the person at the root of the Run's chain may be booked, in that
/// person's Tenant; a federated Run books none.
pub async fn book(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	run: &aidash_domain::Run,
	trigger: Uuid,
) -> Result<Value> {
	if !run.is_local(store.deployment.as_str()) {
		return Err(Error::Invalid(
			"a Run that arrived through Federation cannot book Duty events".into(),
		));
	}
	let Some((tenant, found, _)) = repository::locate(outside, &store.pool, trigger).await? else {
		return Err(Error::NotFound("trigger not found".into()));
	};
	with_caller_access(outside, store, run, ("book", "task_wait"), async |access| {
		if tenant != access.identity.tenant {
			return Err(Error::NotFound("trigger not found".into()));
		}
		let person = access.identity.subject.clone();
		let tx = &mut **access.tx;
		// Takeover locks the Duty before it clears the old Requester's bookings.
		let duty = duty_repository::load(&mut *tx, &tenant, found.duty_id, true)
			.await?
			.filter(|duty| duty.requester == person)
			.ok_or_else(|| Error::NotFound("trigger not found".into()))?;
		let (task, wake) =
			repository::waking_run(&mut *tx, run.thread_id, run.task_id, run.id).await?;
		repository::book(
			&mut *tx,
			&tenant,
			duty.thread_id,
			trigger,
			task,
			wake,
			Utc::now(),
		)
		.await
	})
	.await?;
	Ok(json!({"booked": trigger}))
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_capability::webhook::signature_valid;
	use hmac::{Hmac, Mac};
	use rstest::rstest;

	fn sign(secret: &str, body: &[u8]) -> String {
		let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
		mac.update(body);
		format!("sha256={}", hex(&mac.finalize().into_bytes()))
	}

	/// Only a refused credential or a Requester who left counts as lost
	/// access; anything that may pass is returned for the sender to retry
	/// (#1011).
	#[rstest]
	#[case(Error::Unauthorized, true)]
	#[case(
		Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted),
		true
	)]
	#[case(Error::AccountSuspended { epoch: 1 }, true)]
	#[case(Error::PolicyBusy { retry_after: 1 }, false)]
	#[case(Error::Database(sqlx::Error::PoolTimedOut), false)]
	#[case(Error::Conflict("authorization revision changed".into()), false)]
	fn only_an_authorization_refusal_is_lost_access(#[case] error: Error, #[case] lost: bool) {
		assert_eq!(requester_refused(&error), lost, "{error:?}");
	}

	/// A start that may pass answers 503; a definite refusal does not.
	#[rstest]
	#[case(Error::Conflict("authorization revision changed".into()), true)]
	#[case(
		Error::upstream(
			aidash_application::upstream::Service::Federation,
			"call peer",
			"peer unavailable"
		),
		true
	)]
	#[case(Error::Conflict("RUNTIME_UNAVAILABLE: no isolated runner configured".into()), false)]
	#[case(Error::NotFound("webhook not found".into()), false)]
	#[case(Error::Invalid("payload".into()), false)]
	fn a_start_that_may_pass_asks_the_sender_to_retry(#[case] error: Error, #[case] retry: bool) {
		assert_eq!(sender_retries(&error), retry, "{error:?}");
	}

	/// The same body is the same delivery whatever id it names; an id past
	/// its limit, or blank, is not kept (#1011).
	#[rstest]
	fn a_delivery_is_its_bodys_digest_and_the_id_the_sender_named() {
		let first = delivery(b"{}", Some(" d-1 "));
		assert_eq!(first.digest, hex(&<Sha256 as sha2::Digest>::digest(b"{}")));
		assert_eq!(first.digest.len(), 64);
		assert_eq!(first.id.as_deref(), Some("d-1"));
		assert_eq!(delivery(b"{}", Some("d-2")).digest, first.digest);
		assert_ne!(delivery(b"[]", Some("d-1")).digest, first.digest);
		assert_eq!(delivery(b"{}", Some("  ")).id, None);
		assert_eq!(delivery(b"{}", Some(&"x".repeat(257))).id, None);
	}

	#[rstest]
	fn only_the_bodys_hmac_under_the_secret_is_accepted() {
		let body = br#"{"conclusion":"success"}"#;
		let signed = sign("secret", body);
		assert!(signature_valid("secret", body, Some(&signed)));
		assert!(!signature_valid("other", body, Some(&signed)));
		assert!(!signature_valid("secret", b"tampered", Some(&signed)));
		assert!(!signature_valid("secret", body, Some("sha256=zz")));
		assert!(!signature_valid(
			"secret",
			body,
			Some(signed.trim_start_matches("sha256="))
		));
		assert!(!signature_valid("secret", body, None));
	}
}
