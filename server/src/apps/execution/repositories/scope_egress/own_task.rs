//! Every call of the gateway's store runs on its own task (ADR 0234).
//!
//! A tunnel debits both directions and rechecks its authority on one Tokio task,
//! so two of these calls can wait for the database at the same time. A task may
//! hold one `OutsideTx` root and one transaction, so none of them may open
//! either on the gateway's task.
use super::{CallerTask, DurableScopes};
use aidash_application::{
	Error, Result,
	egress::{
		AppApiAdmission, ConnectionRecord, Direction, EgressScopes, ExternalAdmission,
		ExternalAgentGatewayAdmission, RefusalTally, ScopeSettings,
	},
};
use aidash_domain::egress::ScopeId;
use async_trait::async_trait;
use chrono::NaiveDate;
use std::future::Future;
use uuid::Uuid;

/// Dropping the returned future aborts the task, as dropping the call would.
pub(super) async fn on_own_task<T: Send + 'static>(
	work: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
	crate::database::provider_io::try_isolated_task(work)
		.await
		.map_err(|error| Error::Internal(error.to_string()))?
}

#[async_trait]
impl EgressScopes for DurableScopes {
	async fn resolve(&self, credential: &str) -> Result<ScopeSettings> {
		let (scopes, credential) = (CallerTask(self.clone()), credential.to_owned());
		on_own_task(async move { scopes.resolve(&credential).await }).await
	}
	async fn admit_external(
		&self,
		credential: &str,
		service: &str,
		method: &str,
		path: &str,
		digest: &str,
	) -> Result<ExternalAdmission> {
		let scopes = CallerTask(self.clone());
		let [credential, service, method, path, digest] =
			[credential, service, method, path, digest].map(str::to_owned);
		on_own_task(async move {
			scopes
				.admit_external(&credential, &service, &method, &path, &digest)
				.await
		})
		.await
	}
	async fn admit_connection(&self, settings: &ScopeSettings) -> Result<()> {
		let (scopes, settings) = (CallerTask(self.clone()), settings.clone());
		on_own_task(async move { scopes.admit_connection(&settings).await }).await
	}
	async fn check_active(
		&self,
		settings: &ScopeSettings,
		credential: &str,
	) -> Result<ScopeSettings> {
		let scopes = CallerTask(self.clone());
		let (settings, credential) = (settings.clone(), credential.to_owned());
		on_own_task(async move { scopes.check_active(&settings, &credential).await }).await
	}
	async fn debit(
		&self,
		settings: &ScopeSettings,
		direction: Direction,
		cumulative: u64,
		day: NaiveDate,
		connection: Uuid,
	) -> Result<()> {
		let (scopes, settings) = (CallerTask(self.clone()), settings.clone());
		on_own_task(async move {
			scopes
				.debit(&settings, direction, cumulative, day, connection)
				.await
		})
		.await
	}
	async fn report_forwarded(
		&self,
		settings: &ScopeSettings,
		connection: Uuid,
		direction: Direction,
		cumulative: u64,
		day: NaiveDate,
	) -> Result<()> {
		let (scopes, settings) = (CallerTask(self.clone()), settings.clone());
		on_own_task(async move {
			scopes
				.report_forwarded(&settings, connection, direction, cumulative, day)
				.await
		})
		.await
	}
	async fn refund(
		&self,
		settings: &ScopeSettings,
		direction: Direction,
		bytes: u64,
		day: NaiveDate,
	) -> Result<()> {
		let (scopes, settings) = (CallerTask(self.clone()), settings.clone());
		on_own_task(async move { scopes.refund(&settings, direction, bytes, day).await }).await
	}
	async fn record(&self, record: ConnectionRecord) -> Result<()> {
		let scopes = CallerTask(self.clone());
		on_own_task(async move { scopes.record(record).await }).await
	}
	async fn record_refusals(&self, tallies: Vec<RefusalTally>) -> Result<()> {
		let scopes = CallerTask(self.clone());
		on_own_task(async move { scopes.record_refusals(tallies).await }).await
	}
	async fn notify_many_hosts(&self, id: &ScopeId, hosts: usize) -> Result<()> {
		let (scopes, id) = (CallerTask(self.clone()), id.clone());
		on_own_task(async move { scopes.notify_many_hosts(&id, hosts).await }).await
	}
	async fn admit_external_agent_gateway(
		&self,
		operation_id: Uuid,
		token: &str,
		method: &str,
		path: &str,
	) -> Result<ExternalAgentGatewayAdmission> {
		let scopes = CallerTask(self.clone());
		let [token, method, path] = [token, method, path].map(str::to_owned);
		on_own_task(async move {
			scopes
				.admit_external_agent_gateway(operation_id, &token, &method, &path)
				.await
		})
		.await
	}
	async fn external_agent_gateway_active(&self, operation_id: Uuid, tenant: &str) -> Result<()> {
		let (scopes, tenant) = (CallerTask(self.clone()), tenant.to_owned());
		on_own_task(async move {
			scopes
				.external_agent_gateway_active(operation_id, &tenant)
				.await
		})
		.await
	}
	async fn admit_app_api(
		&self,
		credential: &str,
		method: &str,
		path: &str,
	) -> Result<AppApiAdmission> {
		let scopes = CallerTask(self.clone());
		let [credential, method, path] = [credential, method, path].map(str::to_owned);
		on_own_task(async move { scopes.admit_app_api(&credential, &method, &path).await }).await
	}
	async fn app_api_active(&self, credential: &str) -> Result<()> {
		let (scopes, credential) = (CallerTask(self.clone()), credential.to_owned());
		on_own_task(async move { scopes.app_api_active(&credential).await }).await
	}
}
