//! Workload connections always authenticate through the Deployment trust root.
use crate::{Error, Result};
use reinhardt::query::{Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
use std::{path::PathBuf, time::Duration};

/// Cell-bound processes have one endpoint, named default in their own settings.
pub(crate) fn require_single_database(
	settings: &crate::config::settings::ProjectSettings,
) -> Result<()> {
	let databases = &settings.core.databases;
	if databases.len() != 1 || !databases.contains_key("default") {
		return Err(Error::Invalid(
			"a Cell-bound Workload requires exactly its own core.databases.default".into(),
		));
	}
	Ok(())
}

/// Apply the same credential and TLS policy when reading settings and opening a connection.
pub(crate) fn certificate_address(value: &str) -> Result<reqwest::Url> {
	let invalid =
		|| Error::Invalid("PostgreSQL requires certificate authentication with verify-full".into());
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

/// Reinhardt creates its own migration connections from a URL. Give it the
/// same file-backed TLS options as the application pools.
fn verified_options(url: &str) -> Result<(String, PathBuf)> {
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

pub(crate) fn verified_url(url: &str) -> Result<String> {
	Ok(verified_options(url)?.0)
}

pub(crate) fn options(url: &str) -> Result<PgConnectOptions> {
	let (address, dir) = verified_options(url)?;
	aidash_integrations::workload_certificate::require_current(&std::fs::read(
		dir.join("tls.crt"),
	)?)?;
	Ok(address.parse()?)
}

/// PostgreSQL 17 reports the authentication method of this physical session.
/// SYSTEM_USER is a SQL value expression, unavailable through the schema builder.
pub(crate) async fn check(connection: &mut PgConnection) -> std::result::Result<(), sqlx::Error> {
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
}
