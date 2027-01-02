// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! The broker asks about a signed Run and the credential it wants before it forwards
//! traffic, even on a cache hit. An Administrator may have taken the Workspace off the
//! Connection since. The Workspace transaction supplies the authoritative clock. About a signed
//! answer of the Tenant Configurator it asks whether that is still under way.

use aidash_application::{
	OutsideTx,
	configurator::{ConfiguratorRepository, admit_turn},
	ports::WorkspaceRepository,
	provider_access::ConfiguratorTurn,
};
use aidash_domain::{ForbiddenReason, RunAuthority, TenantId, ids::ConnectionId};
use aidash_gcp::capability::{
	caller::{BrokerCallers, SIGNING_KEYS},
	run_use::{CredentialUse, LentCredential, RunUse, TurnUse},
};
use aidash_integrations::jwks::HttpSigningKeys;
use aidash_server::{
	Error, Result, Store,
	database::scope::DatabaseScope,
	http::{Reply, Request},
	models::TenantConnections,
};
use async_trait::async_trait;
use http::{StatusCode, header::AUTHORIZATION};
use std::sync::{Arc, OnceLock};
use uuid::Uuid;

static CALLERS: OnceLock<BrokerCallers> = OnceLock::new();

/// From now on the brokers that run as these service accounts may ask the server at `endpoint`.
pub(super) fn admit(endpoint: &str, accounts: Vec<String>) -> Result<()> {
	let client = reqwest::Client::builder()
		.redirect(reqwest::redirect::Policy::none())
		.build()
		.map_err(|_| Error::Invalid("signing key client unavailable".into()))?;
	let keys = Arc::new(HttpSigningKeys::new(client, SIGNING_KEYS.into()));
	let callers = BrokerCallers::new(endpoint, accounts, keys)?;
	CALLERS.get_or_init(|| callers);
	Ok(())
}

/// Which Connections hand out a secret. A Connection with a credential of its own gives the
/// secret its own ID; one that uses a named secret keeps the ID in its settings.
#[async_trait]
pub(super) trait SecretConnections: Send + Sync {
	async fn using(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		secret: Uuid,
	) -> Result<Vec<ConnectionId>>;
}

#[async_trait]
impl SecretConnections for Store {
	async fn using(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		secret: Uuid,
	) -> Result<Vec<ConnectionId>> {
		let rows = self
			.pool
			.atomic_with(outside, &DatabaseScope::Tenant(tenant.get()), async |tx| {
				TenantConnections::rows(tx, tenant.get()).await
			})
			.await?;
		Ok(rows
			.into_iter()
			.filter(|row| {
				row.settings["secret_id"] == serde_json::json!(secret)
					|| row.id == secret && row.settings.get("secret_id").is_none()
			})
			.map(|row| row.id.into())
			.collect())
	}
}

pub async fn run_active(store: &Store, outside: &mut OutsideTx, req: &Request) -> Result<Reply> {
	let callers = CALLERS.get().ok_or(Error::Unauthorized)?;
	check(store, outside, req, callers).await
}

async fn check(
	store: &(impl WorkspaceRepository + ConfiguratorRepository + SecretConnections),
	outside: &mut OutsideTx,
	req: &Request,
	callers: &BrokerCallers,
) -> Result<Reply> {
	let token = req
		.header("authorization")
		.and_then(|value| value.strip_prefix("Bearer "))
		.ok_or(Error::Unauthorized)?;
	if req.headers.get_all(AUTHORIZATION).iter().count() != 1 {
		return Err(Error::Unauthorized);
	}
	outside
		.exclusive(async || callers.verify(token).await)
		.await?;
	let asked = serde_json::from_slice(&req.body)
		.map_err(|_| Error::Invalid("invalid broker subject".into()))?;
	active(store, outside, asked).await?;
	Ok(Reply::empty(StatusCode::NO_CONTENT))
}

/// Whether whoever asks for a credential is still at work, and may still use it.
pub(super) async fn active(
	store: &(impl WorkspaceRepository + ConfiguratorRepository + SecretConnections),
	outside: &mut OutsideTx,
	asked: CredentialUse,
) -> Result<()> {
	match asked {
		CredentialUse::Run(asked) => active_run(store, outside, asked).await,
		CredentialUse::Turn(TurnUse { turn, credential }) => {
			let connections = lenders(store, outside, turn.tenant_id, credential).await?;
			let its_message = ConfiguratorTurn {
				session: turn.session,
				message: turn.turn,
			};
			admit_turn(store, outside, turn.tenant_id, its_message, connections).await?;
			Ok(())
		}
	}
}

async fn lenders(
	store: &impl SecretConnections,
	outside: &mut OutsideTx,
	tenant: TenantId,
	credential: LentCredential,
) -> Result<Vec<ConnectionId>> {
	match credential {
		LentCredential::Connection(id) => Ok(vec![id.into()]),
		LentCredential::Secret(id) => store.using(outside, tenant, id).await,
	}
}

async fn active_run(
	store: &(impl WorkspaceRepository + SecretConnections),
	outside: &mut OutsideTx,
	asked: RunUse,
) -> Result<()> {
	let invalid = || Error::Invalid("invalid broker Run subject".into());
	let subject = asked.run;
	if subject.tenant_id.get().is_nil()
		|| subject.workspace_id.is_nil()
		|| subject.task_id.is_nil()
		|| subject.run_id.is_nil()
		|| subject.call.is_nil()
		|| subject.execution_generation <= 0
	{
		return Err(invalid());
	}
	let auth = RunAuthority {
		workspace_id: subject.workspace_id.into(),
		task_id: subject.task_id.into(),
		run_id: subject.run_id.into(),
		generation: subject
			.execution_generation
			.try_into()
			.map_err(|_| invalid())?,
	};
	let connections = lenders(store, outside, subject.tenant_id, asked.credential).await?;
	store
		.read_workspace(outside, auth.workspace_id, move |state, now| {
			if state.tenant.id != subject.tenant_id || state.workspace.tenant_id != state.tenant.id
			{
				return Err(aidash_application::Error::ForbiddenBecause(
					ForbiddenReason::WrongScope,
				));
			}
			let run = state.admit(auth, now)?;
			if !state
				.task(auth.task_id)?
				.grants
				.iter()
				.any(|grant| grant.admit(run, &auth, now).is_ok())
			{
				return Err(aidash_application::Error::ForbiddenBecause(
					ForbiddenReason::AuthorityChanged,
				));
			}
			// Any one of them is enough: they hand out the same value.
			if !connections.iter().any(|id| {
				state.registry.connection(*id).is_ok_and(|connection| {
					connection.is_active()
						&& connection.scope.for_workspace(&state.workspace).is_ok()
				})
			}) {
				return Err(aidash_application::Error::ForbiddenBecause(
					ForbiddenReason::WrongScope,
				));
			}
			Ok(())
		})
		.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::provider_credentials::tests::{
		BROKER_ACCOUNT, brokers, brokers_without_google, id_token,
	};
	use aidash_application::test_support::{MemoryRepository, connect_model, participants};
	use aidash_capability::RunSubject;
	use aidash_domain::ConnectionWorkspaceScope;
	use aidash_server::database::test_root;
	use chrono::{Duration, Utc};
	use http::HeaderValue;
	use std::collections::BTreeSet;

	#[async_trait]
	impl SecretConnections for MemoryRepository {
		async fn using(
			&self,
			_: &mut OutsideTx,
			tenant: TenantId,
			secret: Uuid,
		) -> Result<Vec<ConnectionId>> {
			let connections = self.tenant(tenant)?.registry.connections;
			Ok(connections
				.into_keys()
				.filter(|id| id.get() == secret)
				.collect())
		}
	}

	fn request(asked: impl Into<CredentialUse>) -> Request {
		let asked: CredentialUse = asked.into();
		let mut req = Request {
			method: "POST".into(),
			path: aidash_gcp::capability::caller::RUN_ACTIVE.into(),
			headers: Default::default(),
			body: serde_json::to_vec(&asked).unwrap().into(),
			query: Default::default(),
		};
		req.headers.insert(AUTHORIZATION, bearer(BROKER_ACCOUNT));
		req
	}

	fn bearer(account: &str) -> HeaderValue {
		HeaderValue::from_str(&format!("Bearer {}", id_token(account))).unwrap()
	}

	#[tokio::test]
	async fn only_the_authenticated_broker_can_check_a_live_grant() {
		let now = Utc::now();
		let (mut state, active) = participants(1, now);
		let (connection, _) = connect_model(&mut state, now);
		let auth = active[0];
		let run = RunSubject {
			tenant_id: state.tenant.id,
			workspace_id: auth.workspace_id.get(),
			task_id: auth.task_id.get(),
			run_id: auth.run_id.get(),
			execution_generation: auth.generation.get(),
			call: Uuid::new_v4(),
		};
		let asked = |run| RunUse {
			run,
			credential: LentCredential::Connection(connection.get()),
		};
		let subject = asked(run);
		let repo = MemoryRepository::new(state.clone());
		test_root(async |outside| {
			let mut req = request(subject);
			let answer = check(&repo, outside, &req, &brokers()).await.unwrap();
			assert_eq!(answer.status, StatusCode::NO_CONTENT);
			assert!(answer.body.is_empty());
			let by_secret = RunUse {
				credential: LentCredential::Secret(connection.get()),
				..subject
			};
			check(&repo, outside, &request(by_secret), &brokers())
				.await
				.unwrap();
			// A broker asks before every provider call, so the question must not stop the Tenant.
			assert_eq!(repo.exclusive_transactions(), 0);
			for other in [
				asked(RunSubject {
					tenant_id: Uuid::new_v4().into(),
					..run
				}),
				asked(RunSubject {
					workspace_id: Uuid::new_v4(),
					..run
				}),
				asked(RunSubject {
					task_id: Uuid::new_v4(),
					..run
				}),
				asked(RunSubject {
					run_id: Uuid::new_v4(),
					..run
				}),
				asked(RunSubject {
					execution_generation: run.execution_generation + 1,
					..run
				}),
				asked(RunSubject {
					call: Uuid::nil(),
					..run
				}),
				RunUse {
					credential: LentCredential::Connection(Uuid::new_v4()),
					..subject
				},
				// No Connection of the Tenant uses this secret.
				RunUse {
					credential: LentCredential::Secret(Uuid::new_v4()),
					..subject
				},
			] {
				assert!(
					check(&repo, outside, &request(other), &brokers())
						.await
						.is_err()
				);
			}
			for other in [
				bearer("aidash-develop-broker@aidash-fixture.iam.gserviceaccount.com"),
				HeaderValue::from_static("Bearer fixture"),
				HeaderValue::from_static("Bearer "),
				HeaderValue::from_static("Basic fixture"),
			] {
				req.headers.insert(AUTHORIZATION, other);
				assert!(matches!(
					check(&repo, outside, &req, &brokers()).await,
					Err(Error::Unauthorized)
				));
			}
			req.headers.insert(AUTHORIZATION, bearer(BROKER_ACCOUNT));
			// A broker takes only a server error for "no answer". Anything else would cut every
			// answer under way while Google's keys cannot be fetched.
			let undecided = check(&repo, outside, &req, &brokers_without_google())
				.await
				.err()
				.unwrap();
			assert!(undecided.http_response().status.is_server_error());
			req.headers.append(AUTHORIZATION, bearer(BROKER_ACCOUNT));
			assert!(matches!(
				check(&repo, outside, &req, &brokers()).await,
				Err(Error::Unauthorized)
			));
			req.headers.clear();
			assert!(matches!(
				check(&repo, outside, &req, &brokers()).await,
				Err(Error::Unauthorized)
			));
			let req = request(subject);
			repo.set_time(now + Duration::hours(2));
			assert!(check(&repo, outside, &req, &brokers()).await.is_err());
			state.tasks.get_mut(&auth.task_id).unwrap().grants[0].revoked_at = Some(now);
			let revoked = MemoryRepository::new(state);
			assert!(matches!(
				check(&revoked, outside, &req, &brokers()).await,
				Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))
			));
		})
		.await;
	}

	#[tokio::test]
	async fn a_live_run_loses_a_credential_that_its_workspace_may_not_use() {
		let now = Utc::now();
		let (mut state, active) = participants(1, now);
		let (id, _) = connect_model(&mut state, now);
		let auth = active[0];
		let run = RunSubject {
			tenant_id: state.tenant.id,
			workspace_id: auth.workspace_id.get(),
			task_id: auth.task_id.get(),
			run_id: auth.run_id.get(),
			execution_generation: auth.generation.get(),
			call: Uuid::new_v4(),
		};
		let only = |workspace| ConnectionWorkspaceScope::SelectedWorkspaces([workspace].into());
		let sibling = Uuid::new_v4().into();
		test_root(async |outside| {
			for (scope, revoked, permitted) in [
				(ConnectionWorkspaceScope::AllWorkspaces, None, true),
				(only(auth.workspace_id), None, true),
				(only(sibling), None, false),
				(
					ConnectionWorkspaceScope::SelectedWorkspaces(BTreeSet::new()),
					None,
					false,
				),
				(ConnectionWorkspaceScope::AllWorkspaces, Some(now), false),
			] {
				let mut state = state.clone();
				let connection = Arc::make_mut(&mut state.registry)
					.connections
					.get_mut(&id)
					.unwrap();
				connection.scope.workspace_scope = scope;
				connection.scope.revoked_at = revoked;
				let repo = MemoryRepository::new(state);
				for credential in [
					LentCredential::Connection(id.get()),
					LentCredential::Secret(id.get()),
				] {
					let answer = active_use(&repo, outside, run, credential).await;
					assert_eq!(answer.is_ok(), permitted, "{credential:?}");
				}
			}
		})
		.await;
	}

	async fn active_use(
		repo: &MemoryRepository,
		outside: &mut OutsideTx,
		run: RunSubject,
		credential: LentCredential,
	) -> Result<()> {
		super::active(repo, outside, RunUse { run, credential }.into()).await
	}

	/// A broker asks about an answer in the same name and at the same place as about a Run.
	#[tokio::test]
	async fn a_key_goes_to_an_answer_of_the_configurator_only_while_it_is_made() {
		use aidash_application::{
			configurator::TURN_LIMIT, ports::TenantRepository, test_support::unfinished_answer,
		};
		use aidash_capability::TurnSubject;

		let now = Utc::now();
		let (mut state, active) = participants(1, now);
		let (connection, _) = connect_model(&mut state, now);
		let (tenant, person) = (state.tenant.id, state.tenant.owner_identity_id);
		let repo = MemoryRepository::new(state);
		test_root(async |outside| {
			let ConfiguratorTurn { session, message } =
				unfinished_answer(&repo, outside, tenant, person)
					.await
					.unwrap();
			let turn = TurnSubject {
				tenant_id: tenant,
				session,
				turn: message,
				call: Uuid::new_v4(),
			};
			let asked = TurnUse {
				turn,
				credential: LentCredential::Connection(connection.get()),
			};
			let ask = async |outside: &mut OutsideTx, asked: TurnUse| {
				check(&repo, outside, &request(asked), &brokers()).await
			};
			let answer = ask(outside, asked).await.unwrap();
			assert_eq!(answer.status, StatusCode::NO_CONTENT);
			// The key of a model maker is a secret of the Tenant.
			for (secret, lent) in [(connection.get(), true), (Uuid::new_v4(), false)] {
				let by_secret = TurnUse {
					credential: LentCredential::Secret(secret),
					..asked
				};
				assert_eq!(ask(outside, by_secret).await.is_ok(), lent);
			}
			let mut unsigned = request(asked);
			unsigned
				.headers
				.insert(AUTHORIZATION, HeaderValue::from_static("Bearer fixture"));
			assert!(matches!(
				check(&repo, outside, &unsigned, &brokers()).await,
				Err(Error::Unauthorized)
			));
			for other in [
				TurnSubject {
					tenant_id: Uuid::new_v4().into(),
					..turn
				},
				TurnSubject {
					session: Uuid::new_v4(),
					..turn
				},
				TurnSubject {
					turn: Uuid::new_v4(),
					..turn
				},
			] {
				let other = TurnUse {
					turn: other,
					..asked
				};
				assert!(ask(outside, other).await.is_err());
			}
			let other = TurnUse {
				credential: LentCredential::Connection(Uuid::new_v4()),
				..asked
			};
			assert!(ask(outside, other).await.is_err());

			repo.set_time(now + TURN_LIMIT + Duration::seconds(1));
			assert!(ask(outside, asked).await.is_err(), "it took too long");
			repo.set_time(now);
			ask(outside, asked).await.unwrap();
			repo.transact_tenant(outside, tenant, move |state, now| {
				let connection = state.registry.connections.get_mut(&connection).unwrap();
				connection.scope.revoked_at = Some(now);
				Ok(())
			})
			.await
			.unwrap();
			assert!(
				ask(outside, asked).await.is_err(),
				"nobody lends it any more"
			);
			drop(active);
		})
		.await;
	}

	/// Neither subject can be read as the other, whatever a broker sends.
	#[tokio::test]
	async fn a_subject_is_of_a_run_or_of_an_answer_and_never_of_both() {
		let (state, _) = participants(1, Utc::now());
		let repo = MemoryRepository::new(state);
		let id = Uuid::new_v4();
		let turn = serde_json::json!({"tenant_id": id, "session": id, "turn": id, "call": id});
		let run = serde_json::json!({"tenant_id": id, "workspace_id": id, "task_id": id, "run_id": id, "execution_generation": 1, "call": id});
		let credential = serde_json::json!({"kind": "connection", "id": id});
		test_root(async |outside| {
			for body in [
				serde_json::json!({"turn": turn, "run": run, "credential": credential}),
				serde_json::json!({"turn": turn}),
				serde_json::json!({"run": turn, "credential": credential}),
				serde_json::json!({"turn": run, "credential": credential}),
			] {
				let mut req = request(TurnUse {
					turn: serde_json::from_value(turn.clone()).unwrap(),
					credential: LentCredential::Connection(id),
				});
				req.body = body.to_string().into();
				assert!(matches!(
					check(&repo, outside, &req, &brokers()).await,
					Err(Error::Invalid(_))
				));
			}
		})
		.await;
	}
}
