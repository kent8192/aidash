//! Persistence owns the distinction between an old admission and manual readmission.
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::apps::identity::models::DashboardIdentity;
use crate::authorization::identity::OriginChecks;
use crate::database::fixture::PoolFixture as _;
use crate::database::native::{Opening, ended, with_disposal_fence};
use aidash_application::ports::{
	accounts::Authority,
	authorization::dashboard::{AccountPolicy, Issuer},
};
use aidash_domain::accounts::DurableOrigin;
use async_trait::async_trait;
use chrono::{Duration, Utc};
use rstest::rstest;
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, Ordering},
};

struct Online {
	delay: Option<(tokio::sync::Notify, tokio::sync::Notify)>,
	current: Mutex<DurableOrigin>,
	unavailable: AtomicBool,
	session: Uuid,
}
#[async_trait]
impl Authority for Online {
	async fn validate_interactive(
		&self,
		identity: Uuid,
		session: Uuid,
	) -> aidash_application::Result<()> {
		if identity != self.current.lock().unwrap().identity_id || session != self.session {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		if let Some((started, release)) = &self.delay {
			started.notify_one();
			release.notified().await;
		}
		self.validate_origin(identity).await
	}
	async fn validate_origin(&self, identity: Uuid) -> aidash_application::Result<()> {
		crate::database::provider_io::require_no_transaction("origin validation");
		if self.unavailable.load(Ordering::SeqCst) {
			return Err(aidash_application::Error::IdentityStatusUnavailable);
		}
		if identity != self.current.lock().unwrap().identity_id {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(())
	}
	async fn origin_binding(&self, identity: Uuid) -> aidash_application::Result<DurableOrigin> {
		self.validate_origin(identity).await?;
		Ok(self.current.lock().unwrap().clone())
	}
	async fn validate_bound_origin(
		&self,
		origin: &DurableOrigin,
	) -> aidash_application::Result<()> {
		self.validate_origin(origin.identity_id).await?;
		if *origin != *self.current.lock().unwrap() {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(())
	}
}

/// Run a preflight as an opener does, on a token of its own.
async fn opened<T>(work: impl AsyncFnOnce(&Opening) -> Result<T>) -> Result<T> {
	crate::database::test_root(async |outside| {
		with_disposal_fence(outside, "origin preflight", async |opening| {
			ended(work(&opening).await)
		})
		.await
	})
	.await
}

#[rstest]
#[tokio::test]
async fn restored_authority_does_not_rebind_old_work_and_manual_resume_retains_its_source(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let scope = database.tenant("acme").await;
	let pool = database.pool().await;
	let policy = serde_json::from_value(
		serde_json::json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},"policies":[]}),
	)
	.unwrap();
	crate::authorization::Authorization { pool: pool.clone() }
		.replace("acme", 0, policy, "deployment_administrator")
		.await
		.unwrap();
	let issue = async |subject: &str| {
		crate::database::test_root(async |outside| {
			crate::authorization::Authorization { pool: pool.clone() }
				.issue_credential(outside, "acme", subject, 3600, "deployment_administrator")
				.await
		})
		.await
		.unwrap()
		.credential
		.id
	};
	let (credential, bob) = (issue("alice").await, issue("bob").await);
	let source = Uuid::new_v4();
	let mapping = Uuid::new_v4();
	let run = Uuid::new_v4();
	let account = Uuid::new_v4();
	let now = Utc::now();
	database
		.fixture(async |tx| {
			let identity = DashboardIdentity::build()
				.id(source)
				.issuer("upstream")
				.subject("original")
				.valid_since(None)
				.verified_email(None)
				.display_name(None)
				.last_valid_at(Some(now))
				.disabled_at(None)
				.approval_request_mail(true)
				.display_observed_at(None)
				.display_erased_at(None)
				.display_erased_by(None)
				.time_zone(None)
				.finish();
			DashboardIdentity::objects()
				.create_with_conn(tx, &identity)
				.await?;
			let mapping = DashboardMapping::build()
				.id(mapping)
				.identity(source)
				.tenant("acme")
				.subject("alice")
				.credential(credential)
				.enabled(true)
				.revision(1)
				.finish();
			DashboardMapping::objects()
				.create_with_conn(tx, &mapping)
				.await?;
			Ok(())
		})
		.await;
	let shared_thread = Uuid::new_v4();
	let mut tx = database.begin_in(&scope).await;
	crate::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run)],
		crate::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"task_id",
						"thread_id",
						"node",
						"home_node",
						"agent_id",
						"agent_version",
						"control",
						"causes",
					]
					.map(Alias::new),
				)
				.values_panic([
					reinhardt::query::IntoValue::into_value(run),
					"acme".into(),
					Uuid::new_v4().into(),
					shared_thread.into(),
					aidash_domain::nodes::NodeName::derived("acme")
						.to_string()
						.into(),
					"aidash://fixture/acme".into(),
					"agent".into(),
					"1.0.0".into(),
					"PAUSED".into(),
					reinhardt::query::IntoValue::into_value(serde_json::json!({
						"current_wait": {"kind": "identity_status", "detail": "identity status unavailable"}
					})),
				]);
		},
	)
	.await
	.unwrap();
	let insert = Query::insert()
		.into_table(Alias::new("dashboard_execution_origins"))
		.columns(
			[
				"run_id",
				"tenant",
				"identity_id",
				"mapping_id",
				"account_id",
				"suspension_epoch",
				"source_disable_epoch",
			]
			.map(Alias::new),
		)
		.values_panic([
			reinhardt::query::IntoValue::into_value(run),
			"acme".into(),
			source.into(),
			mapping.into(),
			account.into(),
			0_i64.into(),
			0_i64.into(),
		])
		.to_string(PostgresQueryBuilder);
	crate::database::native::query(&insert)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let online = Arc::new(Online {
		delay: None,
		current: Mutex::new(DurableOrigin {
			identity_id: source,
			account_id: Some(account),
			suspension_epoch: Some(0),
			source_disable_epoch: Some(0),
		}),
		unavailable: false.into(),
		session: Uuid::new_v4(),
	});
	let policy = AccountPolicy {
		issuers: Arc::new(Issuer("upstream".into())),
		authority: Some(online.clone()),
		personal_tenants: false,
		demo_data: false,
	};
	let pool = pool.with_dashboard_policy(Some(policy.clone()));
	let check = async || -> Result<()> {
		let checks =
			opened(async |opening| OriginChecks::prepare(opening, &pool, &scope, "alice").await)
				.await?;
		let mut tx = pool.begin(&scope).await?;
		tx.origins = checks;
		let checked = DashboardExecutionOrigin::require_current(&mut tx, run).await;
		tx.rollback().await?;
		checked
	};
	check().await.unwrap();
	let stale_checks =
		opened(async |opening| OriginChecks::prepare(opening, &pool, &scope, "alice").await)
			.await
			.unwrap();
	// Admission can persist exactly the checked source and mapping revision.
	let admitted = stale_checks.as_deref().unwrap();
	assert_eq!(
		admitted.source(source, mapping, 1).unwrap(),
		*online.current.lock().unwrap()
	);
	assert!(matches!(
		admitted.source(source, mapping, 2),
		Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged
		))
	));
	assert!(admitted.source(Uuid::new_v4(), mapping, 1).is_err());
	online.unavailable.store(true, Ordering::SeqCst);
	assert!(matches!(
		check().await,
		Err(crate::Error::IdentityStatusUnavailable)
	));

	// A suspension and restore happened while this product could not observe it.
	online.current.lock().unwrap().suspension_epoch = Some(1);
	online.unavailable.store(false, Ordering::SeqCst);
	assert!(matches!(
		check().await,
		Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged
		))
	));
	let mut tx = database.begin_in(&scope).await;
	let mut identity = SubjectIdentity {
		http_session: None,
		credential_id: credential,
		tenant: "acme".into(),
		subject: "alice".into(),
	};
	assert!(matches!(
		DashboardExecutionOrigin::renew_manual(
			&mut *tx,
			run,
			&identity,
			Some(&policy),
			stale_checks.as_deref(),
			None
		)
		.await,
		Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed
		))
	));
	identity.http_session = Some(crate::authorization::identity::HttpSession {
		recheck: aidash_application::ports::accounts::Recheck::Online,
		id: Uuid::new_v4(),
		provider_session: Some(online.session),
		common_authority: Some(online.clone()),
		identity_id: Uuid::new_v4(),
		idle_seconds: 1800,
		access_expires_at: Some(now + Duration::minutes(5)),
	});
	assert!(matches!(
		DashboardExecutionOrigin::renew_manual(
			&mut *tx,
			run,
			&identity,
			Some(&policy),
			stale_checks.as_deref(),
			None
		)
		.await,
		Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope
		))
	));
	identity.http_session.as_mut().unwrap().identity_id = source;
	tx.commit().await.unwrap();
	let session = identity.http_session.as_ref().unwrap();
	let renewal = crate::database::run_owner(crate::database::run_root(async |outside| {
		session.prepare_renewal(outside, online.as_ref()).await
	}))
	.await;
	let mut tx = database.begin_in(&scope).await;
	DashboardExecutionOrigin::renew_manual(
		&mut *tx,
		run,
		&identity,
		Some(&policy),
		stale_checks.as_deref(),
		Some(renewal),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut stale = pool.begin(&scope).await.unwrap();
	stale.origins = stale_checks;
	assert!(matches!(
		DashboardExecutionOrigin::require_current(&mut stale, run).await,
		Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged
		))
	));
	stale.rollback().await.unwrap();
	check().await.unwrap();
	online.current.lock().unwrap().source_disable_epoch = Some(1);
	assert!(matches!(
		check().await,
		Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged
		))
	));
	let saved = database
		.fixture(async |tx| {
			Ok(DashboardExecutionOrigin::objects()
				.filter(DashboardExecutionOrigin::field_run_id().eq(run))
				.get_with_db(tx)
				.await?)
		})
		.await;
	assert_eq!(saved.identity_id(), source);
	assert_eq!(saved.mapping_id(), mapping);
	assert_eq!(saved.account_id, Some(account));
	assert_eq!(saved.suspension_epoch, Some(1));
	assert_eq!(saved.source_disable_epoch, Some(0));

	// A local issuer retirement is independent of the shared stop epochs. A
	// restore must preserve it even if an active worker never observed it.
	let outage = Uuid::new_v4();
	let terminal = Uuid::new_v4();
	let cancelled = Uuid::new_v4();
	let worker = Uuid::new_v4();
	let mut tx = database.begin_in(&scope).await;
	crate::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("control"), "ACTIVE")
				.value_expr(
					Alias::new("control_source"),
					Expr::cust("CASE WHEN control IS DISTINCT FROM 'ACTIVE' THEN 'system' ELSE control_source END"),
				)
				.value_expr(
					Alias::new("control_revision"),
					Expr::cust("CASE WHEN control IS DISTINCT FROM 'ACTIVE' THEN control_revision + 1 ELSE control_revision END"),
				)
				.value(Alias::new("causes"), serde_json::json!({}))
				.value(Alias::new("lease_owner"), worker)
				.and_where(Expr::col("id").eq(Expr::value(run)));
		},
	)
	.await
	.unwrap();
	let lease = Query::insert()
		.into_table(Alias::new("run_leases"))
		.columns(["run_id", "tenant", "owner", "until"].map(Alias::new))
		.from_subquery(
			Query::select()
				.columns(["id", "tenant", "lease_owner"].map(Alias::new))
				.expr(Expr::value(now + Duration::minutes(5)))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	crate::database::native::query(&lease)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	// Run IDs are random, so one transaction could not take them in order.
	for (id, phase, control, error) in [
		(
			outage,
			"READY",
			"PAUSED",
			Some("identity status unavailable"),
		),
		(terminal, "COMPLETED", "ACTIVE", None),
		(cancelled, "READY", "CANCELLED", Some("cancelled")),
	] {
		let mut tx = database.begin_in(&scope).await;
		crate::database::lock_order::execute_insert_for_mode(
			tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			true,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"task_id",
							"thread_id",
							"node",
							"home_node",
							"agent_id",
							"agent_version",
							"phase",
							"control",
							"causes",
						]
						.map(Alias::new),
					)
					.values_panic([
						reinhardt::query::IntoValue::into_value(id),
						"acme".into(),
						Uuid::new_v4().into(),
						shared_thread.into(),
						aidash_domain::nodes::NodeName::derived("acme")
							.to_string()
							.into(),
						"aidash://fixture/acme".into(),
						"agent".into(),
						"1.0.0".into(),
						phase.into(),
						control.into(),
						reinhardt::query::IntoValue::into_value(
							serde_json::to_value(aidash_domain::run_state::RunCauses {
								current_wait: error
									.map(aidash_domain::run_state::CurrentWait::paused),
								..Default::default()
							})
							.unwrap(),
						),
					]);
			},
		)
		.await
		.unwrap();
		let columns = [
			"tenant",
			"identity_id",
			"mapping_id",
			"account_id",
			"suspension_epoch",
			"source_disable_epoch",
		];
		let insert = Query::insert()
			.into_table(Alias::new("dashboard_execution_origins"))
			.columns(std::iter::once("run_id").chain(columns).map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(id))
					.columns(columns.map(Alias::new))
					.from(Alias::new("dashboard_execution_origins"))
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder);
		crate::database::native::query(&insert)
			.execute(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	let own = opened(async |opening| OriginChecks::prepare(opening, &pool, &scope, "alice").await)
		.await
		.unwrap()
		.unwrap();
	assert!(own.has_origin(run) && own.has_origin(outage));
	assert!(!own.has_origin(terminal) && !own.has_origin(cancelled));
	let unrelated =
		opened(async |opening| OriginChecks::prepare(opening, &pool, &scope, "unrelated").await)
			.await
			.unwrap()
			.unwrap();
	assert!(!unrelated.has_origin(run));
	assert!(!unrelated.was_mapped(credential));
	let resumed = opened(async |opening| {
		OriginChecks::for_worker(opening, &pool, &scope, "alice", outage).await
	})
	.await
	.unwrap()
	.unwrap();
	assert!(resumed.has_origin(outage));
	assert!(resumed.has_origin(run));
	assert!(!resumed.has_origin(terminal) && !resumed.has_origin(cancelled));
	assert_eq!(
		resumed.source(source, mapping, 1).unwrap(),
		*online.current.lock().unwrap()
	);
	// The creator may have finished before the next pass. A different
	// caller still needs the recipient mapping, not a new admission epoch.
	let pass = opened(async |opening| {
		OriginChecks::for_run(
			opening,
			&pool,
			&scope,
			"unrelated",
			terminal,
			Some(shared_thread),
		)
		.await
	})
	.await
	.unwrap()
	.unwrap();
	assert!(pass.has_origin(terminal) && pass.has_origin(outage));
	assert!(!pass.has_origin(cancelled));
	pass.require_mapping(source, mapping, 1).unwrap();
	// The copied origins hold the issuer epoch from before its retirement, so
	// they are current only until that epoch moves.
	let mut retired = pool.begin(&scope).await.unwrap();
	retired.origins = Some(pass);
	assert!(matches!(
		DashboardExecutionOrigin::require_current(&mut retired, terminal).await,
		Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged
		))
	));
	retired.rollback().await.unwrap();
	online.current.lock().unwrap().source_disable_epoch = Some(0);
	let pass = opened(async |opening| {
		OriginChecks::for_run(
			opening,
			&pool,
			&scope,
			"unrelated",
			terminal,
			Some(shared_thread),
		)
		.await
	})
	.await
	.unwrap();
	let mut proof = pool.begin(&scope).await.unwrap();
	proof.origins = pass;
	DashboardExecutionOrigin::require_current(&mut proof, terminal)
		.await
		.unwrap();
	DashboardExecutionOrigin::require_current(&mut proof, outage)
		.await
		.unwrap();
	proof.rollback().await.unwrap();
	online.current.lock().unwrap().source_disable_epoch = Some(1);
	database
		.fixture(async |tx| {
			DashboardIdentity::objects()
				.filter(DashboardIdentity::field_id().eq(source))
				.update_fields_with_conn(tx, [(DashboardIdentity::field_disabled_at(), Some(now))])
				.await?;
			Ok(())
		})
		.await;
	let all_tenants = aidash_application::tenancy::TenancyScope::Deployment(
		aidash_application::tenancy::DeploymentScopeReason::IdentityStatus,
	);
	pool.atomic(&all_tenants, async |tx| {
		DashboardIdentity::restore_common(tx, source, Utc::now()).await
	})
	.await
	.unwrap();
	for id in [run, outage] {
		let resumed = pool
			.scoped(&scope, async |tx| {
				Run::resume_identity_pause(tx.as_mut(), id, "aidash://fixture").await
			})
			.await
			.unwrap();
		assert!(!resumed);
	}
	let rows = pool
		.atomic(&all_tenants, async |tx| {
			Ok(Run::objects()
				.filter(Run::field_id().is_in([run, outage, terminal, cancelled]))
				.all_with_db(tx)
				.await?)
		})
		.await
		.unwrap();
	for id in [run, outage] {
		let row = rows.iter().find(|row| row.id == id).unwrap();
		assert_eq!(row.control, RunControl::Paused);
		let wait = row.causes.0["current_wait"].clone();
		assert_eq!(wait["kind"], "person");
		assert_eq!(wait["detail"], "external identity disabled");
		assert_eq!(row.revision, 1);
	}
	assert_eq!(
		rows.iter().find(|row| row.id == run).unwrap().lease_owner,
		Some(worker)
	);
	let completed = rows.iter().find(|row| row.id == terminal).unwrap();
	assert_eq!(
		completed.phase,
		crate::apps::execution::services::states::RunPhase::Completed
	);
	assert_eq!(completed.control, RunControl::Active);
	assert_eq!(completed.causes.0["current_wait"], serde_json::Value::Null);
	assert_eq!(completed.revision, 0);
	let cancelled = rows.iter().find(|row| row.id == cancelled).unwrap();
	assert_eq!(cancelled.control, RunControl::Cancelled);
	assert_eq!(cancelled.causes.0["current_wait"]["detail"], "cancelled");
	assert_eq!(cancelled.revision, 0);
	let restored = database
		.fixture(async |tx| DashboardIdentity::find(tx, source).await)
		.await;
	assert_eq!(restored.disabled_at, None);
	assert_eq!(online.current.lock().unwrap().suspension_epoch, Some(1));
	assert_eq!(online.current.lock().unwrap().source_disable_epoch, Some(1));

	// Another person may ask the Conductor for a Playbook draft. Completing it
	// enters their saved authority, so their mapping is checked in advance for
	// the Run that writes it and for no other.
	let (requester, requested_by) = (Uuid::new_v4(), Uuid::new_v4());
	database
		.fixture(async |tx| {
			let identity = DashboardIdentity::build()
				.id(requester)
				.issuer("upstream")
				.subject("requester")
				.valid_since(None)
				.verified_email(None)
				.display_name(None)
				.last_valid_at(Some(now))
				.disabled_at(None)
				.approval_request_mail(true)
				.display_observed_at(None)
				.display_erased_at(None)
				.display_erased_by(None)
				.time_zone(None)
				.finish();
			DashboardIdentity::objects()
				.create_with_conn(tx, &identity)
				.await?;
			let mapping = DashboardMapping::build()
				.id(requested_by)
				.identity(requester)
				.tenant("acme")
				.subject("bob")
				.credential(bob)
				.enabled(true)
				.revision(1)
				.finish();
			DashboardMapping::objects()
				.create_with_conn(tx, &mapping)
				.await?;
			Ok(())
		})
		.await;
	let driver = pool.fixture_driver();
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let scratch = crate::apps::execution::test_database::fixture_scratch_space(
		driver, "acme", &node, "alice",
	)
	.await;
	let draft = serde_json::json!({"draft": {"run": outage, "requester": "bob"}});
	let mut tx = database.begin_in(&scope).await;
	crate::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(shared_thread)],
		crate::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"node",
						"title",
						"revision",
						"scratch_space_id",
						"created_by",
						"task_plan",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(shared_thread),
					Expr::value("acme"),
					Expr::value(node.as_str()),
					Expr::value("Draft"),
					Expr::value(1_i64),
					Expr::value(scratch),
					Expr::value("alice"),
					Expr::value(draft),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	for (id, asked) in [(outage, true), (run, false)] {
		let refreshed = opened(async |opening| {
			OriginChecks::for_worker(opening, &pool, &scope, "alice", id).await
		})
		.await
		.unwrap()
		.unwrap();
		let focused = opened(async |opening| {
			OriginChecks::for_run(opening, &pool, &scope, "alice", id, None).await
		})
		.await
		.unwrap()
		.unwrap();
		assert_eq!(refreshed.was_mapped(bob), asked);
		assert_eq!(focused.was_mapped(bob), asked);
	}
}

#[rstest]
#[tokio::test]
async fn delayed_browser_check_does_not_hold_the_administrator_grant(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::identity::models::DashboardDeploymentAdministratorGrant as Grant;
	let database = database.await;
	let scope = database.tenant("acme").await;
	let source = Uuid::new_v4();

	let now = Utc::now();
	database
		.fixture(async |tx| {
			let identity = DashboardIdentity::build()
				.id(source)
				.issuer("upstream")
				.subject("original")
				.valid_since(None)
				.verified_email(None)
				.display_name(None)
				.last_valid_at(Some(now))
				.disabled_at(None)
				.approval_request_mail(true)
				.display_observed_at(None)
				.display_erased_at(None)
				.display_erased_by(None)
				.time_zone(None)
				.finish();
			DashboardIdentity::objects()
				.create_with_conn(tx, &identity)
				.await?;
			let grant = Grant::build()
				.identity_id(source)
				.enabled(true)
				.revision(1)
				.finish();
			Grant::objects().create_with_conn(tx, &grant).await?;
			Ok(())
		})
		.await;
	let online = Online {
		delay: Some(Default::default()),
		current: Mutex::new(DurableOrigin {
			identity_id: source,
			account_id: None,
			suspension_epoch: None,
			source_disable_epoch: None,
		}),
		unavailable: false.into(),
		session: Uuid::new_v4(),
	};
	let (started, release) = online.delay.as_ref().unwrap();
	let check = crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::dashboard_auth::check_browser_session(
			outside,
			&online,
			source,
			online.session,
			aidash_application::ports::accounts::Recheck::Online,
		)
		.await
		.unwrap();
		let mut tx = database.begin_in(&scope).await;
		assert!(
			crate::dashboard_auth::deployment_administrator_grant(&mut *tx, source, true)
				.await
				.is_err()
		);
	}));
	let revoke = async {
		started.notified().await;
		let mut tx = database.begin_in(&scope).await;
		let update = Query::update()
			.table(Alias::new("dashboard_deployment_administrator_grants"))
			.value(Alias::new("enabled"), false)
			.and_where(Expr::col("identity_id").eq(Expr::value(source)))
			.to_string(PostgresQueryBuilder);
		crate::database::native::query(&update)
			.execute(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		release.notify_one();
	};
	tokio::time::timeout(std::time::Duration::from_secs(10), async {
		tokio::join!(check, revoke);
	})
	.await
	.unwrap();
}
