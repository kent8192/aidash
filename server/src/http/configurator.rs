//! The Tenant Configurator (ADR 0292): the sessions of a Tenant, and a turn as a stream or as one
//! answer. A turn has a task of its own, so it goes on when the reader leaves.
use super::*;
use crate::{
	database::provider_io::try_isolated_root,
	worker::{is_issued, origins},
};
use aidash_application::{
	self as app,
	configurator::{
		Configurator, ConfiguratorEvent, ConfiguratorMessage, ConfiguratorModels,
		ConfiguratorProgressSink, EngineCall, ModelChoice, NewPrompt, NewSession, TurnPayer,
		admit_call,
	},
	model_calls::PlanRetry,
	ports::{InferenceProgressSink, ModelProvider},
	provider_access::{
		Access, Context, CredentialAccess, Inference, KeylessAccess, ProviderAccess, Source,
	},
	registry::Subscription,
};
use aidash_capability::workspace_secret::SecretSubject;
use aidash_domain::{
	ForbiddenReason, TenantId,
	ids::ConnectionId,
	model::ModelConfig,
	projection::CacheScope,
	provider::{ModelRequest, ModelResponse},
};
use aidash_integrations::plugin_trial::IsolatedPluginTrialHost;
use async_trait::async_trait;
use futures_util::{Stream, StreamExt, stream};
use hyper::body::Frame;
use std::{convert::Infallible, sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

/// A prompt that is refused is an ordinary HTTP error. After this long without one, the stream
/// opens, so that a reader sees that its prompt was taken.
const REFUSAL_WAIT: Duration = Duration::from_secs(3);
const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// The credentials of a turn, looked at again whenever a request leaves.
struct TurnAccess {
	store: Store,
	call: EngineCall,
}

fn refused() -> app::Error {
	app::Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged)
}

impl TurnAccess {
	async fn admit(
		&self,
		outside: &mut OutsideTx,
		context: &Context,
		endpoint: &str,
	) -> app::Result<()> {
		let EngineCall {
			tenant_id, person, ..
		} = self.call;
		if context.tenant_id != tenant_id || context.workspace_id.is_some() || context.run.is_some()
		{
			return Err(refused());
		}
		let host = reqwest::Url::parse(endpoint)
			.ok()
			.and_then(|url| url.host_str().map(str::to_owned))
			.ok_or_else(refused)?;
		let connection = match &self.call.payer {
			TurnPayer::Connection { id, destination } if *destination == host => Some(*id),
			TurnPayer::Connection { .. } => return Err(refused()),
			_ => None,
		};
		self.store
			.read_tenant(outside, tenant_id, move |state, _| {
				admit_call(state, person, connection.map(|id| (id, host.as_str())))
			})
			.await
	}

	/// The broker that keeps a key which this process may not read.
	fn broker(&self, source: &Source) -> Option<&CredentialAccess> {
		self.store.configurator_broker.as_deref().filter(|_| {
			matches!(self.call.payer, TurnPayer::Connection { .. }) && is_issued(source)
		})
	}

	fn keyless(&self) -> app::Result<KeylessAccess> {
		#[cfg(test)]
		if let Some(permitted) = &self.store.keyless {
			return Ok(permitted.clone());
		}
		origins()
	}

	/// The Connection that pays, and the provider whose key it has.
	fn connection<'a>(&self, source: &'a Source) -> app::Result<(ConnectionId, &'a str)> {
		match (source, &self.call.payer) {
			(Source::Tenant { provider }, TurnPayer::Connection { id, .. }) => Ok((*id, provider)),
			_ => Err(refused()),
		}
	}
}

#[async_trait]
impl ProviderAccess for TurnAccess {
	async fn check(
		&self,
		outside: &mut OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> app::Result<()> {
		self.admit(outside, context, endpoint).await?;
		if let Some(broker) = self.broker(source) {
			return broker.check(outside, context, endpoint, source).await;
		}
		if matches!(self.call.payer, TurnPayer::Nobody) {
			return self
				.keyless()?
				.check(outside, context, endpoint, source)
				.await;
		}
		if matches!(self.call.payer, TurnPayer::Deployment) {
			return self
				.store
				.lent_key(outside, context.tenant_id, endpoint)
				.await
				.map(|_| ());
		}
		self.connection(source).map(|_| ())
	}

	async fn resolve(
		&self,
		outside: &mut OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> app::Result<Access> {
		self.admit(outside, context, endpoint).await?;
		if let Some(broker) = self.broker(source) {
			return broker.resolve(outside, context, endpoint, source).await;
		}
		if matches!(self.call.payer, TurnPayer::Nobody) {
			return self
				.keyless()?
				.resolve(outside, context, endpoint, source)
				.await;
		}
		if matches!(self.call.payer, TurnPayer::Deployment) {
			let bearer = self
				.store
				.lent_key(outside, context.tenant_id, endpoint)
				.await?;
			return Ok(Access::direct(endpoint.to_owned(), bearer));
		}
		let (id, provider) = self.connection(source)?;
		let turn = aidash_integrations::inference::turn_subject(context)?;
		identity::model_access(
			&self.store,
			outside,
			context.tenant_id,
			id,
			provider,
			endpoint,
			SecretSubject::Configurator(turn),
		)
		.await
	}
}

/// Names the session in each of its calls, so that the provider finds what it has cached for it.
struct InSession {
	provider: Arc<dyn ModelProvider>,
	scope: CacheScope,
	session: Uuid,
}

#[async_trait]
impl ModelProvider for InSession {
	async fn infer(
		&self,
		outside: &mut OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> app::Result<ModelResponse> {
		self.infer_attempt(outside, request, progress, &mut PlanRetry::default())
			.await
	}

	async fn admit(&self, outside: &mut OutsideTx, retry: &mut PlanRetry) -> app::Result<()> {
		self.provider.admit(outside, retry).await
	}

	async fn infer_attempt(
		&self,
		outside: &mut OutsideTx,
		mut request: ModelRequest,
		progress: &dyn InferenceProgressSink,
		retry: &mut PlanRetry,
	) -> app::Result<ModelResponse> {
		request.cache_scope = Some(self.scope.clone());
		request.routing_run = Some(self.session);
		self.provider
			.infer_attempt(outside, request, progress, retry)
			.await
	}
}

struct Models {
	store: Store,
}

#[async_trait]
impl ConfiguratorModels for Models {
	async fn bind(
		&self,
		outside: &mut OutsideTx,
		call: EngineCall,
		definition: &ModelConfig,
	) -> app::Result<Arc<dyn ModelProvider>> {
		let clients = aidash_integrations::clients()?;
		let definition = definition.clone();
		let context = Context {
			tenant_id: call.tenant_id,
			workspace_id: None,
			run: None,
			maintenance: None,
			turn: Some(call.turn),
			provider_credential_id: match &call.payer {
				TurnPayer::Connection { id, .. } => Some(id.get()),
				_ => None,
			},
			data_protection: Default::default(),
			inference: Some(Inference {
				provider_tools: vec![],
				model: definition.model_id.clone(),
				operations: vec![],
				max_output_tokens: None,
				cache_breakpoints: false,
				extended_cache_ttl: false,
				call: Some(call.attempt.get()),
			}),
		};
		let cache_salt = self.store.cache_salt.clone();
		let scope = cache_salt.as_ref().map(|keys| CacheScope {
			// The session is in no Workspace.
			workspace_id: call.tenant_id.get().into(),
			key_version: keys.current(),
		});
		let session = call.turn.session;
		let provider = if let TurnPayer::Subscription(subscription) = &call.payer {
			if *subscription != Subscription::ChatgptPlan {
				return Err(refused());
			}
			let access =
				identity::configurator_plan(&self.store, outside, call.tenant_id, call.person)
					.await?;
			let plan = access.scope;
			aidash_integrations::inference::plan_provider(
				clients,
				definition,
				Arc::new(access),
				plan,
				context,
				cache_salt,
				None,
			)?
		} else {
			let access = TurnAccess {
				store: self.store.clone(),
				call,
			};
			aidash_integrations::inference::salted_provider(
				clients,
				definition,
				Arc::new(access),
				context,
				cache_salt,
			)?
		};
		Ok(match scope {
			Some(scope) => Arc::new(InSession {
				provider,
				scope,
				session,
			}),
			None => provider,
		})
	}
}

/// Hands every event to whoever reads. The turn never waits for a reader.
struct Watched(mpsc::UnboundedSender<ConfiguratorEvent>);

impl ConfiguratorProgressSink for Watched {
	fn offer(&self, event: ConfiguratorEvent) {
		// Nobody has to read.
		let _ = self.0.send(event);
	}
}

struct Unwatched;

impl ConfiguratorProgressSink for Unwatched {
	fn offer(&self, _: ConfiguratorEvent) {}
}

/// Everything that a use of the Configurator borrows.
struct Parts {
	models: Models,
	trials: IsolatedPluginTrialHost,
}

impl Parts {
	fn new(store: &Store) -> Result<Self> {
		Ok(Self {
			models: Models {
				store: store.clone(),
			},
			trials: registry::plugin_trial_host(store)?,
		})
	}

	fn configurator<'a>(&'a self, store: &'a Store) -> Configurator<'a, Store> {
		Configurator {
			repository: store,
			models: &self.models,
			plugins: store,
			trials: &self.trials,
			scripts: store,
			runner: store,
		}
	}
}

/// One turn, which nobody but the end of the process cuts short.
async fn say(
	store: Store,
	tenant: TenantId,
	person: IdentityId,
	session: Uuid,
	prompt: NewPrompt,
	progress: impl ConfiguratorProgressSink + 'static,
) -> app::Result<ConfiguratorMessage> {
	let turn = try_isolated_root(move |outside| {
		Box::pin(async move {
			let parts = Parts::new(&store)?;
			let configurator = parts.configurator(&store);
			configurator
				.say(outside, tenant, person, session, prompt, &progress)
				.await
		})
	});
	tokio::spawn(turn)
		.await
		.map_err(|error| app::Error::Internal(error.to_string()))?
		.map_err(|_| app::Error::Unavailable("The server is stopping".into()))?
}

pub(super) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	tail: &[&str],
	req: &Request,
) -> Result<Reply> {
	let parts = Parts::new(store)?;
	let configurator = parts.configurator(store);
	match (req.method.as_str(), tail) {
		("GET", ["status"]) => Reply::json(configurator.status(outside, tenant, person).await?),
		("PUT", ["model"]) => {
			let choice: ModelChoice = serde_json::from_value(req.json()?)?;
			let status = configurator
				.choose_model(outside, tenant, person, choice)
				.await?;
			Reply::json(status)
		}
		("GET", ["sessions"]) => Reply::json(configurator.sessions(outside, tenant, person).await?),
		("POST", ["sessions"]) => {
			let new: NewSession = serde_json::from_value(req.json()?)?;
			Reply::json(configurator.open(outside, tenant, person, new).await?)
		}
		("GET", ["sessions", id]) => {
			let detail = configurator
				.detail(outside, tenant, person, session(id)?)
				.await?;
			Reply::json(detail)
		}
		("POST", ["sessions", id, "messages"]) => {
			let id = session(id)?;
			let prompt: NewPrompt = serde_json::from_value(req.json()?)?;
			let turn = say(store.clone(), tenant, person, id, prompt, Unwatched);
			outside.exclusive(async || turn.await).await?;
			Reply::json(configurator.detail(outside, tenant, person, id).await?)
		}
		_ => Err(absent()),
	}
}

fn session(id: &str) -> Result<Uuid> {
	Uuid::parse_str(id).map_err(|_| absent())
}

/// The session whose turn `req` wants to watch.
fn watched(req: &Request) -> Option<(TenantId, Uuid)> {
	if req.method != "POST" || !events::wants_stream(req) {
		return None;
	}
	let decoded = parts(&req.path).ok()?;
	let path: Vec<_> = decoded.iter().map(String::as_str).collect();
	let [
		"api",
		"tenants",
		tenant,
		"configurator",
		"sessions",
		id,
		"messages",
	] = path.as_slice()
	else {
		return None;
	};
	Some((tenant.parse().ok()?, Uuid::parse_str(id).ok()?))
}

pub(super) fn streams(req: &Request) -> bool {
	watched(req).is_some()
}

fn frame(event: &ConfiguratorEvent) -> serde_json::Result<Bytes> {
	let value = serde_json::to_value(event)?;
	let name = value["event"].as_str().unwrap_or_default();
	Ok(format!("event: {name}\ndata: {}\n\n", value["data"]).into())
}

/// The turn as it goes on. A stream without a `message` at its end tells that the turn was lost.
fn frames(
	first: Option<ConfiguratorEvent>,
	rest: mpsc::UnboundedReceiver<ConfiguratorEvent>,
) -> impl Stream<Item = std::result::Result<Frame<Bytes>, Infallible>> {
	let rest = stream::unfold(rest, |mut rest| async move {
		let bytes = match tokio::time::timeout(KEEP_ALIVE, rest.recv()).await {
			Ok(event) => frame(&event?).ok()?,
			Err(_) => Bytes::from_static(b": working\n\n"),
		};
		Some((bytes, rest))
	});
	let opened = first
		.as_ref()
		.and_then(|event| frame(event).ok())
		.unwrap_or_else(|| Bytes::from_static(b": working\n\n"));
	stream::once(async move { opened })
		.chain(rest)
		.map(|bytes| Ok(Frame::data(bytes)))
}

pub(super) async fn respond(store: Store, req: Request) -> Result<ResponseBody> {
	let (tenant, id) = watched(&req).ok_or_else(absent)?;
	let person = database::run_owner(database::run_root(async |outside| {
		identity::authenticate(&store, outside, &req).await
	}))
	.await?
	.person;
	let prompt: NewPrompt = serde_json::from_value(req.json()?)?;
	let (sender, mut events) = mpsc::unbounded_channel();
	let (ended, mut end) = oneshot::channel();
	tokio::spawn(async move {
		let result = say(store, tenant, person, id, prompt, Watched(sender)).await;
		if let Err(Err(error)) = ended.send(result.map(|_| ())) {
			// The stream is open already, or its reader is gone.
			tracing::warn!(%tenant, session = %id, %error, "Configurator turn failed");
		}
	});
	let first = tokio::select! {
		biased;
		first = events.recv() => first,
		() = tokio::time::sleep(REFUSAL_WAIT) => None,
	};
	if first.is_none()
		&& events.is_closed()
		&& events.is_empty()
		&& let Ok(result) = (&mut end).await
	{
		result?;
	}
	drop(end);
	Ok(super::events::stream(frames(first, events)))
}

#[cfg(test)]
mod tests;
