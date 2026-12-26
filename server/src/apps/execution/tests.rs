//! Regression coverage for the execution adapters.
//!
//! App-owned integration targets are registered explicitly in `server/Cargo.toml`.
//! Execute an individual target with `cargo test -p aidash-server --test <target>`.
//!
//! - `commands`
//! - `context_journal`
//! - `decision_journal`
//! - `endpoints`
//! - `event_bus`
//! - `framework_regressions`
//! - `generation`
//! - `generation_compaction`
//! - `generation_semantic`
//! - `inference_cancellation`
//! - `migrations`
//! - `observation`
//! - `postgres`
//! - `providers`
//! - `record_constraints`
//! - `reinhardt_persistence`
//! - `run_message_finalization`
//! - `startup`
//! - `streaming`
//! - `tool_batches`
//! - `core_capabilities`
//! - `http_protection`
//! - `multimodal_run`
//! - `worker_activation`
//! - `composite_keys`
//!
//! Component tests also live beside the native repositories and service adapters.

#[path = "tests/support/native_database.rs"]
pub(crate) mod native_database;

impl native_database::DatabaseFixture {
	pub(crate) fn federation(&self, store: crate::store::Store) -> crate::federation::Federation {
		use crate::federation::Federation;
		use std::sync::Arc;

		let deployment = store.deployment.clone();
		let registry = crate::registry::Registry::new(store.pool.clone(), &deployment).unwrap();
		let config = crate::config::Config {
			smtp: None,
			scratch_policy: Default::default(),
			egress_prices: Default::default(),
			credential_max_seconds: 90 * 24 * 60 * 60,
			deployment,
			endpoint: "http://localhost:8080".into(),
			database_url: self.url.clone(),
			database_auth_mode: aidash_domain::workload::DatabaseAuthMode::Local,
			expected_database_role: None,
			nats_url: "nats://localhost:4222".into(),
			web_dir: "web/dist".into(),
			lease_seconds: 30,
			tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
				aidash_domain::offering::Offering::SelfHosted,
			),
			demo_data: false,
			oidc: None,
			sign_in: None,
			marketplace: crate::config::marketplace::MarketplaceSettings {
				endpoint: None,
				connections: Vec::new(),
				poll_seconds: 60,
			},
			common_auth: None,
			common_issuers: None,
			federation: true,
			deployment_key: None,
			tier_limits: Arc::new(aidash_application::ports::nodes::NoTierLimits),
			preview: None,
			dashboard_origin: "http://localhost:3000".into(),
			transaction_seed_key: [7; 32],
			upload_expiry_seconds: 86_400,
		};
		Federation {
			sandbox: Default::default(),
			store,
			registry,
			config,
			client: reqwest::Client::new(),
			notify: Arc::new(tokio::sync::Notify::new()),
		}
	}
}
