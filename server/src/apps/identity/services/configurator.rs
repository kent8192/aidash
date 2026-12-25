//! Authority held only while the server dispatches a local Configurator call.
use crate::apps::identity::models::DashboardExecutionOrigin;
use crate::{Error, Result, authorization::identity::SubjectIdentity, federation::Federation};
use aidash_application::registry::system::configurator::{ID, VERSION};
use aidash_domain::{Run, policy::PolicyBundle};
use reinhardt::db::orm::Model;
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct Caller {
	pub(super) identity: SubjectIdentity,
	identity_id: Uuid,
	mapping: Uuid,
	executor: String,
	deployment: String,
	pub thread: Uuid,
	pub run: Uuid,
}

impl Caller {
	pub(crate) async fn from_run(
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
	) -> Result<Self> {
		if run.agent_id != ID
			|| run.agent_version != VERSION
			|| !run.is_local(f.config.deployment.as_str())
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let grant = aidash_application::authorization::execution::grant(
			outside,
			&crate::bootstrap::execution_grants(&f.store),
			&run.into(),
		)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		let executor = aidash_domain::agent_subject(&run.home_node, ID, VERSION);
		if grant.subject_chain.as_slice() != [grant.root_subject.as_str(), executor.as_str()] {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: grant.credential_id,
			tenant: grant.tenant,
			subject: grant.root_subject,
		};
		identity.check_binding(outside, &f.store.pool).await?;
		let (identity_id, mapping) = f
			.store
			.pool
			.atomic_with(outside, &identity.tenancy()?, async |tx| {
				DashboardExecutionOrigin::require_current(
					tx,
					run.id,
					f.config.dashboard_policy().as_ref(),
					aidash_application::ports::accounts::Recheck::Online,
				)
				.await?;
				let snapshot = identity
					.lock_native(tx, false, f.config.dashboard_policy().as_ref())
					.await?;
				if !aidash_domain::identity::tenant_administration::configurator_administrator(
					&snapshot.bundle,
					&identity.subject,
					f.config.deployment.as_str(),
				) {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::ActorNotAllowed,
					));
				}
				super::identity::require_live_subject(tx, &snapshot, &executor).await?;
				let origin = DashboardExecutionOrigin::objects()
					.filter(DashboardExecutionOrigin::field_run_id().eq(run.id))
					.filter(DashboardExecutionOrigin::field_tenant().eq(identity.tenant.clone()))
					.all_with_executor(tx)
					.await
					.map_err(reinhardt::core::exception::Error::from)?
					.pop()
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					))?;
				Ok((origin.identity_id(), origin.mapping_id()))
			})
			.await?;
		Ok(Self {
			identity,
			identity_id,
			mapping,
			executor,
			deployment: f.config.deployment.to_string(),
			thread: run.thread_id,
			run: run.id,
		})
	}

	pub(crate) fn actor(&self) -> crate::authorization::identity::Actor {
		crate::authorization::identity::Actor::Subject(self.identity.clone())
	}
	pub(crate) fn subjects(&self) -> Vec<String> {
		vec![self.identity.subject.clone(), self.executor.clone()]
	}
	pub(crate) fn tenant(&self) -> &str {
		&self.identity.tenant
	}
	/// Hold `f` to this caller. Policy checks look it up with [`dispatching`], also
	/// on every task that does part of the work.
	pub(crate) async fn during<F: std::future::Future>(&self, f: F) -> F::Output {
		aidash_application::task_group::restricted(self.clone(), f).await
	}
}

/// The Configurator call that the work running now belongs to.
fn dispatching() -> Option<std::sync::Arc<Caller>> {
	aidash_application::task_group::restriction()
}

pub(crate) fn current(identity: &SubjectIdentity) -> Option<Caller> {
	dispatching()
		.filter(|caller| {
			caller.identity.credential_id == identity.credential_id
				&& caller.identity.subject == identity.subject
				&& caller.identity.tenant == identity.tenant
		})
		.map(|caller| Caller::clone(&caller))
}

pub(super) fn mapping(
	identity: &SubjectIdentity,
	origin: Option<&super::oidc::BrowserOrigin>,
) -> Result<(Uuid, Uuid)> {
	if let Some(origin) = origin {
		return Ok((
			origin.identity_id,
			origin.mapping_id.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			))?,
		));
	}
	current(identity)
		.map(|c| (c.identity_id, c.mapping))
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		))
}

/// Apply the same chain to policy decisions inside browser-oriented services.
/// This context is request-local and cannot be written into a policy revision.
pub(crate) fn constrain(bundle: &mut PolicyBundle) -> Result<()> {
	let Some(caller) = dispatching() else {
		return Ok(());
	};
	if bundle.tenant != caller.identity.tenant
		|| !aidash_domain::identity::tenant_administration::configurator_administrator(
			bundle,
			&caller.identity.subject,
			&caller.deployment,
		) || !aidash_domain::identity::authority::enabled(bundle, &caller.executor)
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	bundle.evaluation_chain = Some((caller.identity.subject.clone(), caller.executor.clone()));
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::{
		execution::test_database::{DatabaseFixture, database},
		federation::remote::services::local,
	};
	use aidash_domain::{
		federation::route::Route,
		nodes::{DeploymentId, registration::Counterpart},
		tenancy::TenantName,
	};
	use serde_json::json;

	/// The peer of a request inside this Deployment runs on a task of its own.
	/// It answers 404 for a path it does not know once the policy admits the
	/// sender, and 403 when the policy does not.
	#[rstest::rstest]
	#[tokio::test]
	async fn an_in_process_peer_stays_held_to_the_configurator_that_asks(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		let pool = database.connection.clone().into_postgres().unwrap();
		let store =
			crate::store::Store::from_pool(pool, DeploymentId::parse("aidash://peers").unwrap())
				.await
				.unwrap()
				.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
		for tenant in ["acme", "globex"] {
			database.tenant(tenant).await;
			crate::tenant_roots::tenant_scope(&store, tenant).await;
		}
		let home = crate::tenant_roots::default_node(&store, "acme").await;
		let executor = aidash_domain::agent_subject(&home.to_string(), ID, VERSION);
		let policy = |refused: serde_json::Value| {
			json!({
				"tenant": "acme",
				"subjects": {
					"alice": {"kind": "user"},
					executor.clone(): {"kind": "agent", "node": home.node},
				},
				"policies": [
					{"id": "all", "effect": "allow", "subjects": {"any": true},
						"actions": ["*"], "resources": {"kinds": ["*"]}},
					{"id": "refused", "effect": "deny", "subjects": {"ids": [executor]},
						"actions": refused, "resources": {"kinds": ["*"]}},
				],
			})
		};
		let caller = Caller {
			identity: SubjectIdentity {
				http_session: None,
				credential_id: Uuid::nil(),
				tenant: "acme".into(),
				subject: "alice".into(),
			},
			identity_id: Uuid::nil(),
			mapping: Uuid::nil(),
			executor: executor.clone(),
			deployment: store.deployment.to_string(),
			thread: Uuid::nil(),
			run: Uuid::nil(),
		};
		let f = Federation::fixture(store.clone());
		let ask = async |tenant: &str| {
			let node = crate::tenant_roots::default_node(&store, tenant).await;
			let route = Route {
				tenant: TenantName::new(tenant).unwrap(),
				sender: node.clone(),
				subject: Some("alice".into()),
				target: node,
				counterpart: Counterpart::SameDeployment,
				atomic_transactions: false,
			};
			let answer = local::call(&f, &route, "POST", "/scoped/unknown", None).await;
			answer.unwrap().status
		};

		// Alice may use the Node, and the Configurator may not: its own subject
		// is part of the evaluation chain inside the peer too.
		crate::tenant_roots::replace_policy(&store, "acme", policy(json!(["node.use"]))).await;
		assert_eq!(ask("acme").await, 404);
		assert_eq!(caller.during(ask("acme")).await, 403);
		// The chain allows it once the Configurator may use the Node.
		crate::tenant_roots::replace_policy(&store, "acme", policy(json!(["other"]))).await;
		assert_eq!(caller.during(ask("acme")).await, 404);
		// Another Tenant's policy is refused although Alice may act there.
		assert_eq!(ask("globex").await, 404);
		assert_eq!(caller.during(ask("globex")).await, 403);
	}
}
