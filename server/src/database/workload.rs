//! Workload connections always authenticate through the Deployment trust root.
use crate::{Error, Result};
use sqlx::{
	Connection, PgConnection,
	postgres::{PgConnectOptions, PgSslMode},
};
use std::{path::PathBuf, time::Duration};

pub(crate) fn options(url: &str) -> Result<PgConnectOptions> {
	let invalid =
		|| Error::Invalid("PostgreSQL requires certificate authentication with verify-full".into());
	let address = reqwest::Url::parse(url).map_err(|_| invalid())?;
	if !matches!(address.scheme(), "postgres" | "postgresql")
		|| address.password().is_some()
		|| address
			.query_pairs()
			.any(|(k, v)| k == "password" || k == "sslmode" && v != "verify-full")
	{
		return Err(invalid());
	}
	let dir = std::env::var_os("AIDASH_WORKLOAD_DIR")
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from("/run/aidash/workload"));
	Ok(url
		.parse::<PgConnectOptions>()?
		.ssl_mode(PgSslMode::VerifyFull)
		.ssl_root_cert(dir.join("ca.pem"))
		.ssl_client_cert(dir.join("tls.crt"))
		.ssl_client_key(dir.join("tls.key")))
}

/// PostgreSQL 17 reports the authentication method of this physical session.
/// SYSTEM_USER is a SQL value expression, unavailable through the schema builder.
pub(crate) async fn check(connection: &mut PgConnection) -> std::result::Result<(), sqlx::Error> {
	let valid: bool = sqlx::query_scalar("SELECT COALESCE(SYSTEM_USER LIKE 'cert:%', false)")
		.fetch_one(connection)
		.await?;
	if !valid {
		return Err(sqlx::Error::Protocol(
			"PostgreSQL did not authenticate the Workload Certificate".into(),
		));
	}
	Ok(())
}

pub(crate) async fn reachable(url: &str) -> Result<bool> {
	let options = options(url)?;
	let connection =
		tokio::time::timeout(Duration::from_secs(5), PgConnection::connect_with(&options)).await;
	match connection {
		Ok(Ok(mut c)) => {
			check(&mut c).await?;
			Ok(true)
		}
		Err(_) | Ok(Err(sqlx::Error::Io(_))) => Ok(false),
		Ok(Err(sqlx::Error::Database(error)))
			if error.code().is_some_and(|code| {
				matches!(code.as_ref(), "57P03" | "3D000")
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
	let jitter: i64 = sqlx::query_scalar("SELECT abs(hashint4(pg_backend_pid())::bigint) % 901")
		.fetch_one(c)
		.await?;
	Ok(age < Duration::from_secs(2400 + jitter as u64))
}
