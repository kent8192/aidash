//! Existing deployment variables participate in Reinhardt's settings composition.
use aidash_domain::workload::DatabaseAuthMode;
use indexmap::IndexMap;
use reinhardt::conf::settings::sources::{ConfigSource, ScopedSource, SourceError};
use serde_json::{Value, json};

pub struct LegacyEnvironment {
	oidc_configured: bool,
	database_auth_mode: Option<DatabaseAuthMode>,
	expected_database_role: Option<String>,
}

impl LegacyEnvironment {
	#[allow(dead_code)]
	pub fn new(oidc_configured: bool) -> Self {
		Self {
			oidc_configured,
			database_auth_mode: None,
			expected_database_role: None,
		}
	}

	pub fn with_database_auth(
		oidc_configured: bool,
		database_auth_mode: Option<DatabaseAuthMode>,
		expected_database_role: Option<String>,
	) -> Self {
		Self {
			oidc_configured,
			database_auth_mode,
			expected_database_role,
		}
	}
}

impl ConfigSource for LegacyEnvironment {
	fn load(&self) -> Result<IndexMap<String, Value>, SourceError> {
		values_with_context(
			|name| std::env::var(name).ok(),
			self.oidc_configured,
			self.database_auth_mode,
			self.expected_database_role.as_deref(),
		)
	}

	fn load_scoped(&self) -> Result<ScopedSource, SourceError> {
		Ok(ScopedSource {
			values: self.load()?,
			interpolation_file: None,
		})
	}

	fn priority(&self) -> u8 {
		55
	}

	fn description(&self) -> String {
		"Aidash deployment environment".into()
	}
}

#[cfg(test)]
fn values_with_oidc(
	read: impl Fn(&str) -> Option<String>,
	oidc_configured: bool,
) -> Result<IndexMap<String, Value>, SourceError> {
	values_with_context(read, oidc_configured, None, None)
}

fn values_with_context(
	read: impl Fn(&str) -> Option<String>,
	oidc_configured: bool,
	configured_auth_mode: Option<DatabaseAuthMode>,
	configured_expected_role: Option<&str>,
) -> Result<IndexMap<String, Value>, SourceError> {
	let mut node = serde_json::Map::new();
	for (key, name) in [
		("id", "AIDASH_DEPLOYMENT_ID"),
		("endpoint", "AIDASH_ENDPOINT"),
		("nats_url", "NATS_URL"),
		("worker_count", "AIDASH_WORKER_SLOTS"),
		("probe_listen", "AIDASH_PROBE_LISTEN"),
	] {
		if let Some(value) = read(name) {
			node.insert(key.into(), Value::String(value));
		}
	}
	if let Some(value) = read("AIDASH_SHARED_TASK_PODS_ALLOWED") {
		let allowed = value.parse::<bool>().map_err(|_| {
			SourceError::Parse("AIDASH_SHARED_TASK_PODS_ALLOWED must be true or false".into())
		})?;
		node.insert("scratch_shared_pods_allowed".into(), json!(allowed));
	}
	if let Some(value) = read("AIDASH_WEB_DIR") {
		let path = std::path::PathBuf::from(value);
		// The legacy CLI resolves this variable relative to its working directory.
		let path = if path.is_absolute() {
			path
		} else {
			std::env::current_dir()?.join(path)
		};
		node.insert("web_dir".into(), json!(path));
	}
	let mut workload = serde_json::Map::new();
	if let Some(file) = read("AIDASH_WORKLOAD_ISSUER_FILE") {
		workload.insert("issuer_file".into(), Value::String(file));
	}
	let env_auth_mode = match read("AIDASH_DATABASE_AUTH_MODE") {
		Some(raw) => {
			let parsed =
				DatabaseAuthMode::parse(&raw).map_err(|err| SourceError::Parse(err.to_string()))?;
			workload.insert(
				"database_auth_mode".into(),
				Value::String(parsed.as_str().into()),
			);
			Some(parsed)
		}
		None => None,
	};
	let env_expected_role = read("AIDASH_EXPECTED_DATABASE_ROLE");
	if let Some(role) = &env_expected_role {
		workload.insert("expected_database_role".into(), Value::String(role.clone()));
	}
	let effective_mode = env_auth_mode
		.or(configured_auth_mode)
		.unwrap_or(DatabaseAuthMode::WorkloadCertificate);
	let effective_role = env_expected_role.as_deref().or(configured_expected_role);
	let mut core = serde_json::Map::new();
	if let Some(key) = read("REINHARDT_SECRET_KEY") {
		core.insert("secret_key".into(), Value::String(key));
	}
	if let Some(url) = read("DATABASE_URL") {
		core.insert(
			"databases".into(),
			json!({"default": database_for(&url, effective_mode, effective_role)?}),
		);
	}
	let mut oidc = serde_json::Map::new();
	for (key, name) in [
		("issuer", "AIDASH_OIDC_ISSUER"),
		("client_id", "AIDASH_OIDC_CLIENT_ID"),
		("client_secret", "AIDASH_OIDC_CLIENT_SECRET"),
		("public_origin", "AIDASH_OIDC_PUBLIC_ORIGIN"),
	] {
		if let Some(value) = read(name) {
			oidc.insert(key.into(), Value::String(value));
		}
	}
	// Lifetime tuning must not enable an otherwise absent OIDC provider.
	if oidc_configured || !oidc.is_empty() {
		for (key, name) in [
			(
				"session_absolute_seconds",
				"AIDASH_OIDC_SESSION_ABSOLUTE_SECONDS",
			),
			("session_idle_seconds", "AIDASH_OIDC_SESSION_IDLE_SECONDS"),
		] {
			if let Some(value) = read(name) {
				oidc.insert(key.into(), Value::String(value));
			}
		}
	}
	let mut kubernetes = serde_json::Map::new();
	for (key, name) in [
		("namespace", "AIDASH_KUBERNETES_NAMESPACE"),
		("release", "AIDASH_KUBERNETES_RELEASE"),
		("endpoint", "AIDASH_KUBERNETES_API"),
		("ca_file", "AIDASH_KUBERNETES_CA_FILE"),
		("token_file", "AIDASH_KUBERNETES_TOKEN_FILE"),
	] {
		if let Some(value) = read(name) {
			kubernetes.insert(key.into(), Value::String(value));
		}
	}
	if kubernetes.contains_key("namespace") || kubernetes.contains_key("release") {
		// Helm exports these only on servers with observations enabled. Keep
		// partial configuration visible so settings validation rejects it.
		kubernetes.insert("enabled".into(), Value::Bool(true));
	}
	let mut preview = serde_json::Map::new();
	for (key, name) in [
		("domain", "AIDASH_PREVIEW_DOMAIN"),
		("listen", "AIDASH_PREVIEW_LISTEN"),
		("public_port", "AIDASH_PREVIEW_PUBLIC_PORT"),
		("pod_port", "AIDASH_PREVIEW_POD_PORT"),
		("handover_port", "AIDASH_PREVIEW_HANDOVER_PORT"),
	] {
		if let Some(value) = read(name) {
			preview.insert(key.into(), Value::String(value));
		}
	}
	if let Some(value) = read("AIDASH_PREVIEW_IN_PROCESS") {
		// A value that is not a boolean stays text, so settings deserialization
		// refuses it instead of this layer reading it as false.
		let in_process = match value.trim().to_ascii_lowercase().as_str() {
			"true" | "1" => Value::Bool(true),
			"false" | "0" => Value::Bool(false),
			_ => Value::String(value),
		};
		preview.insert("in_process".into(), in_process);
	}
	let mut result = IndexMap::new();
	if !workload.is_empty() {
		result.insert("workload".into(), Value::Object(workload));
	}
	if !preview.is_empty() {
		result.insert("preview".into(), Value::Object(preview));
	}
	if !node.is_empty() {
		result.insert("deployment".into(), Value::Object(node));
	}
	if !core.is_empty() {
		result.insert("core".into(), Value::Object(core));
	}
	if !kubernetes.is_empty() {
		result.insert("kubernetes".into(), Value::Object(kubernetes));
	}
	if !oidc.is_empty() {
		result.insert("dashboard".into(), json!({"oidc": oidc}));
	}
	if let Some(value) = read("AIDASH_KEYLESS_PRIVATE_ORIGINS") {
		// A comma-separated list; settings validation rejects malformed origins.
		let origins: Vec<&str> = value
			.split(',')
			.map(str::trim)
			.filter(|origin| !origin.is_empty())
			.collect();
		result.insert(
			"keyless_endpoints".into(),
			json!({"permitted_private_origins": origins}),
		);
	}
	if let Some(value) = read("AIDASH_DEMO_DATA_ENABLED") {
		// A value that is not a boolean stays text, so settings deserialization
		// refuses it instead of this layer reading it as false.
		let enabled = match value.trim().to_ascii_lowercase().as_str() {
			"true" | "1" => Value::Bool(true),
			"false" | "0" => Value::Bool(false),
			_ => Value::String(value),
		};
		result.insert("demo_data".into(), json!({"enabled": enabled}));
	}
	if let Some(url) = read("AIDASH_REDIS_URL")
		.or_else(|| read("REDIS_URL"))
		.map(|value| value.trim().to_owned())
		.filter(|value| !value.is_empty())
	{
		result.insert("cache".into(), json!({"backend": "redis", "location": url}));
	}
	if let Some(value) = read("AIDASH_CACHE_HISTORY_GENERATION") {
		let generation = value.trim().parse::<u64>().map_err(|_| {
			SourceError::Parse("AIDASH_CACHE_HISTORY_GENERATION must be a positive integer".into())
		})?;
		result.insert(
			"journal_cache".into(),
			json!({"history_generation": generation}),
		);
	}
	Ok(result)
}

#[cfg(test)]
fn values(read: impl Fn(&str) -> Option<String>) -> Result<IndexMap<String, Value>, SourceError> {
	values_with_oidc(read, false)
}

#[cfg(test)]
fn database(value: &str) -> Result<Value, SourceError> {
	database_for(value, DatabaseAuthMode::WorkloadCertificate, None)
}

fn database_for(
	value: &str,
	mode: DatabaseAuthMode,
	expected_role: Option<&str>,
) -> Result<Value, SourceError> {
	let invalid = || match mode {
		DatabaseAuthMode::WorkloadCertificate => SourceError::Parse(
			"DATABASE_URL must use PostgreSQL certificate authentication with verify-full".into(),
		),
		DatabaseAuthMode::CloudSqlIam => SourceError::Parse(
			"DATABASE_URL must use passwordless Cloud SQL IAM authentication".into(),
		),
		DatabaseAuthMode::Local => {
			SourceError::Parse("DATABASE_URL must be a valid local PostgreSQL URL".into())
		}
	};
	let url = crate::database::workload::validate_address(value, mode, expected_role)
		.map_err(|_| invalid())?;
	let decode = |value: &str| {
		percent_encoding::percent_decode_str(value)
			.decode_utf8()
			.map(|value| value.into_owned())
			.map_err(|_| invalid())
	};
	let options: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
	// Keep the path encoded while Reinhardt DatabaseConfig::to_url appends name
	// verbatim. Decoding here reinterprets percent escapes and URL delimiters.
	// Use a logical name once the framework encodes the database path on output:
	// https://github.com/kent8192/reinhardt-web/issues/6645
	let mut map = serde_json::Map::from_iter([
		("engine".into(), json!("postgresql")),
		(
			"name".into(),
			json!(url.path().strip_prefix('/').unwrap_or(url.path())),
		),
		(
			"user".into(),
			json!(if url.username().is_empty() {
				None
			} else {
				Some(decode(url.username())?)
			}),
		),
		("host".into(), json!(url.host_str())),
		("port".into(), json!(url.port())),
		("options".into(), json!(options)),
	]);
	if mode == DatabaseAuthMode::Local
		&& let Some(password) = url.password()
	{
		map.insert("password".into(), json!(decode(password)?));
	}
	Ok(Value::Object(map))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::identity::serializers::settings::DashboardSettings;
	use reinhardt::conf::settings::{
		builder::SettingsBuilder, scoped::ScopedSettings, sources::DefaultSource,
	};

	fn composed_dashboard(data: IndexMap<String, Value>, dashboard: Value) -> ScopedSettings {
		let mut legacy = DefaultSource::new();
		for (name, value) in data {
			legacy = legacy.with_value(&name, value);
		}
		SettingsBuilder::new()
			.add_source(DefaultSource::new().with_value("dashboard", dashboard))
			.add_source(legacy)
			.build_scoped()
			.unwrap()
	}

	#[rstest::rstest]
	#[case::absolute("AIDASH_OIDC_SESSION_ABSOLUTE_SECONDS")]
	#[case::idle("AIDASH_OIDC_SESSION_IDLE_SECONDS")]
	fn session_tuning_does_not_enable_dashboard_oidc(#[case] tuning: &str) {
		// Arrange: an installation without a provider retains its optional OIDC node.
		let data = values(|name| (name == tuning).then(|| "3600".into())).unwrap();
		// Act and Assert: tuning alone must not create incomplete provider settings.
		assert!(!data.contains_key("dashboard"));
		let settings = composed_dashboard(data, json!({}));
		assert!(
			settings
				.require_path::<DashboardSettings>(&["dashboard"])
				.unwrap()
				.oidc
				.is_none()
		);
	}

	#[rstest::rstest]
	#[case::issuer("AIDASH_OIDC_ISSUER")]
	#[case::client("AIDASH_OIDC_CLIENT_ID")]
	#[case::secret("AIDASH_OIDC_CLIENT_SECRET")]
	#[case::origin("AIDASH_OIDC_PUBLIC_ORIGIN")]
	fn provider_variables_retain_session_tuning_and_partial_validation(#[case] provider: &str) {
		// Arrange: every legacy provider field still activates normal validation.
		let data = values(|name| match name {
			"AIDASH_OIDC_SESSION_ABSOLUTE_SECONDS" => Some("3600".into()),
			"AIDASH_OIDC_SESSION_IDLE_SECONDS" => Some("900".into()),
			name if name == provider => Some("provider-fixture".into()),
			_ => None,
		})
		.unwrap();
		// Assert: lifetimes are retained without supplying absent credentials.
		assert_eq!(
			data["dashboard"]["oidc"]["session_absolute_seconds"],
			"3600"
		);
		assert_eq!(data["dashboard"]["oidc"]["session_idle_seconds"], "900");
		assert_eq!(data["dashboard"]["oidc"].as_object().unwrap().len(), 3);
		let settings = composed_dashboard(data, json!({}));
		assert!(settings.has_path(&["dashboard", "oidc"]));
		assert!(
			settings
				.require_path::<DashboardSettings>(&["dashboard"])
				.is_err()
		);
	}

	#[rstest::rstest]
	fn configured_oidc_accepts_lifetime_overrides_without_legacy_provider_variables() {
		// Arrange: files or native settings already supplied the provider.
		let data = values_with_oidc(
			|name| match name {
				"AIDASH_OIDC_SESSION_ABSOLUTE_SECONDS" => Some("3600".into()),
				"AIDASH_OIDC_SESSION_IDLE_SECONDS" => Some("900".into()),
				_ => None,
			},
			true,
		)
		.unwrap();
		// Assert: deep composition can override lifetimes while retaining credentials.
		assert_eq!(
			data["dashboard"]["oidc"],
			json!({
				"session_absolute_seconds": "3600", "session_idle_seconds": "900"
			})
		);
		let settings = composed_dashboard(
			data,
			json!({"oidc": {
				"client_id":"configured-client", "client_secret":"fixture-secret",
				"public_origin":"https://dashboard.example.test"
			}}),
		);
		let oidc = settings
			.require_path::<DashboardSettings>(&["dashboard"])
			.unwrap()
			.oidc
			.unwrap();
		assert_eq!(oidc.client_id, "configured-client");
		assert_eq!(oidc.client_secret, "fixture-secret");
		assert_eq!(oidc.session_absolute_seconds, 3600);
		assert_eq!(oidc.session_idle_seconds, 900);
	}

	#[rstest::rstest]
	#[case::space("tenant%20db", "tenant db")]
	#[case::unicode("tenant%E6%97%A5%E6%9C%AC", "tenant日本")]
	#[case::literal_escape("tenant%252Fdb", "tenant%2Fdb")]
	#[case::query_delimiter("tenant%3Fdb", "tenant?db")]
	#[case::fragment_delimiter("tenant%23db", "tenant#db")]
	fn legacy_database_names_preserve_the_postgresql_driver_target(
		#[case] path: &str,
		#[case] expected: &str,
	) {
		// Arrange: compose the same native database settings used by CLI/runtime.
		let input = format!("postgres://fixture@localhost:5433/{path}?sslmode=verify-full");
		let composed: reinhardt::conf::settings::DatabaseConfig =
			serde_json::from_value(database(&input).unwrap()).unwrap();

		// Act: parse the exact URL returned by the framework, as the driver does.
		let options: sqlx::postgres::PgConnectOptions = composed.to_url().parse().unwrap();

		// Assert: the database identity is decoded once, including literal escapes.
		assert_eq!(options.get_database(), Some(expected));
		assert_eq!(options.get_username(), "fixture");
		assert_eq!(options.get_port(), 5433);
	}

	#[rstest::rstest]
	fn deployment_variables_preserve_workload_login_and_options() {
		let data = values(|name| match name {
            "DATABASE_URL" => Some("postgres://aidash_worker@localhost:5433/aidash?sslmode=verify-full&application_name=worker".into()),
            "AIDASH_DEPLOYMENT_ID" => Some("aidash://test".into()),
            "AIDASH_WORKER_SLOTS" => Some("2".into()),
            _ => None,
        }).unwrap();
		let db = &data["core"]["databases"]["default"];
		assert!(db.get("password").is_none());
		assert_eq!(db["user"], "aidash_worker");
		assert_eq!(db["port"], 5433);
		assert_eq!(db["options"]["sslmode"], "verify-full");
		assert_eq!(db["options"]["application_name"], "worker");
		assert_eq!(data["deployment"]["worker_count"], "2");
		assert!(!data.contains_key("dashboard"));
	}

	#[rstest::rstest]
	#[case::true_text(Some("true"), Some(true))]
	#[case::one(Some("1"), Some(true))]
	#[case::false_text(Some("false"), Some(false))]
	#[case::absent(None, None)]
	fn demo_data_enabled_participates_in_settings_composition(
		#[case] variable: Option<&str>,
		#[case] expected: Option<bool>,
	) {
		use crate::apps::identity::serializers::demo_data_settings::DemoDataSettings;
		// Arrange: the migration Job exports AIDASH_DEMO_DATA_ENABLED.
		let data = values(|name| match name {
			"AIDASH_DEMO_DATA_ENABLED" => variable.map(str::to_owned),
			_ => None,
		})
		.unwrap();
		// Act: deserialize the fragment the composed settings consume.
		let settings = data
			.get("demo_data")
			.map(|value| serde_json::from_value::<DemoDataSettings>(value.clone()).unwrap());
		// Assert: only an explicit value overrides the default, which is off.
		assert_eq!(settings.map(|settings| settings.enabled), expected);
	}

	#[rstest::rstest]
	fn malformed_demo_data_enabled_fails_settings_deserialization() {
		use crate::apps::identity::serializers::demo_data_settings::DemoDataSettings;
		let data =
			values(|name| (name == "AIDASH_DEMO_DATA_ENABLED").then(|| "maybe".into())).unwrap();
		assert!(serde_json::from_value::<DemoDataSettings>(data["demo_data"].clone()).is_err());
	}

	#[rstest::rstest]
	#[case::listed(Some(" http://ollama.lan:11434 , https://models.lan:443,"), Some(&["http://ollama.lan:11434", "https://models.lan"][..]))]
	#[case::absent(None, None)]
	fn keyless_private_origins_participate_in_settings_composition(
		#[case] variable: Option<&str>,
		#[case] expected: Option<&[&str]>,
	) {
		// Arrange: Helm joins keylessEndpoints.permittedPrivateOrigins with commas.
		let data = values(|name| match name {
			"AIDASH_KEYLESS_PRIVATE_ORIGINS" => variable.map(str::to_owned),
			_ => None,
		})
		.unwrap();
		// Act: deserialize the same fragment consumed by composed settings.
		let settings: crate::apps::identity::serializers::keyless_endpoints::KeylessEndpointSettings =
			serde_json::from_value(
				data.get("keyless_endpoints").cloned().unwrap_or(json!({})),
			)
			.unwrap();
		// Assert: entries are trimmed, then normalized origins are permitted.
		let origins = settings.origins().unwrap();
		match expected {
			Some(expected) => {
				for origin in expected {
					assert!(origins.permits(origin), "{origin} should be permitted");
				}
			}
			None => {
				assert!(settings.permitted_private_origins.is_empty());
				assert_eq!(origins, aidash_domain::keyless::PermittedOrigins::default());
			}
		}
	}

	#[rstest::rstest]
	fn malformed_keyless_private_origins_fail_settings_validation() {
		let data = values(|name| match name {
			"AIDASH_KEYLESS_PRIVATE_ORIGINS" => Some("http://ollama.lan/v1".into()),
			_ => None,
		})
		.unwrap();
		let settings: crate::apps::identity::serializers::keyless_endpoints::KeylessEndpointSettings =
			serde_json::from_value(data["keyless_endpoints"].clone()).unwrap();
		use reinhardt::conf::settings::{fragment::SettingsValidation, profile::Profile};
		assert!(settings.validate(&Profile::Development).is_err());
	}

	#[rstest::rstest]
	#[case::helm(Some("aidash"), Some("production"), true)]
	#[case::namespace_only(Some("aidash"), None, true)]
	#[case::release_only(None, Some("production"), true)]
	#[case::disabled(None, None, false)]
	fn helm_observations_participate_in_settings_composition(
		#[case] namespace: Option<&str>,
		#[case] release: Option<&str>,
		#[case] enabled: bool,
	) {
		// Arrange: use the variables rendered by the server Helm workload.
		let data = values(|name| match name {
			"AIDASH_KUBERNETES_NAMESPACE" => namespace.map(str::to_owned),
			"AIDASH_KUBERNETES_RELEASE" => release.map(str::to_owned),
			_ => None,
		})
		.unwrap();
		// Act: deserialize the same fragment consumed by composed settings.
		let settings: crate::apps::operations::serializers::settings::KubernetesSettings =
			serde_json::from_value(data.get("kubernetes").cloned().unwrap_or(json!({}))).unwrap();
		// Assert: absent Helm variables preserve the disabled default; partial
		// configuration remains enabled and is rejected by fragment validation.
		assert_eq!(settings.enabled, enabled);
		assert_eq!(settings.namespace, namespace.unwrap_or_default());
		assert_eq!(settings.release, release.unwrap_or_default());
		use reinhardt::conf::settings::{fragment::SettingsValidation, profile::Profile};
		assert_eq!(
			settings.validate(&Profile::Development).is_ok(),
			!enabled || (namespace.is_some() && release.is_some())
		);
	}

	#[rstest::rstest]
	#[case::defaults(None, None, None, true)]
	#[case::api(Some("https://cluster.example.test"), None, None, true)]
	#[case::ca(None, Some("/run/fixture/ca.crt"), None, true)]
	#[case::token(None, None, Some("/run/fixture/token"), true)]
	#[case::custom(
		Some("https://cluster.example.test"),
		Some("/run/fixture/ca.crt"),
		Some("/run/fixture/token"),
		true
	)]
	#[case::transport_only(
		Some("https://cluster.example.test"),
		Some("/run/fixture/ca.crt"),
		Some("/run/fixture/token"),
		false
	)]
	fn kubernetes_transport_overrides_preserve_composed_defaults(
		#[case] endpoint: Option<&str>,
		#[case] ca_file: Option<&str>,
		#[case] token_file: Option<&str>,
		#[case] observations: bool,
	) {
		// Arrange: transport-only variables must not enable observations.
		let data = values(|name| match name {
			"AIDASH_KUBERNETES_NAMESPACE" => observations.then(|| "fixture".into()),
			"AIDASH_KUBERNETES_RELEASE" => observations.then(|| "migration".into()),
			"AIDASH_KUBERNETES_API" => endpoint.map(str::to_owned),
			"AIDASH_KUBERNETES_CA_FILE" => ca_file.map(str::to_owned),
			"AIDASH_KUBERNETES_TOKEN_FILE" => token_file.map(str::to_owned),
			_ => None,
		})
		.unwrap();
		// Act
		let settings: crate::apps::operations::serializers::settings::KubernetesSettings =
			serde_json::from_value(data["kubernetes"].clone()).unwrap();
		// Assert: omitted transport fields retain their in-cluster defaults.
		assert_eq!(settings.enabled, observations);
		assert_eq!(
			settings.endpoint,
			endpoint.unwrap_or("https://kubernetes.default.svc")
		);
		assert_eq!(
			settings.ca_file,
			ca_file.unwrap_or("/var/run/secrets/kubernetes.io/serviceaccount/ca.crt")
		);
		assert_eq!(
			settings.token_file,
			token_file.unwrap_or("/var/run/secrets/kubernetes.io/serviceaccount/token")
		);
		use reinhardt::conf::settings::{fragment::SettingsValidation, profile::Profile};
		assert!(settings.validate(&Profile::Development).is_ok());
	}

	#[rstest::rstest]
	fn invalid_database_urls_do_not_expose_credentials() {
		for value in [
			"https://secret:password@example.test/database",
			"postgres://worker:password@example.test/database",
			"postgres://worker@example.test/database?password=hidden",
			"postgres://worker@example.test/database?ssl-mode=disable",
		] {
			let error = database(value).unwrap_err();
			assert_eq!(
				error.to_string(),
				"Parse error: DATABASE_URL must use PostgreSQL certificate authentication with verify-full"
			);
		}
	}

	#[rstest::rstest]
	fn optional_redis_and_history_generation_map_into_cache_settings() {
		let absent = values(|_| None).unwrap();
		assert!(!absent.contains_key("cache"));
		assert!(!absent.contains_key("journal_cache"));

		let redis_only = values(|name| match name {
			"REDIS_URL" => Some("redis://127.0.0.1:6379".into()),
			_ => None,
		})
		.unwrap();
		assert_eq!(
			redis_only["cache"],
			json!({"backend": "redis", "location": "redis://127.0.0.1:6379"})
		);

		let preferred = values(|name| match name {
			"AIDASH_REDIS_URL" => Some("rediss://cache.internal:6380".into()),
			"REDIS_URL" => Some("redis://127.0.0.1:6379".into()),
			"AIDASH_CACHE_HISTORY_GENERATION" => Some("4".into()),
			_ => None,
		})
		.unwrap();
		assert_eq!(
			preferred["cache"],
			json!({"backend": "redis", "location": "rediss://cache.internal:6380"})
		);
		assert_eq!(preferred["journal_cache"], json!({"history_generation": 4}));
	}

	#[rstest::rstest]
	fn cloud_sql_iam_and_local_auth_modes_compose_from_legacy_env() {
		let iam = values(|name| {
			match name {
			"AIDASH_DATABASE_AUTH_MODE" => Some("cloud_sql_iam".into()),
			"AIDASH_EXPECTED_DATABASE_ROLE" => Some("aidash_server".into()),
			"DATABASE_URL" => Some(
				"postgres://aidash-server%40proj.iam@localhost/aidash?host=/cloudsql/proj:us-central1:db"
					.into(),
			),
			_ => None,
		}
		})
		.unwrap();
		assert_eq!(iam["workload"]["database_auth_mode"], "cloud_sql_iam");
		assert_eq!(iam["workload"]["expected_database_role"], "aidash_server");
		assert_eq!(
			iam["core"]["databases"]["default"]["user"],
			"aidash-server@proj.iam"
		);

		let iam_with_password = values(|name| match name {
			"AIDASH_DATABASE_AUTH_MODE" => Some("cloud_sql_iam".into()),
			"DATABASE_URL" => {
				Some("postgres://aidash-server%40proj.iam:secret@10.0.0.3:5432/aidash".into())
			}
			_ => None,
		});
		assert!(iam_with_password.is_err());

		let local = values(|name| match name {
			"AIDASH_DATABASE_AUTH_MODE" => Some("local".into()),
			"DATABASE_URL" => Some(
				"postgres://aidash_server:devpass@127.0.0.1:5432/aidash?sslmode=disable".into(),
			),
			_ => None,
		})
		.unwrap();
		assert_eq!(local["workload"]["database_auth_mode"], "local");
		assert_eq!(local["core"]["databases"]["default"]["password"], "devpass");
	}
}
