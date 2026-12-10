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
	// One administrator per issuer: every request of a suite reuses it, so the
	// suite does not accumulate identities (paging tests count them).
	let db = pool.fixture_driver();
	let candidate = Uuid::new_v4();
	let identity: Uuid = sqlx::query_scalar(
		"INSERT INTO dashboard_identities (id, issuer, subject, last_valid_at)
		 VALUES ($1, $2, 'host-administrator-fixture', clock_timestamp())
		 ON CONFLICT (issuer, subject) DO UPDATE SET last_valid_at = clock_timestamp()
		 RETURNING id",
	)
	.bind(candidate)
	.bind(issuer)
	.fetch_one(db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO dashboard_deployment_administrator_grants (identity_id) VALUES ($1)
		 ON CONFLICT DO NOTHING",
	)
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
