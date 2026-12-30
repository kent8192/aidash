//! What a Run's Agent Browser needs from this Deployment (ADR 0163, 0164), read under the
//! Run's own authority: its Execution Pod with the Run's browser credential, the dispatch gates
//! of a bound sandbox tool, the person the Run acts for, Saved Site Sign-ins and the Run's
//! human requests.
use super::{Access, WorkerAuthority, session_host::SessionHost};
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

impl WorkerAuthority {
	pub(crate) fn browser_host(
		&self,
		store: &Store,
		run: &Run,
		tenancy: &TenancyScope,
	) -> Arc<dyn BrowserHost> {
		Arc::new(SessionHost {
			store: store.clone(),
			remote: self.remote().cloned(),
			run: run.clone(),
			tenancy: tenancy.clone(),
		})
	}
}

impl SessionHost {
	/// A bound sandbox tool's dispatch checks under the Run's lease: a writable Subnode and
	/// `tool.invoke` for the Run's principals on this browser operation, recorded like any
	/// decision.
	async fn browser_gate(&self, access: &mut Access, tool: &str) -> crate::Result<()> {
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
impl BrowserHost for SessionHost {
	async fn pod(&self, outside: &mut aidash_application::OutsideTx) -> Result<Option<PodContext>> {
		use crate::apps::execution::repositories::operations::pods;
		let tenant = self.tenant()?;
		let context = self.session_pod(outside).await?;
		let Some(mut context) = context else {
			return Ok(None);
		};
		// Only the browser needs this credential, so only it is issued one (#1822).
		context.browser_credential =
			pods::browser_credential(outside, &self.store, tenant, &context, self.run.id).await?;
		Ok(Some(context))
	}

	async fn admit_call(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tool: &str,
	) -> Result<()> {
		if !aidash_domain::browser::is_browser_tool(tool) {
			return Err(Error::Invalid(format!("{tool} is not a browser tool")));
		}
		if !self.store.capabilities.0.admission {
			return Err(Error::Refused("CAPABILITIES_DISABLED".into()));
		}
		let mut access = self.access(outside).await?;
		let result = self.browser_gate(&mut access, tool).await;
		let tenant = access.identity.tenant.clone();
		access.finish(result).await?;
		aidash_application::usage::require(
			self.store.admission.as_ref(),
			&tenant,
			aidash_application::usage::Work::SandboxedTool,
		)
		.await
	}

	async fn recheck_call(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tool: &str,
	) -> Result<()> {
		let mut access = self.access(outside).await?;
		let result = async {
			super::invoke_run_tool(&mut access, &self.run, tool).await?;
			self.browser_gate(&mut access, tool).await?;
			self.require_session_worker(&mut access).await
		}
		.await;
		Ok(access.finish(result).await?)
	}

	async fn acting_person(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<ActingPerson>> {
		if self.remote.is_some() || !self.run.is_local(self.store.deployment.as_str()) {
			return Ok(None);
		}
		let access = self.access(outside).await?;
		let person = access.subjects.first().map(|person| ActingPerson {
			tenant: access.identity.tenant.clone(),
			person: person.clone(),
		});
		Ok(access.finish(Ok(person)).await?)
	}

	fn site_signins(&self) -> Option<Arc<dyn SiteSignins>> {
		self.store
			.site_signins
			.clone()
			.map(|service| service as Arc<dyn SiteSignins>)
	}

	async fn human_request(&self, kind: &str, prompt: &str, key: &str) -> Result<HumanRequest> {
		self.store
			.human_request(&self.tenancy, &self.run, kind, prompt, key)
			.await
			.map_err(Into::into)
	}
}
