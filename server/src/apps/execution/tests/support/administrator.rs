use uuid::Uuid;

/// Issues a short-lived token for a named administrator in a disposable database.
#[allow(dead_code)] // Only suites that exercise Deployment administration need a token.
pub async fn administrator_token(pool: &aidash_server::database::native::Pool) -> String {
	administrator_token_for_issuer(pool, "https://accounts.google.com").await
}

pub async fn administrator_token_for_issuer(
	pool: &aidash_server::database::native::Pool,
	issuer: &str,
) -> String {
	let identity = Uuid::new_v4();
	let db = pool.fixture_driver();
	sqlx::query("INSERT INTO dashboard_identities (id, issuer, subject, last_valid_at) VALUES ($1, $2, $3, clock_timestamp())")
		.bind(identity)
		.bind(issuer)
		.bind(format!("host-administrator-{identity}"))
		.execute(db)
		.await
		.unwrap();
	sqlx::query("INSERT INTO dashboard_deployment_administrator_grants (identity_id) VALUES ($1)")
		.bind(identity)
		.execute(db)
		.await
		.unwrap();
	aidash_server::apps::identity::services::deployment_administrator_token::issue(
		pool, identity, 3600,
	)
	.await
	.unwrap()
	.token
}
