use uuid::Uuid;

type Issued = aidash_server::apps::identity::services::deployment_administrator_token::Issued;
const FIXTURE_SUBJECT: &str = "host-administrator-fixture";

#[allow(dead_code)] // Only audit tests look up the identity used by a configured client.
pub async fn administrator_identity(pool: &aidash_server::database::native::Pool) -> Uuid {
	sqlx::query_scalar("SELECT id FROM dashboard_identities WHERE issuer = $1 AND subject = $2")
		.bind("https://accounts.google.com")
		.bind(FIXTURE_SUBJECT)
		.fetch_one(pool.fixture_driver())
		.await
		.unwrap()
}

/// Issues a short-lived token for a named administrator in a disposable database.
#[allow(dead_code)] // Only suites that exercise Deployment administration need a token.
pub async fn administrator_token(pool: &aidash_server::database::native::Pool) -> String {
	administrator_token_for_issuer(pool, "https://accounts.google.com").await
}

pub async fn administrator_token_for_issuer(
	pool: &aidash_server::database::native::Pool,
	issuer: &str,
) -> String {
	issued_administrator(pool, issuer).await.token
}

pub async fn issued_administrator(
	pool: &aidash_server::database::native::Pool,
	issuer: &str,
) -> Issued {
	// One administrator per issuer: every request of a suite reuses it, so the
	// suite does not accumulate identities (paging tests count them).
	let db = pool.fixture_driver();
	let candidate = Uuid::new_v4();
	let identity: Uuid = sqlx::query_scalar(
		"INSERT INTO dashboard_identities (id, issuer, subject, last_valid_at)
		 VALUES ($1, $2, $3, clock_timestamp())
		 ON CONFLICT (issuer, subject) DO UPDATE SET last_valid_at = clock_timestamp()
		 RETURNING id",
	)
	.bind(candidate)
	.bind(issuer)
	.bind(FIXTURE_SUBJECT)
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
	aidash_server::database::test_root(async |outside| {
		aidash_server::apps::identity::services::deployment_administrator_token::issue(
			outside, pool, identity, 3600,
		)
		.await
	})
	.await
	.unwrap()
}
