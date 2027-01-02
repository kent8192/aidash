//! Workload database connections authenticate through one explicit mode (ADR 0277):
//! Deployment Workload Certificates, Cloud SQL IAM database authentication, or local development.
use crate::{Error, Result};
use aidash_domain::workload::{DatabaseAuthMode, resolve_aidash_database_role};
use reinhardt::query::{Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
use std::{
	path::PathBuf,
	sync::{OnceLock, RwLock},
	time::{Duration, Instant},
};

#[derive(serde::Deserialize)]
struct MetadataTokenResponse {
	access_token: String,
	expires_in: u64,
}

static CLOUD_SQL_IAM_TOKEN: OnceLock<tokio::sync::Mutex<Option<(String, Instant)>>> =
	OnceLock::new();

fn metadata_token_endpoint() -> Result<String> {
	let host = std::env::var("GCE_METADATA_HOST")
		.unwrap_or_else(|_| "metadata.google.internal".to_owned());
	let host = host.trim();
	if host.is_empty()
		|| host.contains('/')
		|| host.contains('?')
		|| host.contains('#')
		|| host.contains('@')
		|| host.chars().any(char::is_whitespace)
	{
		return Err(Error::Invalid("invalid GCE_METADATA_HOST".into()));
	}
	Ok(format!(
		"http://{host}/computeMetadata/v1/instance/service-accounts/default/token"
	))
}

async fn fetch_cloud_sql_iam_token(force_refresh: bool) -> Result<(String, u64)> {
	let cache = CLOUD_SQL_IAM_TOKEN.get_or_init(|| tokio::sync::Mutex::new(None));
	let mut guard = cache.lock().await;
	let now = Instant::now();
	if !force_refresh
		&& let Some((token, expires_at)) = &*guard
		&& *expires_at > now
	{
		return Ok((
			token.clone(),
			expires_at.saturating_duration_since(now).as_secs().max(60),
		));
	}
	let endpoint = metadata_token_endpoint()?;
	let client = reqwest::Client::builder()
		.no_proxy()
		.redirect(reqwest::redirect::Policy::none())
		.connect_timeout(Duration::from_secs(5))
		.timeout(Duration::from_secs(5))
		.build()
		.map_err(|_| Error::Internal("failed to build GCP metadata HTTP client".into()))?;
	let response = client
		.get(&endpoint)
		.header("Metadata-Flavor", "Google")
		.send()
		.await
		.map_err(|error| {
			Error::Internal(format!(
				"failed to request Cloud SQL IAM access token: {error}"
			))
		})?;
	if !response.status().is_success() {
		return Err(Error::Internal(format!(
			"GCP metadata server refused Cloud SQL IAM token request: HTTP {}",
			response.status()
		)));
	}
	let payload: MetadataTokenResponse = response.json().await.map_err(|error| {
		Error::Internal(format!(
			"invalid Cloud SQL IAM token response from metadata server: {error}"
		))
	})?;
	if payload.access_token.is_empty()
		|| payload.access_token.len() > 16384
		|| payload.expires_in == 0
	{
		return Err(Error::Internal(
			"GCP metadata server returned an unusable Cloud SQL IAM access token".into(),
		));
	}
	let usable_secs = payload.expires_in.saturating_sub(60).max(30);
	let expires_at = Instant::now() + Duration::from_secs(usable_secs);
	*guard = Some((payload.access_token.clone(), expires_at));
	Ok((payload.access_token, payload.expires_in))
}

pub(crate) async fn options_with_credentials(url: &str) -> Result<PgConnectOptions> {
	let policy = current_auth_policy()?;
	let options = options_for(url, policy.mode, policy.expected_role.as_deref())?;
	if policy.mode == DatabaseAuthMode::CloudSqlIam {
		let (token, _) = fetch_cloud_sql_iam_token(false).await?;
		return Ok(options.password(&token));
	}
	Ok(options)
}

/// Refresh the Cloud SQL IAM access token on existing `PgConnectOptions` while
/// preserving its endpoint and session settings (used by long-lived reconnect
/// loops such as disposal observers).
pub(crate) async fn refresh_options_credentials(
	options: &PgConnectOptions,
) -> Result<PgConnectOptions> {
	let policy = current_auth_policy()?;
	if policy.mode == DatabaseAuthMode::CloudSqlIam {
		let (token, _) = fetch_cloud_sql_iam_token(false).await?;
		return Ok(options.clone().password(&token));
	}
	Ok(options.clone())
}

/// Return a normalized connection URL carrying the current Cloud SQL IAM access
/// token when running in `cloud_sql_iam` mode (used by connection APIs that
/// accept only a URL string, such as Reinhardt's `MigrateCommand`). Never log
/// the returned value.
pub(crate) async fn authenticated_url(url: &str) -> Result<String> {
	let policy = current_auth_policy()?;
	let verified = verified_url_for(url, policy.mode, policy.expected_role.as_deref())?;
	if policy.mode == DatabaseAuthMode::CloudSqlIam {
		let (token, _) = fetch_cloud_sql_iam_token(false).await?;
		let mut parsed = reqwest::Url::parse(&verified)
			.map_err(|_| Error::Invalid("invalid PostgreSQL database URL".into()))?;
		parsed
			.set_password(Some(&token))
			.map_err(|_| Error::Invalid("invalid PostgreSQL database URL".into()))?;
		return Ok(parsed.to_string());
	}
	Ok(verified)
}

pub(crate) fn spawn_cloud_sql_token_refresher(
	pool: sqlx::PgPool,
	base_options: PgConnectOptions,
	mode: DatabaseAuthMode,
) {
	if mode != DatabaseAuthMode::CloudSqlIam {
		return;
	}
	static TOKEN_REFRESH_DRAINS: std::sync::LazyLock<aidash_application::task_group::RunDrains> =
		std::sync::LazyLock::new(aidash_application::task_group::RunDrains::new);
	if let Err(error) = super::provider_io::spawn_detached_under(
		TOKEN_REFRESH_DRAINS.service_slot("cloud_sql_token_refresher"),
		async move {
			let mut delay = Duration::from_secs(300);
			loop {
				tokio::time::sleep(delay).await;
				if pool.is_closed() {
					break;
				}
				match fetch_cloud_sql_iam_token(true).await {
					Ok((token, expires_in)) => {
						pool.set_connect_options(base_options.clone().password(&token));
						delay = Duration::from_secs(expires_in.saturating_sub(120).clamp(60, 1800));
					}
					Err(error) => {
						tracing::warn!(%error, "Cloud SQL IAM token refresh failed; retrying");
						delay = Duration::from_secs(15);
					}
				}
			}
		},
	) {
		tracing::error!(%error, "failed to spawn Cloud SQL IAM token refresher");
	}
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkloadAuthPolicy {
	pub mode: DatabaseAuthMode,
	pub expected_role: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedSessionAuth {
	pub mode: DatabaseAuthMode,
	pub expected_user: String,
	pub expected_role: Option<String>,
}

static PROCESS_AUTH: OnceLock<RwLock<Option<WorkloadAuthPolicy>>> = OnceLock::new();

pub(crate) fn set_process_auth(mode: DatabaseAuthMode, expected_role: Option<String>) {
	let lock = PROCESS_AUTH.get_or_init(|| RwLock::new(None));
	*lock.write().expect("process database auth policy lock") = Some(WorkloadAuthPolicy {
		mode,
		expected_role: expected_role.filter(|role| !role.trim().is_empty()),
	});
}

pub(crate) fn current_auth_policy() -> Result<WorkloadAuthPolicy> {
	if let Ok(raw) = std::env::var("REINHARDT_WORKLOAD__DATABASE_AUTH_MODE")
		.or_else(|_| std::env::var("AIDASH_DATABASE_AUTH_MODE"))
	{
		let mode = DatabaseAuthMode::parse(&raw)?;
		let expected_role = std::env::var("REINHARDT_WORKLOAD__EXPECTED_DATABASE_ROLE")
			.or_else(|_| std::env::var("AIDASH_EXPECTED_DATABASE_ROLE"))
			.ok()
			.filter(|role| !role.trim().is_empty());
		return Ok(WorkloadAuthPolicy {
			mode,
			expected_role,
		});
	}
	if let Some(lock) = PROCESS_AUTH.get()
		&& let Some(policy) = lock
			.read()
			.expect("process database auth policy lock")
			.clone()
	{
		return Ok(policy);
	}
	Ok(WorkloadAuthPolicy::default())
}

/// A process works on one database, named `default` in its settings.
pub(crate) fn require_single_database(
	settings: &crate::config::settings::ProjectSettings,
) -> Result<()> {
	let databases = &settings.core.databases;
	if databases.len() != 1 || !databases.contains_key("default") {
		return Err(Error::Invalid(
			"Aidash uses one database: set core.databases.default and no other".into(),
		));
	}
	Ok(())
}

fn is_local_or_socket_target(address: &reqwest::Url) -> bool {
	if address
		.query_pairs()
		.any(|(key, value)| key == "host" && value.starts_with('/'))
	{
		return true;
	}
	matches!(
		address.host_str(),
		None | Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
	)
}

/// Apply the mode-specific credential and TLS policy when reading settings and opening a connection.
pub(crate) fn validate_address(
	value: &str,
	mode: DatabaseAuthMode,
	expected_role: Option<&str>,
) -> Result<reqwest::Url> {
	match mode {
		DatabaseAuthMode::WorkloadCertificate => {
			let invalid = || {
				Error::Invalid(
					"PostgreSQL requires certificate authentication with verify-full".into(),
				)
			};
			let address = reqwest::Url::parse(value).map_err(|_| invalid())?;
			if !matches!(address.scheme(), "postgres" | "postgresql")
				|| address.password().is_some()
				|| address.fragment().is_some()
				|| address.query_pairs().any(|(key, value)| {
					matches!(key.as_ref(), "password" | "sslpassword" | "passfile")
						|| matches!(key.as_ref(), "sslmode" | "ssl-mode") && value != "verify-full"
				}) {
				return Err(invalid());
			}
			Ok(address)
		}
		DatabaseAuthMode::CloudSqlIam => {
			let invalid = || {
				Error::Invalid(
					"Cloud SQL IAM mode requires a passwordless IAM principal over TLS or Cloud SQL Auth Proxy"
						.into(),
				)
			};
			let address = reqwest::Url::parse(value).map_err(|_| invalid())?;
			if !matches!(address.scheme(), "postgres" | "postgresql")
				|| address.password().is_some()
				|| address.fragment().is_some()
				|| address
					.query_pairs()
					.any(|(key, _)| matches!(key.as_ref(), "password" | "sslpassword" | "passfile"))
			{
				return Err(invalid());
			}
			let query_user = address
				.query_pairs()
				.find(|(key, _)| key == "user")
				.map(|(_, v)| v.into_owned());
			let raw_user = if !address.username().is_empty() {
				percent_encoding::percent_decode_str(address.username())
					.decode_utf8()
					.map_err(|_| invalid())?
					.into_owned()
			} else {
				query_user.unwrap_or_default()
			};
			if raw_user.trim().is_empty() {
				return Err(invalid());
			}
			resolve_aidash_database_role(&raw_user, expected_role)?;
			if !is_local_or_socket_target(&address)
				&& address.query_pairs().any(|(key, value)| {
					matches!(key.as_ref(), "sslmode" | "ssl-mode")
						&& matches!(value.as_ref(), "disable" | "allow" | "prefer")
				}) {
				return Err(invalid());
			}
			Ok(address)
		}
		DatabaseAuthMode::Local => {
			let invalid = || Error::Invalid("invalid local PostgreSQL DATABASE_URL".into());
			let address = reqwest::Url::parse(value).map_err(|_| invalid())?;
			if !matches!(address.scheme(), "postgres" | "postgresql")
				|| address.fragment().is_some()
			{
				return Err(invalid());
			}
			if let Some(role) = expected_role.filter(|role| !role.trim().is_empty()) {
				resolve_aidash_database_role("", Some(role))?;
			}
			Ok(address)
		}
	}
}

pub(crate) fn certificate_address(value: &str) -> Result<reqwest::Url> {
	validate_address(value, DatabaseAuthMode::WorkloadCertificate, None)
}

/// Reinhardt creates its own migration connections from a URL. Give it the
/// same file-backed TLS options as the application pools.
fn verified_certificate_options(url: &str) -> Result<(String, PathBuf)> {
	let invalid =
		|| Error::Invalid("PostgreSQL requires certificate authentication with verify-full".into());
	let mut address = certificate_address(url)?;
	let mut paths = std::collections::BTreeMap::new();
	for (key, value) in address.query_pairs() {
		if matches!(key.as_ref(), "sslrootcert" | "sslcert" | "sslkey")
			&& paths
				.insert(key.into_owned(), PathBuf::from(value.into_owned()))
				.is_some()
		{
			return Err(invalid());
		}
	}
	let dir = if paths.is_empty() {
		aidash_integrations::workload_certificate::directory()
	} else {
		let dir = paths
			.get("sslcert")
			.and_then(|p| p.parent())
			.ok_or_else(invalid)?;
		if !dir.is_absolute()
			|| [
				("sslrootcert", "ca.pem"),
				("sslcert", "tls.crt"),
				("sslkey", "tls.key"),
			]
			.iter()
			.any(|(parameter, name)| paths.get(*parameter) != Some(&dir.join(name)))
		{
			return Err(invalid());
		}
		dir.to_owned()
	};
	let options = address
		.query_pairs()
		.filter(|(key, _)| {
			!matches!(
				key.as_ref(),
				"sslmode" | "sslrootcert" | "sslcert" | "sslkey"
			)
		})
		.map(|(k, v)| (k.into_owned(), v.into_owned()))
		.collect::<Vec<_>>();
	address.set_query(None);
	address
		.query_pairs_mut()
		.extend_pairs(options)
		.append_pair("sslmode", "verify-full")
		.append_pair("sslrootcert", &dir.join("ca.pem").to_string_lossy())
		.append_pair("sslcert", &dir.join("tls.crt").to_string_lossy())
		.append_pair("sslkey", &dir.join("tls.key").to_string_lossy());
	Ok((address.to_string(), dir))
}

pub fn verified_url_for(
	url: &str,
	mode: DatabaseAuthMode,
	expected_role: Option<&str>,
) -> Result<String> {
	match mode {
		DatabaseAuthMode::WorkloadCertificate => Ok(verified_certificate_options(url)?.0),
		DatabaseAuthMode::CloudSqlIam => {
			let mut address = validate_address(url, mode, expected_role)?;
			let has_sslmode = address
				.query_pairs()
				.any(|(key, _)| matches!(key.as_ref(), "sslmode" | "ssl-mode"));
			if !has_sslmode && !is_local_or_socket_target(&address) {
				address.query_pairs_mut().append_pair("sslmode", "require");
			}
			Ok(address.to_string())
		}
		DatabaseAuthMode::Local => Ok(validate_address(url, mode, expected_role)?.to_string()),
	}
}

pub fn verified_url(url: &str) -> Result<String> {
	let policy = current_auth_policy()?;
	verified_url_for(url, policy.mode, policy.expected_role.as_deref())
}

pub fn options_for(
	url: &str,
	mode: DatabaseAuthMode,
	expected_role: Option<&str>,
) -> Result<PgConnectOptions> {
	match mode {
		DatabaseAuthMode::WorkloadCertificate => {
			let (address, dir) = verified_certificate_options(url)?;
			aidash_integrations::workload_certificate::require_current(&std::fs::read(
				dir.join("tls.crt"),
			)?)?;
			Ok(address.parse()?)
		}
		DatabaseAuthMode::CloudSqlIam | DatabaseAuthMode::Local => {
			let address = verified_url_for(url, mode, expected_role)?;
			Ok(address.parse()?)
		}
	}
}

pub(crate) fn options(url: &str) -> Result<PgConnectOptions> {
	let policy = current_auth_policy()?;
	options_for(url, policy.mode, policy.expected_role.as_deref())
}

pub fn session_auth_for_options(
	options: &PgConnectOptions,
	policy: &WorkloadAuthPolicy,
) -> Result<CheckedSessionAuth> {
	let username = options.get_username().to_owned();
	let expected_role = match policy.mode {
		DatabaseAuthMode::CloudSqlIam => Some(resolve_aidash_database_role(
			&username,
			policy.expected_role.as_deref(),
		)?),
		DatabaseAuthMode::WorkloadCertificate | DatabaseAuthMode::Local => {
			policy.expected_role.clone()
		}
	};
	Ok(CheckedSessionAuth {
		mode: policy.mode,
		expected_user: username,
		expected_role,
	})
}

pub(crate) fn current_session_auth(options: &PgConnectOptions) -> Result<CheckedSessionAuth> {
	let policy = current_auth_policy()?;
	session_auth_for_options(options, &policy)
}

/// PostgreSQL 17 reports the authentication method and principal of this physical session.
pub async fn check_with_auth(
	connection: &mut PgConnection,
	auth: &CheckedSessionAuth,
) -> std::result::Result<(), sqlx::Error> {
	match auth.mode {
		DatabaseAuthMode::WorkloadCertificate => {
			let authentication = Query::select()
				.expr(Expr::cust("COALESCE(SYSTEM_USER LIKE 'cert:%', false)"))
				.to_string(PostgresQueryBuilder);
			let valid: bool = sqlx::query_scalar(&authentication)
				.fetch_one(connection)
				.await?;
			if !valid {
				return Err(sqlx::Error::Protocol(
					"PostgreSQL did not authenticate the Workload Certificate".into(),
				));
			}
			Ok(())
		}
		DatabaseAuthMode::CloudSqlIam => {
			let expected_role = auth.expected_role.as_deref().ok_or_else(|| {
				sqlx::Error::Protocol(
					"Cloud SQL IAM check is missing its expected Aidash database role".into(),
				)
			})?;
			// Verify authenticated IAM principal, no role switch, Aidash role membership,
			// and Cloud SQL IAM role marker (`cloudsqliamserviceaccount` or `cloudsqliamuser`).
			let query = Query::select()
				.expr(Expr::cust(
					"session_user = $1 \
					 AND current_user = $1 \
					 AND EXISTS (SELECT 1 FROM pg_roles target WHERE target.rolname = $2 AND pg_has_role(session_user, target.oid, 'MEMBER')) \
					 AND EXISTS (SELECT 1 FROM pg_roles iam WHERE iam.rolname IN ('cloudsqliamserviceaccount', 'cloudsqliamuser') AND pg_has_role(session_user, iam.oid, 'MEMBER'))",
				))
				.to_string(PostgresQueryBuilder);
			let valid: bool = sqlx::query_scalar(&query)
				.bind(&auth.expected_user)
				.bind(expected_role)
				.fetch_one(connection)
				.await?;
			if !valid {
				return Err(sqlx::Error::Protocol(
					"PostgreSQL did not authenticate the expected Cloud SQL IAM database principal and Aidash role".into(),
				));
			}
			Ok(())
		}
		DatabaseAuthMode::Local => {
			let query = if auth.expected_user.is_empty() {
				Query::select()
					.expr(Expr::value(true))
					.to_string(PostgresQueryBuilder)
			} else {
				Query::select()
					.expr(Expr::cust("session_user = $1"))
					.to_string(PostgresQueryBuilder)
			};
			let valid: bool = if auth.expected_user.is_empty() {
				sqlx::query_scalar(&query).fetch_one(connection).await?
			} else {
				sqlx::query_scalar(&query)
					.bind(&auth.expected_user)
					.fetch_one(connection)
					.await?
			};
			if !valid {
				return Err(sqlx::Error::Protocol(
					"PostgreSQL local session principal did not match the configured user".into(),
				));
			}
			Ok(())
		}
	}
}

pub(crate) async fn check_for_options(
	connection: &mut PgConnection,
	options: &PgConnectOptions,
) -> std::result::Result<(), sqlx::Error> {
	let auth =
		current_session_auth(options).map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
	check_with_auth(connection, &auth).await
}

pub(crate) async fn reachable(url: &str) -> Result<bool> {
	let policy = current_auth_policy()?;
	let options = options_with_credentials(url).await?;
	let auth = session_auth_for_options(&options, &policy)?;
	let connection =
		tokio::time::timeout(Duration::from_secs(5), PgConnection::connect_with(&options)).await;
	match connection {
		Ok(Ok(mut c)) => {
			check_with_auth(&mut c, &auth).await?;
			Ok(true)
		}
		Err(_) | Ok(Err(sqlx::Error::Io(_))) => Ok(false),
		Ok(Err(sqlx::Error::Database(error)))
			if error.code().is_some_and(|code| {
				code.starts_with("08")
					|| matches!(code.as_ref(), "57P01" | "57P02" | "57P03" | "3D000")
					|| code == "28000" && error.message().ends_with("does not exist")
			}) =>
		{
			Ok(false)
		}
		Ok(Err(error)) => Err(error.into()),
	}
}

/// Each backend gets one stable threshold in the 40-to-55-minute window.
pub(crate) async fn reusable(
	c: &mut PgConnection,
	age: Duration,
) -> std::result::Result<bool, sqlx::Error> {
	if age < Duration::from_secs(2400) {
		return Ok(true);
	}
	if age >= Duration::from_secs(3300) {
		return Ok(false);
	}
	let threshold = Query::select()
		.expr(Expr::cust("abs(hashint4(pg_backend_pid())::bigint) % 901"))
		.to_string(PostgresQueryBuilder);
	let jitter: i64 = sqlx::query_scalar(&threshold).fetch_one(c).await?;
	Ok(age < Duration::from_secs(2400 + jitter as u64))
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn validates_postgres_authentication_before_trying_the_network() {
		for url in [
			"postgres://worker:secret@localhost/db",
			"postgres://worker@localhost/db?password=secret",
			"postgres://worker@localhost/db?sslmode=prefer",
		] {
			assert!(verified_url(url).is_err());
		}
		let verified =
			verified_url("postgres://worker@localhost/db?application_name=worker").unwrap();
		let url = reqwest::Url::parse(&verified).unwrap();
		assert!(
			url.query_pairs()
				.any(|(k, v)| k == "sslmode" && v == "verify-full")
		);
		assert!(
			url.query_pairs()
				.any(|(k, v)| k == "application_name" && v == "worker")
		);
	}

	#[test]
	fn cloud_sql_iam_and_local_modes_enforce_distinct_address_rules() {
		for bad_iam in [
			"postgres://aidash-server%40proj.iam:secret@10.0.0.5:5432/aidash",
			"postgres://aidash-server%40proj.iam@10.0.0.5:5432/aidash?password=secret",
			"postgres://aidash-server%40proj.iam@10.0.0.5:5432/aidash?sslmode=disable",
			"postgres://10.0.0.5:5432/aidash",
			"postgres://unmapped-sa%40proj.iam@10.0.0.5:5432/aidash",
		] {
			assert!(
				verified_url_for(bad_iam, DatabaseAuthMode::CloudSqlIam, None).is_err(),
				"expected Cloud SQL IAM rejection for {bad_iam}"
			);
		}
		let iam_tcp = verified_url_for(
			"postgres://aidash-server%40proj.iam@10.0.0.5:5432/aidash",
			DatabaseAuthMode::CloudSqlIam,
			None,
		)
		.unwrap();
		let parsed_tcp = reqwest::Url::parse(&iam_tcp).unwrap();
		assert!(
			parsed_tcp
				.query_pairs()
				.any(|(k, v)| k == "sslmode" && v == "require")
		);
		let iam_socket = verified_url_for(
			"postgres://custom-sa%40proj.iam@localhost/aidash?host=/cloudsql/proj:region:inst&sslmode=disable",
			DatabaseAuthMode::CloudSqlIam,
			Some("aidash_worker"),
		)
		.unwrap();
		let parsed_socket = reqwest::Url::parse(&iam_socket).unwrap();
		assert!(
			parsed_socket
				.query_pairs()
				.any(|(k, v)| k == "host" && v == "/cloudsql/proj:region:inst"),
			"unexpected Cloud SQL socket URL: {iam_socket}"
		);

		let local_pw = verified_url_for(
			"postgres://aidash_server:local-dev-pw@127.0.0.1:5432/aidash?sslmode=disable",
			DatabaseAuthMode::Local,
			None,
		)
		.unwrap();
		assert!(local_pw.contains("local-dev-pw"));
	}
}

#[cfg(test)]
mod connection_tests;

#[cfg(test)]
mod address_tests;
