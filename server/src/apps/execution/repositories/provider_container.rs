//! One durable OpenRouter container identity per Run; there is no delete API.
use super::super::models::{
	Run,
	states::{RunControl, RunPhase},
};
use crate::{
	Error, Result,
	database::lock_order::{self, LockKey, LockMode, LockResource},
	store::Store,
};
use aidash_application::tenancy::TenancyScope;
use reinhardt::{
	db::orm::{Json, Model},
	query::{Alias, ColumnRef, Expr, ExprTrait, Query},
};
use serde_json::{Value, json};
use uuid::Uuid;

impl Store {
	pub(crate) async fn provider_container(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		run: Uuid,
		network_policy: &Value,
	) -> Result<String> {
		aidash_domain::tool::provider_tools::validate_network_policy(network_policy)?;
		self.control_pool
			.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
				let row: Run = lock_order::queries::query_optional_model(
					tx,
					LockResource::TaskExecutions,
					vec![LockKey::Uuid(run)],
					LockMode::NoKeyUpdate,
					None,
					Query::select()
						.column(ColumnRef::Asterisk)
						.from(Alias::new(Run::table_name()))
						.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
						.and_where(Expr::col("id").eq(Expr::value(run)))
						.to_owned(),
				)
				.await?
				.ok_or_else(|| Error::NotFound("Run".into()))?;
				if row.control != RunControl::Active
					|| matches!(
						row.phase,
						RunPhase::Completed | RunPhase::Failed | RunPhase::Cancelled
					) {
					return Err(Error::Invalid("PROVIDER_CONTAINER_RUN_ENDED".into()));
				}
				if let Some(pin) = row.provider_container {
					if pin.0["network_policy"] != *network_policy {
						return Err(Error::Invalid("PROVIDER_CONTAINER_NETWORK_CHANGED".into()));
					}
					return pin.0["id"]
						.as_str()
						.filter(|id| aidash_domain::tool::provider_tools::valid_container_id(id))
						.map(str::to_owned)
						.ok_or_else(|| Error::Invalid("invalid stored provider container".into()));
				}
				let id = format!("aidash_{}", run.simple());
				let pin = Some(Json(json!({"id":id,"network_policy":network_policy})));
				// Update only the pin, preserving the worker's revision/lease and concurrent inputs.
				lock_order::execute_update_for_mode(
					tx,
					LockResource::TaskExecutions,
					vec![LockKey::Uuid(run)],
					LockMode::NoKeyUpdate,
					true,
					|update| {
						update
							.value(
								Alias::new("provider_container"),
								serde_json::to_value(&pin.as_ref().map(|p| &p.0))
									.expect("provider container serializes"),
							)
							.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
							.and_where(Expr::col("id").eq(Expr::value(run)));
					},
				)
				.await?;
				Ok(id)
			})
			.await
	}
}
