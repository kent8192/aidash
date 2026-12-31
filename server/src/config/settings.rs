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
use aidash_integrations::inference::{CacheSaltKeys, CacheSaltSettings};
use reinhardt::conf::settings::{
	builder::{BuildError, SettingsBuilder},
	scoped::ScopedSettings,
	sources::{HighPriorityEnvSource, TomlFileSource},
};
use std::path::{Path, PathBuf};

/// `base.toml`, then the file of the profile that `REINHARDT_ENV` names, then the environment. Each
/// overrides the one before it. A missing file has no settings.
pub fn get_scoped_settings() -> Result<ScopedSettings, BuildError> {
	let dir = env::var_os("REINHARDT_SETTINGS_DIR").map_or_else(
		|| Path::new(env!("CARGO_MANIFEST_DIR")).join("settings"),
		PathBuf::from,
	);
	let profile = env::var("REINHARDT_ENV").unwrap_or_else(|_| "local".into());
	let profile = match profile.as_str() {
		"development" => "local",
		name => name,
	};
	let builder = SettingsBuilder::new()
		.add_source(TomlFileSource::new(dir.join("base.toml")))
		.add_source(TomlFileSource::new(dir.join(format!("{profile}.toml"))));
	crate::bootstrap::build::current()
		.extension
		.settings(builder)
		.add_source(HighPriorityEnvSource::new().with_prefix("REINHARDT_"))
		.build_scoped()
}

/// The keys that keep the prompt caches of Workspaces apart (ADR 0016). `None` if neither
/// `[cache_salt]` nor the secret key is set.
pub fn cache_salt() -> crate::Result<Option<CacheSaltKeys>> {
	cache_salt_in(&get_scoped_settings().map_err(invalid)?)
}

fn invalid(error: BuildError) -> crate::Error {
	crate::Error::Invalid(error.to_string())
}

fn cache_salt_in(settings: &ScopedSettings) -> crate::Result<Option<CacheSaltKeys>> {
	let configured: Option<CacheSaltSettings> =
		settings.optional_path(&["cache_salt"]).map_err(invalid)?;
	// `REINHARDT_SECRET_KEY` has no section. One that looks like a number is read as such.
	let secret: Option<serde_json::Value> = settings
		.first_present_path(&[&["secret_key"], &["core", "secret_key"]])
		.map_err(invalid)?;
	let secret = match secret {
		None | Some(serde_json::Value::Null) => String::new(),
		Some(serde_json::Value::String(secret)) => secret,
		Some(other) => other.to_string(),
	};
	Ok(configured.unwrap_or_default().keys(&secret)?)
}
pub fn load() -> crate::Result<ProjectSettings> {
	get_scoped_settings().map_err(invalid)?;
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

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::projection::CacheScope;
	use reinhardt::conf::settings::sources::DefaultSource;
	use rstest::rstest;
	use serde_json::{Value, json};

	fn keys(settings: &[(&str, Value)]) -> crate::Result<Option<CacheSaltKeys>> {
		let source = settings
			.iter()
			.fold(DefaultSource::new(), |source, (key, value)| {
				source.with_value(*key, value.clone())
			});
		cache_salt_in(
			&SettingsBuilder::new()
				.add_source(source)
				.build_scoped()
				.unwrap(),
		)
	}

	#[rstest]
	#[case::in_the_file("core", json!({"secret_key": "4711"}))]
	#[case::from_the_environment("secret_key", json!("4711"))]
	#[case::read_as_a_number("secret_key", json!(4711))]
	fn the_secret_key_alone_gives_a_cache_salt(#[case] key: &str, #[case] value: Value) {
		let derived = CacheSaltSettings::default().keys("4711").unwrap().unwrap();
		let scope = CacheScope {
			workspace_id: uuid::Uuid::from_u128(1).into(),
			key_version: 1,
		};
		let keys = keys(&[(key, value)]).unwrap().unwrap();
		assert_eq!(keys.line(&scope).unwrap(), derived.line(&scope).unwrap());
	}

	#[rstest]
	fn configured_keys_come_first_and_nothing_gives_none() {
		let configured = json!({"current": 3, "keys": [{"version": 3, "secret": "fixture"}]});
		let found = keys(&[("cache_salt", configured), ("secret_key", json!("4711"))]);
		assert_eq!(found.unwrap().unwrap().current(), 3);
		assert!(keys(&[]).unwrap().is_none());
		assert!(keys(&[("cache_salt", json!({"current": 3}))]).is_err());
	}
}
