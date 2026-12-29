//! Settings module for server
//!
//! This module provides environment-specific settings configuration using TOML files.
//!
//! ## Configuration Structure
//!
//! Settings are loaded from TOML files in the `settings/` directory:
//! - `base.toml` - Common settings across all environments
//! - `local.toml` - Local development settings
//! - `staging.toml` - Staging environment settings
//! - `production.toml` - Production environment settings
//!
//! ## Priority Order
//!
//! Settings are merged with the following priority (highest to lowest):
//! 1. Environment variables with `REINHARDT_` prefix
//! 2. Managed public Deployment, Provider Credential and GCIP JSON, when configured
//! 3. Environment-specific TOML file (e.g., `production.toml`)
//! 4. Base TOML file (`base.toml`)
//! 5. Default values
//!
//! GCP startup supplies `AIDASH_PROVIDER_CREDENTIAL_SETTINGS` as the path to a
//! read-only descriptor file containing only the Provider Credential section.
//! The fingerprint key stays in its referenced environment variable.
//! `AIDASH_DEPLOYMENT_SETTINGS` names a public JSON descriptor containing only
//! `deployment.offering` and an optional initial `deployment.key.kms` reference.
//!
//! ## Environment Selection
//!
//! The environment is determined by the `REINHARDT_ENV` environment variable:
//! - `local` or `development` → loads `local.toml`
//! - `staging` → loads `staging.toml`
//! - `production` → loads `production.toml`
//!
//! If `REINHARDT_ENV` is not set, it defaults to `local`.
//!
//! ## Environment Variable Interpolation
//!
//! `TomlFileSource` interpolates `${VAR}` syntax inside TOML string values
//! by default (since reinhardt-web v0.1.0-rc.27). The `${...}` syntax is
//! not valid in non-string TOML literals. Supported forms:
//!
//! - `${VAR}` — required; settings load fails if `VAR` is unset
//! - `${VAR:-default}` — falls back to `default` when `VAR` is unset
//! - `${VAR:?message}` — settings load fails with `message` when `VAR` is unset
//!
//! Interpolated strings are typed-coerced at deserialization time, so
//! `pool_size = "${DB_POOL_SIZE:-10}"` resolves directly to the field's
//! declared Rust type (e.g. `u16`) without manual parsing.

use crate::apps::execution::serializers::cache_salt::CacheSaltSettings;
use crate::apps::execution::serializers::research_providers::ResearchProviderSettings;
use crate::apps::execution::serializers::{
	preview::PreviewSettings, preview_limits::PreviewLimitSettings,
};
use crate::apps::identity::serializers::demo_data_settings::DemoDataSettings;
use crate::apps::identity::serializers::keyless_endpoints::KeylessEndpointSettings;
use crate::apps::identity::serializers::provider_credentials::ManagedSource;
use crate::apps::identity::serializers::provider_credentials::Settings as ProviderCredentialSettings;
use crate::apps::identity::serializers::settings::DashboardSettings;
use crate::apps::identity::serializers::tenancy_settings::TenancySettings;
use crate::apps::operations::serializers::deployment::DeploymentSettings;
use crate::apps::operations::serializers::settings::KubernetesSettings;
use crate::apps::registry::workbench::serializers::test_limit_ceilings::WorkbenchTestLimitSettings;
use crate::apps::workspaces::serializers::duty_settings::DutySettings;
use crate::config::marketplace::MarketplaceSettings;
use reinhardt::conf::settings::PendingSettings;
use reinhardt::conf::settings::builder::{BuildError, SettingsBuilder};
use reinhardt::conf::settings::profile::Profile;
use reinhardt::conf::settings::scoped::ScopedSettings;
use reinhardt::conf::settings::sources::{DefaultSource, HighPriorityEnvSource, TomlFileSource};
use reinhardt::settings;
use std::env;

mod deployment;

#[settings(fragment = true, section = "workload", validate = false)]
pub struct WorkloadSettings {
	#[setting(optional)]
	pub issuer_file: String,
	#[setting(
		default = "aidash_domain::workload::DatabaseAuthMode::WorkloadCertificate",
		leaf
	)]
	pub database_auth_mode: aidash_domain::workload::DatabaseAuthMode,
	#[setting(optional)]
	pub expected_database_role: String,
}
impl reinhardt::conf::settings::fragment::SettingsValidation for WorkloadSettings {
	fn validate(&self, _: &Profile) -> reinhardt::conf::settings::validation::ValidationResult {
		if !self.expected_database_role.trim().is_empty()
			&& aidash_domain::workload::resolve_aidash_database_role(
				"",
				Some(&self.expected_database_role),
			)
			.is_err()
		{
			return Err(
				reinhardt::conf::settings::validation::ValidationError::Constraint(format!(
					"workload.expected_database_role '{}' is not a known Aidash database role",
					self.expected_database_role
				)),
			);
		}
		Ok(())
	}
}

/// `[journal_cache]`: retention generation for cross-request Subnode Journal and
/// Binding snapshot caching (ADR 0116). Bump `history_generation` after a
/// database restore or history replacement that reuses sequence numbers.
#[settings(fragment = true, section = "journal_cache", validate = false)]
pub struct JournalCacheSettings {
	#[setting(default = "1")]
	pub history_generation: u64,
}
impl reinhardt::conf::settings::fragment::SettingsValidation for JournalCacheSettings {
	fn validate(&self, _: &Profile) -> reinhardt::conf::settings::validation::ValidationResult {
		if self.history_generation == 0 {
			return Err(
				reinhardt::conf::settings::validation::ValidationError::Constraint(
					"journal_cache.history_generation must be at least 1".into(),
				),
			);
		}
		Ok(())
	}
}

// Add fragments to extend settings: e.g. `#[settings(core: CoreSettings | cache: CacheSettings)]`
#[settings(core: CoreSettings | contacts: ContactSettings | migrations: MigrationSettings | cache: CacheSettings | journal_cache: JournalCacheSettings | dashboard: DashboardSettings | kubernetes: KubernetesSettings | provider_credentials: ProviderCredentialSettings | cache_salt: CacheSaltSettings | keyless_endpoints: KeylessEndpointSettings | tenancy: TenancySettings | demo_data: DemoDataSettings | research_providers: ResearchProviderSettings | preview: PreviewSettings | preview_limits: PreviewLimitSettings | workbench_test_limits: WorkbenchTestLimitSettings | duties: DutySettings | deployment: DeploymentSettings | marketplace: MarketplaceSettings | workload: WorkloadSettings)]
pub struct ProjectSettings;

/// Get settings based on environment variable
///
/// Reads the REINHARDT_ENV environment variable to determine which settings to load.
/// Defaults to "local" if not set.
///
/// # Examples
///
/// ```no_run
/// use aidash_server::config::settings::get_settings;
///
/// let settings = get_settings().expect("settings sources should load");
/// ```
///
/// # Errors
///
/// Returns an error when a settings source cannot be loaded or parsed.
pub fn get_settings() -> Result<PendingSettings<ProjectSettings>, BuildError> {
	settings_builder()?.build_pending_composed::<ProjectSettings>()
}

/// Merge settings without expanding unselected runtime secrets.
pub fn get_scoped_settings() -> Result<ScopedSettings, BuildError> {
	settings_builder()?.build_scoped()
}

/// The settings profile `REINHARDT_ENV` selects; `local` when unset.
pub fn profile() -> Profile {
	Profile::parse(&profile_name())
}

fn profile_name() -> String {
	env::var("REINHARDT_ENV").unwrap_or_else(|_| "local".to_string())
}

fn settings_builder() -> Result<SettingsBuilder, BuildError> {
	let profile_str = profile_name();

	// Resolve the managed project root independently of the caller's working directory.
	let base_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
	let settings_dir = env::var_os("REINHARDT_SETTINGS_DIR")
		.map(std::path::PathBuf::from)
		.unwrap_or_else(|| base_dir.join("settings"));
	let managed = env::var_os("AIDASH_PROVIDER_CREDENTIAL_SETTINGS").map(std::path::PathBuf::from);
	let deployment = env::var_os("AIDASH_DEPLOYMENT_SETTINGS").map(std::path::PathBuf::from);
	let extension = crate::bootstrap::build::current().extension;

	// Presence inspection does not interpolate unselected runtime credentials.
	let scoped = extension
		.settings(managed_settings_builder(
			&profile_str,
			&base_dir,
			&settings_dir,
			managed.as_deref(),
			deployment.as_deref(),
		))
		.add_source(HighPriorityEnvSource::new().with_prefix("REINHARDT_"))
		.build_scoped()?;
	if env::var_os("AIDASH_API_TOKEN").is_some()
		|| env::var_os("REINHARDT_DEPLOYMENT__API_TOKEN").is_some()
		|| scoped.has_path(&["deployment", "api_token"])
	{
		return Err(BuildError::Validation(
			"AIDASH_API_TOKEN and deployment.api_token were removed. Sign in as a Deployment Administrator or use manage issue-deployment-administrator-token --identity <UUID> from the host.".into(),
		));
	}
	let configured = scoped.has_path(&["dashboard", "oidc"]);
	let auth_mode = scoped
		.optional_path::<aidash_domain::workload::DatabaseAuthMode>(&[
			"workload",
			"database_auth_mode",
		])
		.map_err(|error| BuildError::Validation(error.to_string()))?;
	let expected_role = scoped
		.optional_path::<String>(&["workload", "expected_database_role"])
		.map_err(|error| BuildError::Validation(error.to_string()))?;
	Ok(extension
		.settings(managed_settings_builder(
			&profile_str,
			&base_dir,
			&settings_dir,
			managed.as_deref(),
			deployment.as_deref(),
		))
		.add_source(super::legacy_env::LegacyEnvironment::with_database_auth(
			configured,
			auth_mode,
			expected_role,
		))
		.add_source(HighPriorityEnvSource::new().with_prefix("REINHARDT_")))
}

fn managed_settings_builder(
	profile: &str,
	base_dir: &std::path::Path,
	settings_dir: &std::path::Path,
	managed: Option<&std::path::Path>,
	deployment: Option<&std::path::Path>,
) -> SettingsBuilder {
	let builder = file_settings_builder(profile, base_dir, settings_dir);
	let builder = if let Some(path) = managed {
		builder
			.add_source(crate::apps::identity::serializers::provider_credentials::ResetManagedStore)
			.add_source(ManagedSource::new(path))
	} else {
		builder
	};
	if let Some(path) = deployment {
		builder.add_source(deployment::ManagedSource::new(path))
	} else {
		builder
	}
}

fn file_settings_builder(
	profile_name: &str,
	base_dir: &std::path::Path,
	settings_dir: &std::path::Path,
) -> SettingsBuilder {
	let file_profile = match profile_name {
		"development" => "local",
		name => name,
	};
	// Build settings by merging sources in priority order.
	// The composed and scoped paths use deep merging, so a
	// single key in `production.toml` overrides only that key — sibling
	// entries inside the same nested table inherit from `base.toml`.
	SettingsBuilder::new()
		.profile(Profile::parse(profile_name))
        // Lowest priority: Default values
        .add_source(
            DefaultSource::new()
                .with_value("core", serde_json::json!({ "base_dir": base_dir, "installed_apps": crate::bootstrap::build::current().installed_apps() }))
                // Initialize the standard REST scaffold contact defaults.
                .with_value("contacts", serde_json::json!({}))
                // Initialize optional Aidash fragments without enabling OIDC, Kubernetes
                // or Tenant Cache Salt.
                .with_value("dashboard", serde_json::json!({}))
                .with_value("kubernetes", serde_json::json!({}))
                .with_value("workload", serde_json::json!({}))
                .with_value("provider_credentials", serde_json::json!({}))
                .with_value("cache_salt", serde_json::json!({}))
                .with_value("keyless_endpoints", serde_json::json!({}))
                // The Offering supplies each Tenancy Rule left out.
                .with_value("tenancy", serde_json::json!({}))
                .with_value("demo_data", serde_json::json!({}))
                .with_value("research_providers", serde_json::json!({}))
                .with_value("workbench_test_limits", serde_json::json!({}))
                .with_value("duties", serde_json::json!({}))
                // No preview domain: File previews of HTML/PDF and Live previews stay unavailable.
                .with_value("preview", serde_json::json!({}))
                // An omitted [preview_limits] uses the Deployment ceilings.
                .with_value("preview_limits", serde_json::json!({}))
                .with_value("marketplace", serde_json::json!({}))
                .with_value("migrations", serde_json::json!({}))
                .with_value("cache", serde_json::json!({}))
                .with_value("journal_cache", serde_json::json!({}))
                .with_value("deployment", serde_json::json!({})),
        )
        // Medium priority: Base TOML file
        .add_source(TomlFileSource::new(settings_dir.join("base.toml")))
        // Profile priority: Environment-specific TOML file
        .add_source(TomlFileSource::new(
			settings_dir.join(format!("{file_profile}.toml")),
		))
}

/// Return plain project settings for consumers whose evaluator type is `ProjectSettings`.
pub fn get_shell_settings() -> ProjectSettings {
	get_settings()
		.expect("Failed to build settings")
		.resolve()
		.expect("Failed to resolve settings")
		.into_parts()
		.0
}

use async_trait::async_trait;
use reinhardt::{DiError, DiResult, Injectable, InjectionContext};
#[async_trait]
impl Injectable for ProjectSettings {
	async fn inject(context: &InjectionContext) -> DiResult<Self> {
		context
			.get_singleton::<Self>()
			.map(|settings| (*settings).clone())
			.ok_or_else(|| DiError::NotFound("Aidash project settings".into()))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use reinhardt::conf::settings::fragment::SettingsValidation;
	use reinhardt::test::fixtures::temp_dir;

	#[rstest::fixture]
	fn managed_fixture(temp_dir: tempfile::TempDir) -> tempfile::TempDir {
		let directory = temp_dir;
		let source = include_str!("../../settings/base.example.toml").replace(
			"[core]\n",
			"[core]\nsecret_key = \"isolated-settings-test-secret-0123456789\"\n",
		);
		std::fs::write(directory.path().join("base.toml"), source).unwrap();
		directory
	}

	#[rstest::rstest]
	fn example_profile_preserves_offering_defaults_and_explicit_tenancy_policy(
		#[from(managed_fixture)] directory: tempfile::TempDir,
	) {
		use aidash_domain::offering::Offering;
		let example = std::fs::read_to_string(directory.path().join("base.toml")).unwrap();
		for offering in [Offering::SelfHosted, Offering::Cloud, Offering::Dedicated] {
			// The Enterprise image changes this same base-example Offering line.
			std::fs::write(
				directory.path().join("base.toml"),
				example.replace(
					r#"offering = "self-hosted""#,
					&format!(r#"offering = "{offering}""#),
				),
			)
			.unwrap();
			let build = || {
				file_settings_builder("local", directory.path(), directory.path())
					.build_pending_composed::<ProjectSettings>()
					.unwrap()
					.resolve()
					.unwrap()
			};
			std::fs::write(directory.path().join("local.toml"), "").unwrap();
			let resolved = build();
			let settings = resolved.settings();
			assert_eq!(settings.deployment.offering, offering);
			assert!(!settings.deployment.floor().forbid_plan_connections);
			assert!(!settings.deployment.conductor_requests_enabled);
			assert!(!settings.deployment.image_hold_recovery_enabled);
			assert!(!settings.deployment.journal_outer_edges_enabled);
			let rules = settings.tenancy.rules(settings.deployment.offering);
			assert_eq!(rules.personal_tenants, offering == Offering::Cloud);
			assert_eq!(rules.tenant_creation, offering == Offering::Cloud);
			std::fs::write(
				directory.path().join("local.toml"),
				"[deployment]\nforbid_plan_connections = true\nconductor_requests_enabled = true\nimage_hold_recovery_enabled = true\njournal_outer_edges_enabled = true\n[tenancy]\npersonal_tenants = false\ntenant_creation = true\ncreation_total = 3\n",
			)
			.unwrap();
			let resolved = build();
			assert_eq!(
				resolved
					.settings()
					.deployment
					.floor()
					.forbid_plan_connections,
				offering == Offering::SelfHosted
			);
			assert!(resolved.settings().deployment.conductor_requests_enabled);
			assert!(resolved.settings().deployment.image_hold_recovery_enabled);
			assert!(resolved.settings().deployment.journal_outer_edges_enabled);
			let rules = resolved.settings().tenancy.rules(offering);
			assert!(!rules.personal_tenants);
			assert!(rules.tenant_creation);
			assert_eq!(rules.creation_total, 3);
		}
	}

	#[rstest::rstest]
	fn obsolete_plan_connections_table_is_rejected_at_startup(
		#[from(managed_fixture)] directory: tempfile::TempDir,
	) {
		let check = || {
			let scoped = file_settings_builder("local", directory.path(), directory.path())
				.build_scoped()
				.unwrap();
			crate::bootstrap::build::Build::COMMUNITY.check(&scoped)
		};
		std::fs::write(directory.path().join("local.toml"), "").unwrap();
		check().unwrap();
		for legacy in ["[plan_connections]", "[plan_connections]\nenabled = false"] {
			std::fs::write(directory.path().join("local.toml"), legacy).unwrap();
			assert!(
				check()
					.unwrap_err()
					.to_string()
					.contains("[plan_connections] was removed")
			);
		}
	}

	#[rstest::rstest]
	fn managed_deployment_settings_reach_scoped_and_composed_startup(
		#[from(managed_fixture)] directory: tempfile::TempDir,
	) {
		use aidash_domain::offering::Offering;
		let path = directory.path().join("deployment.json");
		let descriptor = serde_json::json!({"deployment": {"offering": "dedicated", "key": {"kms":
			"projects/fixture/locations/us-central1/keyRings/federation/cryptoKeys/deployment/cryptoKeyVersions/1"
		}}});
		std::fs::write(&path, descriptor.to_string()).unwrap();
		let build = || {
			managed_settings_builder(
				"local",
				directory.path(),
				directory.path(),
				None,
				Some(&path),
			)
		};
		let scoped = build().build_scoped().unwrap();
		assert_eq!(
			scoped
				.optional_path::<Offering>(&["deployment", "offering"])
				.unwrap(),
			Some(Offering::Dedicated)
		);
		// The same scoped startup gate still refuses Enterprise settings before a
		// Community command can connect to a database or expand runtime secrets.
		assert!(
			crate::bootstrap::build::Build::COMMUNITY
				.check(&scoped)
				.is_err()
		);
		let resolved = build()
			.build_pending_composed::<ProjectSettings>()
			.unwrap()
			.resolve()
			.unwrap();
		let settings = resolved.settings();
		assert_eq!(settings.deployment.offering, Offering::Dedicated);
		assert_eq!(settings.deployment.id, "aidash://local");
		assert_eq!(
			settings.deployment.key.as_ref().unwrap().kms.as_deref(),
			descriptor["deployment"]["key"]["kms"].as_str()
		);
		std::fs::write(&path, r#"{"deployment":{"offering":"cloud"}}"#).unwrap();
		let resolved = build()
			.build_pending_composed::<ProjectSettings>()
			.unwrap()
			.resolve()
			.unwrap();
		assert_eq!(resolved.settings().deployment.offering, Offering::Cloud);
		assert!(resolved.settings().deployment.key.is_none());
		for invalid in [
			serde_json::json!({"deployment": {"offering": "cloud"}, "core": {}}),
			serde_json::json!({"deployment": {"offering": "cloud", "endpoint": "override"}}),
			serde_json::json!({"deployment": {"offering": "cloud", "key": {"kms": "projects/p/cryptoKeyVersions/latest"}}}),
			serde_json::json!({"deployment": {"offering": "cloud", "key": {"file": "/key"}}}),
			serde_json::json!({"deployment": {"offering": "cloud", "key": {"kms": descriptor["deployment"]["key"]["kms"], "extra": true}}}),
			serde_json::json!({"deployment": {"offering": "cloud", "key": null}}),
			serde_json::json!({"deployment": {"offering": "enterprise"}}),
			serde_json::json!({"deployment": {"key": descriptor["deployment"]["key"]}}),
			serde_json::json!({"deployment": {"offering": "self-hosted", "key": descriptor["deployment"]["key"]}}),
		] {
			std::fs::write(&path, invalid.to_string()).unwrap();
			assert!(
				build().build_scoped().is_err(),
				"accepted invalid descriptor: {invalid}"
			);
		}
		std::fs::remove_file(&path).unwrap();
		assert!(build().build_scoped().is_err());
	}

	fn managed_descriptor() -> serde_json::Value {
		serde_json::json!({"provider_credentials": {
			"fingerprint_key": {"env":"AIDASH_PROVIDER_FINGERPRINT_KEY"},
			"store": {"kind":"secret_manager", "byok_project_id":"aidash-byok-fixture", "environment_id":"test"},
			"broker": {"endpoint":"https://broker.run.app/api/v1", "issuer":"aidash", "audience":"test", "kid":"projects/fixture/locations/us-central1/keyRings/capability/cryptoKeys/capability/cryptoKeyVersions/1"}
		}})
	}

	#[rstest::rstest]
	fn managed_provider_settings_reach_composed_startup_and_disable_cleanly(
		#[from(managed_fixture)] directory: tempfile::TempDir,
	) {
		// Arrange: the same descriptor and source path emitted by host bootstrap.
		let path = directory.path().join("managed.json");
		std::fs::write(&path, managed_descriptor().to_string()).unwrap();
		let build = || {
			managed_settings_builder(
				"local",
				directory.path(),
				directory.path(),
				Some(&path),
				None,
			)
			.build_pending_composed::<ProjectSettings>()
			.unwrap()
			.resolve()
			.unwrap()
		};
		// Act: exercise Reinhardt's actual composition and typed validation.
		let resolved = build();
		let settings = &resolved.settings().provider_credentials;
		settings.validate(&Profile::parse("local")).unwrap();
		// Assert: Store and broker both reach worker composition without any Key Material.
		let crate::apps::identity::serializers::provider_credentials::StoreConfig::Enterprise(
			store,
		) = settings.store.as_ref().unwrap()
		else {
			panic!("managed Cloud settings must select an Enterprise Store");
		};
		assert_eq!(store["kind"], "secret_manager");
		assert_eq!(store["environment_id"], "test");
		assert_eq!(
			settings.fingerprint_key.as_ref().unwrap().env.as_deref(),
			Some("AIDASH_PROVIDER_FINGERPRINT_KEY")
		);
		let broker = settings.broker.as_ref().unwrap();
		assert_eq!(broker["endpoint"], "https://broker.run.app/api/v1");
		assert_eq!(broker["audience"], "test");
		std::fs::write(directory.path().join("local.toml"), format!("[provider_credentials]\nfingerprint_key = {{ env = 'AIDASH_PROVIDER_FINGERPRINT_KEY' }}\n[provider_credentials.store]\nkind = 'secret_manager'\nbyok_project_id = 'aidash-byok-fixture'\nenvironment_id = 'test'\n[provider_credentials.broker]\nendpoint = 'https://fallback.run.app/api/v1'\nissuer = 'aidash'\naudience = 'test'\nkid = '{}'\n", broker["kid"].as_str().unwrap())).unwrap();
		std::fs::write(
			&path,
			r#"{"provider_credentials":{"fingerprint_key":null,"store":null,"broker":null}}"#,
		)
		.unwrap();
		let disabled = build();
		assert!(disabled.settings().provider_credentials.store.is_none());
		assert!(disabled.settings().provider_credentials.broker.is_none());
	}

	#[rstest::rstest]
	fn managed_provider_settings_fail_closed_and_do_not_expand_other_secrets(
		#[from(managed_fixture)] directory: tempfile::TempDir,
	) {
		let path = directory.path().join("managed.json");
		let mut invalid = managed_descriptor();
		invalid["provider_credentials"]["store"] = serde_json::Value::Null;
		for value in [
			invalid,
			serde_json::json!({"provider_credentials": {}, "core": {"debug": true}}),
		] {
			std::fs::write(&path, value.to_string()).unwrap();
			let result = managed_settings_builder(
				"local",
				directory.path(),
				directory.path(),
				Some(&path),
				None,
			)
			.build_pending_composed::<ProjectSettings>()
			.and_then(|pending| pending.resolve());
			assert!(match result {
				Ok(resolved) => resolved
					.settings()
					.provider_credentials
					.validate(&Profile::parse("local"))
					.is_err(),
				Err(_) => true,
			});
		}
		std::fs::remove_file(&path).unwrap();
		assert!(
			managed_settings_builder(
				"local",
				directory.path(),
				directory.path(),
				Some(&path),
				None
			)
			.build_scoped()
			.is_err()
		);
		std::fs::write(&path, managed_descriptor().to_string()).unwrap();
		std::fs::write(
			directory.path().join("local.toml"),
			"[dashboard.oidc]\nclient_secret = '${AIDASH_UNSELECTED_OIDC_REGRESSION_SECRET}'\n",
		)
		.unwrap();
		let scoped = managed_settings_builder(
			"local",
			directory.path(),
			directory.path(),
			Some(&path),
			None,
		)
		.build_scoped()
		.unwrap();
		assert!(scoped.has_path(&["provider_credentials", "broker"]));
		assert!(scoped.has_path(&["dashboard", "oidc"]));
	}

	#[rstest::rstest]
	#[case::enabled(true)]
	#[case::disabled(false)]
	fn managed_provider_store_settings_are_loaded_without_secret_material(
		#[case] enabled: bool,
		#[from(managed_fixture)] directory: tempfile::TempDir,
	) {
		let path = directory.path().join("settings.json");
		let store = enabled.then(|| {
			serde_json::json!({
				"kind":"secret_manager", "byok_project_id":"aidash-byok-fixture",
				"environment_id":"pr-42"
			})
		});
		let fingerprint =
			enabled.then(|| serde_json::json!({"env":"AIDASH_PROVIDER_FINGERPRINT_KEY"}));
		std::fs::write(
			&path,
			serde_json::to_vec(
				&serde_json::json!({"provider_credentials":{"store":store,"fingerprint_key":fingerprint}}),
			)
			.unwrap(),
		)
		.unwrap();
		let resolved = managed_settings_builder(
			"local",
			directory.path(),
			directory.path(),
			Some(&path),
			None,
		)
		.build_pending_composed::<ProjectSettings>()
		.unwrap()
		.resolve()
		.unwrap();
		let credentials = &resolved.settings().provider_credentials;
		let config = &credentials.store;
		if enabled {
			let crate::apps::identity::serializers::provider_credentials::StoreConfig::Enterprise(
				store,
			) = config.as_ref().unwrap()
			else {
				panic!("managed Cloud settings must select an Enterprise Store");
			};
			assert!(store.get("master_key").is_none());
			assert_eq!(store["byok_project_id"], "aidash-byok-fixture");
			assert_eq!(store["environment_id"], "pr-42");
			let key = credentials.fingerprint_key.as_ref().unwrap();
			assert_eq!(key.env.as_deref(), Some("AIDASH_PROVIDER_FINGERPRINT_KEY"));
			assert!(key.file.is_none());
			assert_eq!(credentials.max_per_tenant, 20);
		} else {
			assert!(config.is_none());
			assert!(credentials.fingerprint_key.is_none());
		}
	}

	#[rstest::rstest]
	fn managed_provider_settings_reject_other_sections_and_missing_sources(
		#[from(temp_dir)] directory: tempfile::TempDir,
	) {
		let path = directory.path().join("settings.json");
		assert!(
			managed_settings_builder(
				"local",
				directory.path(),
				directory.path(),
				Some(&path),
				None
			)
			.build_scoped()
			.is_err()
		);
		std::fs::write(
			&path,
			r#"{"provider_credentials":{"store":null},"core":{"secret_key":"forbidden"}}"#,
		)
		.unwrap();
		assert!(
			managed_settings_builder(
				"local",
				directory.path(),
				directory.path(),
				Some(&path),
				None
			)
			.build_scoped()
			.is_err()
		);
	}

	#[rstest::rstest]
	#[case::local("local")]
	#[case::development_alias("development")]
	fn profile_overrides_preserve_required_base_settings(
		#[case] profile: &str,
		#[from(profile_files)] directory: tempfile::TempDir,
	) {
		// Arrange: isolated files supply only local test credentials.
		// Act: exercise the same file composition used by process startup.
		let settings = file_settings_builder(profile, directory.path(), directory.path())
			.build_pending_composed::<ProjectSettings>()
			.unwrap()
			.resolve()
			.unwrap();
		// Assert: an override keeps sibling values and the installed app registry.
		assert_eq!(
			settings.settings().core.secret_key,
			"isolated-settings-test-secret-0123456789"
		);
		assert!(settings.settings().core.debug);
		assert_eq!(settings.settings().deployment.worker_count, 2);
		assert_eq!(settings.settings().deployment.id, "aidash://local");
		assert!(settings.settings().contacts.admins.is_empty());
		assert!(settings.settings().contacts.managers.is_empty());
		assert!(settings.settings().dashboard.oidc.is_none());
		assert!(!settings.settings().kubernetes.enabled);
		assert_eq!(
			settings.settings().core.installed_apps,
			super::super::apps::APP_LABELS
		);
	}

	#[rstest::rstest]
	fn oidc_presence_does_not_resolve_unselected_credentials(
		#[from(oidc_files)] directory: tempfile::TempDir,
	) {
		// Arrange: management operations may only need to inspect provider presence.
		// Act: inspect the same scoped settings graph before adding legacy tuning.
		let settings = file_settings_builder("local", directory.path(), directory.path())
			.build_scoped()
			.unwrap();
		// Assert: no interpolation or required-field validation is needed for presence.
		assert!(settings.has_path(&["dashboard", "oidc"]));
	}

	#[rstest::fixture]
	fn profile_files(temp_dir: tempfile::TempDir) -> tempfile::TempDir {
		let directory = temp_dir;
		let source = include_str!("../../settings/base.example.toml").replace(
			"[core]\n",
			"[core]\nsecret_key = \"isolated-settings-test-secret-0123456789\"\n",
		);
		std::fs::write(directory.path().join("base.toml"), source).unwrap();
		std::fs::write(
			directory.path().join("local.toml"),
			"[core]\ndebug = true\n[deployment]\nworker_count = 2\n",
		)
		.unwrap();
		std::fs::write(
			directory.path().join("development.toml"),
			"[deployment]\nworker_count = 9\n",
		)
		.unwrap();
		directory
	}

	#[rstest::fixture]
	fn oidc_files(temp_dir: tempfile::TempDir) -> tempfile::TempDir {
		let directory = temp_dir;
		std::fs::write(
			directory.path().join("base.toml"),
			concat!(
				"[dashboard.oidc]\n",
				"client_id = 'configured-client'\n",
				"client_secret = '${AIDASH_UNSELECTED_OIDC_REGRESSION_SECRET}'\n",
			),
		)
		.unwrap();
		directory
	}

	#[rstest::rstest]
	fn cache_salt_keys_load_from_interpolated_toml() {
		// Arrange: the documented example plus one interpolated Cache Salt Key.
		let directory = tempfile::tempdir().unwrap();
		let base = include_str!("../../settings/base.example.toml").replace(
			"[core]\n",
			"[core]\nsecret_key = 'isolated-settings-test-secret-0123456789'\n",
		);
		std::fs::write(
			directory.path().join("base.toml"),
			format!(
				"{base}\n[cache_salt]\ncurrent = 2\n[[cache_salt.keys]]\nversion = 2\nsecret = '${{AIDASH_UNSET_CACHE_SALT_FIXTURE:-fixture-cache-salt-secret}}'\n"
			),
		)
		.unwrap();
		// Act: compose and resolve exactly as process startup does.
		let settings = file_settings_builder("local", directory.path(), directory.path())
			.build_pending_composed::<ProjectSettings>()
			.unwrap()
			.resolve()
			.unwrap();
		// Assert: the key is usable and nothing secret reaches Debug output.
		let cache_salt = &settings.settings().cache_salt;
		assert_eq!(cache_salt.keys().unwrap().unwrap().current(), 2);
		assert!(!format!("{cache_salt:?}").contains("fixture-cache-salt-secret"));
	}

	#[rstest::rstest]
	fn omitted_cache_salt_leaves_only_legacy_runs() {
		let directory = tempfile::tempdir().unwrap();
		let base = include_str!("../../settings/base.example.toml").replace(
			"[core]\n",
			"[core]\nsecret_key = 'isolated-settings-test-secret-0123456789'\n",
		);
		std::fs::write(directory.path().join("base.toml"), base).unwrap();
		let settings = file_settings_builder("local", directory.path(), directory.path())
			.build_pending_composed::<ProjectSettings>()
			.unwrap()
			.resolve()
			.unwrap();
		assert!(settings.settings().cache_salt.keys().unwrap().is_none());
	}

	#[rstest::rstest]
	fn workload_settings_parse_and_validate_database_auth_modes(
		#[from(managed_fixture)] directory: tempfile::TempDir,
	) {
		use aidash_domain::workload::DatabaseAuthMode;
		std::fs::write(
			directory.path().join("local.toml"),
			"[workload]\ndatabase_auth_mode = 'cloud_sql_iam'\nexpected_database_role = 'aidash_worker'\n",
		)
		.unwrap();
		let resolved = file_settings_builder("local", directory.path(), directory.path())
			.build_pending_composed::<ProjectSettings>()
			.unwrap()
			.resolve()
			.unwrap();
		resolved
			.settings()
			.workload
			.validate(&Profile::parse("local"))
			.unwrap();
		assert_eq!(
			resolved.settings().workload.database_auth_mode,
			DatabaseAuthMode::CloudSqlIam
		);
		assert_eq!(
			resolved.settings().workload.expected_database_role,
			"aidash_worker"
		);

		std::fs::write(
			directory.path().join("local.toml"),
			"[workload]\ndatabase_auth_mode = 'local'\nexpected_database_role = 'superuser'\n",
		)
		.unwrap();
		let bad = file_settings_builder("local", directory.path(), directory.path())
			.build_pending_composed::<ProjectSettings>()
			.unwrap()
			.resolve()
			.unwrap();
		assert!(
			bad.settings()
				.workload
				.validate(&Profile::parse("local"))
				.is_err()
		);
	}
}
