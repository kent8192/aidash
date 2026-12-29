//! Load only configuration used by the current process.
use aidash_domain::workload::DatabaseAuthMode;
use std::{collections::BTreeMap, env};

pub struct Core {
	pub databases: BTreeMap<String, String>,
}
pub struct WorkloadSettings {
	pub issuer_file: String,
	pub database_auth_mode: DatabaseAuthMode,
}
pub struct ProjectSettings {
	pub core: Core,
	pub workload: WorkloadSettings,
	pub kubernetes: aidash_integrations::kubernetes::Settings,
}
use reinhardt::conf::settings::{
	builder::{BuildError, SettingsBuilder},
	scoped::ScopedSettings,
};
pub fn get_scoped_settings() -> Result<ScopedSettings, BuildError> {
	crate::bootstrap::build::current()
		.extension
		.settings(SettingsBuilder::new())
		.build_scoped()
}
pub fn load() -> crate::Result<ProjectSettings> {
	get_scoped_settings().map_err(|err| crate::Error::Invalid(err.to_string()))?;
	let policy = crate::database::workload::current_auth_policy()?;
	let issuer_file = env::var("AIDASH_WORKLOAD_ISSUER_FILE").unwrap_or_default();
	let db = env::var("DATABASE_URL")
		.unwrap_or_else(|_| "postgresql://localhost/aidash_workspace".to_owned());
	let settings = ProjectSettings {
		core: Core {
			databases: BTreeMap::from([("default".into(), db)]),
		},
		workload: WorkloadSettings {
			issuer_file,
			database_auth_mode: policy.mode,
		},
		kubernetes: aidash_integrations::kubernetes::Settings {
			endpoint: env::var("AIDASH_KUBERNETES_ENDPOINT")
				.unwrap_or_else(|_| "https://kubernetes.default.svc".into()),
			namespace: env::var("AIDASH_KUBERNETES_NAMESPACE").unwrap_or_else(|_| "default".into()),
			release: env::var("AIDASH_KUBERNETES_RELEASE").unwrap_or_else(|_| "aidash".into()),
			ca_file: "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt".into(),
			token_file: "/var/run/secrets/kubernetes.io/serviceaccount/token".into(),
		},
	};
	crate::database::workload::require_single_database(&settings)?;
	Ok(settings)
}
