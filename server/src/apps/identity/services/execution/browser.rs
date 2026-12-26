//! What a Run's Agent Browser needs from this Deployment (ADR 0163, 0164), read under the
//! Run's own authority: its Execution Pod with the Run's browser credential, the dispatch gates
//! of a bound sandbox tool, the person the Run acts for, Saved Site Sign-ins and the Run's
//! human requests.
use super::{Access, AuthoritySlot, WorkerAuthority};
use crate::{domain::Run, store::Store};
use aidash_application::{
	Error, Result,
	browser::{ActingPerson, BrowserHost},
	ports::capabilities::pod_operations::PodContext,
	site_signins::SiteSignins,
	tenancy::TenancyScope,
};
use aidash_domain::{entities::HumanRequest, registry::EntityRef};
use async_trait::async_trait;
use std::sync::Arc;
use tokio::sync::RwLock;

impl WorkerAuthority {
	/// The host of this Run's Agent Browser, reading under the step's authority. A Run
	/// executing for another Home never acts for a person here, so it never loads or saves a
	/// Saved Site Sign-in.
	pub(crate) fn browser_host(&self, store: &Store, run: &Run) -> Arc<dyn BrowserHost> {
		Arc::new(Host {
			store: store.clone(),
			access: self.access.clone(),
			authority: WorkerAuthority {
				access: self.access.clone(),
				remote: self.remote.clone(),
			},
			run: run.clone(),
			local: self.remote.is_none() && run.is_local(store.deployment.as_str()),
		})
	}
}

struct Host {
	store: Store,
	access: Arc<RwLock<AuthoritySlot>>,
	/// The same lease, for Pod work it runs released.
	authority: WorkerAuthority,
	run: Run,
	local: bool,
}

impl Host {
	async fn tenancy(&self) -> Result<TenancyScope> {
		Ok(self.access.read().await.tenancy()?)
	}

	/// A bound sandbox tool's dispatch checks under the Run's lease: a writable Subnode and
	/// `tool.invoke` for the Run's principals on this browser operation, recorded like any
	/// decision.
	async fn gate(&self, access: &mut Access, tool: &str) -> crate::Result<()> {
		if !self.store.capabilities.0.admission {
			return Err(crate::Error::Conflict("CAPABILITIES_DISABLED".into()));
		}
		crate::apps::execution::repositories::subnodes::require_writable(
			access.tx.native_mut(),
			self.run.thread_id,
		)
		.await?;
		let operation = EntityRef {
			id: format!("aidash.{tool}"),
			version: "1.0.0".into(),
		};
		let entry = crate::apps::identity::repositories::catalog_approvals::definition(
			&mut access.tx,
			&operation,
		)
		.await?;
		let resource = access.resource(
			"tool",
			format!(
				"{}/tools/{}@{}",
				self.store.deployment.as_str(),
				operation.id,
				operation.version
			),
			aidash_application::authorization::catalog::attributes(&entry),
		);
		access.require(&resource, "tool.invoke").await
	}
}

#[async_trait]
impl BrowserHost for Host {
	// Each read runs in its own short transaction under the Run's lease, committed before any
	// Pod call.
	async fn pod(&self, outside: &mut aidash_application::OutsideTx) -> Result<Option<PodContext>> {
		use crate::apps::execution::repositories::operations::{pod_sessions, pods};
		let tenant = self.access.read().await.identity().tenant.clone();
		pods::require_app_writable_storage(&self.store, &tenant, self.run.metadata().task_id)
			.await?;
		let mut rounds = super::OutsideRounds::default();
		let attempted = loop {
			let placed = rounds.take();
			let attempt = async {
				let outer = self.access.read().await;
				let mut access = Access::under_lease(outer.active_ref()?).await?;
				let result = async {
					// `register_stdio` writes the Run, which comes before its
					// Scratch Space (ADR 0256).
					crate::apps::execution::models::RunInput::hold_run(
						&mut **access.tx,
						self.run.id,
					)
					.await?;
					let context = pods::context_under_lease(
						&self.store,
						&mut access,
						&self.run.metadata(),
						placed.as_ref(),
						pods::space_refused,
					)
					.await?;
					// The browser is one of the Run's Pod sessions: the Read Recheck
					// rechecks the Run's chain for it and stops it with the Run's
					// other sessions on withdrawal.
					if let Some(context) = &context {
						pod_sessions::register_stdio(
							&mut access,
							self.run.id,
							context.scratch_space_id(),
						)
						.await?;
					}
					Ok(context)
				}
				.await;
				access.finish(result).await
			}
			.await;
			if let std::ops::ControlFlow::Break(attempted) = self
				.authority
				.settle_outside(outside, &mut rounds, &self.store, &self.run, None, attempt)
				.await
			{
				break attempted;
			}
		};
		let context = attempted?;
		let Some(mut context) = context else {
			return Ok(None);
		};
		// Only the browser needs this credential, so only it is issued one (#1822).
		context.browser_credential =
			pods::browser_credential(&self.store, &tenant, &context, self.run.id).await?;
		Ok(Some(context))
	}

	async fn admit_call(&self, tool: &str) -> Result<()> {
		if !aidash_domain::browser::is_browser_tool(tool) {
			return Err(Error::Invalid(format!("{tool} is not a browser tool")));
		}
		if !self.store.capabilities.0.admission {
			return Err(Error::Refused("CAPABILITIES_DISABLED".into()));
		}
		let outer = self.access.read().await;
		let mut access = Access::under_lease(outer.active_ref()?).await?;
		let result = self.gate(&mut access, tool).await;
		let tenant = access.identity.tenant.clone();
		access.finish(result).await?;
		aidash_application::usage::require(
			self.store.admission.as_ref(),
			&tenant,
			aidash_application::usage::Work::SandboxedTool,
		)
		.await
	}

	async fn acting_person(&self) -> Result<Option<ActingPerson>> {
		if !self.local {
			return Ok(None);
		}
		let outer = self.access.read().await;
		// The chain's root is the person the Run acts for: the requester of a request, a
		// Duty or a Tenant Configurator Thread, inherited by child Tasks.
		let Some(person) = outer.subjects().first().cloned() else {
			return Ok(None);
		};
		Ok(Some(ActingPerson {
			tenant: outer.identity().tenant.clone(),
			person,
		}))
	}

	fn site_signins(&self) -> Option<Arc<dyn SiteSignins>> {
		self.store
			.site_signins
			.clone()
			.map(|service| service as Arc<dyn SiteSignins>)
	}

	async fn human_request(&self, kind: &str, prompt: &str, key: &str) -> Result<HumanRequest> {
		let scope = self.tenancy().await?;
		self.store
			.human_request(&scope, &self.run, kind, prompt, key)
			.await
			.map_err(Into::into)
	}
}
