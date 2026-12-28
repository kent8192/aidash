use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use crate::egress_tests::statements::recorded;

#[rstest::rstest]
#[tokio::test]
async fn gate_reads_only_lineages_with_hard_limits(#[future] database: DatabaseFixture) {
	let database = database.await;
	let tenant = "acme";
	let scope = database.tenant(tenant).await;
	let pool = database.pool().await;
	let mut tx = pool.begin(&scope).await.unwrap();
	let charge = Charge {
		tenant: tenant.into(),
		node: "child".into(),
		root_subject: "alice".into(),
		duty: Uuid::new_v4(),
	};
	let parent_duty = Uuid::new_v4();
	record_lineage(tx.as_mut(), tenant, Lineage::Node, &charge.node, "parent")
		.await
		.unwrap();
	record_lineage(
		tx.as_mut(),
		tenant,
		Lineage::Duty,
		&charge.duty.to_string(),
		&parent_duty.to_string(),
	)
	.await
	.unwrap();
	// Charge on the following day so even a UTC midnight between inserts is harmless.
	let now = Utc::now() + chrono::Duration::days(1);
	record_charge(tx.as_mut(), &charge, Some(10), now)
		.await
		.unwrap();

	let node = |name: &str| Scope::Node { node: name.into() };
	let duty = |duty_id| Scope::Duty { duty_id };
	let mut covering = vec![];
	// Soft limits trigger notices only. Each inherited hard limit needs one
	// lookup for coverage and one for the descendants whose spend it counts.
	for (scope, hard, action, reads) in [
		(node(&charge.node), None, OnHardLimit::Stop, 0),
		(duty(charge.duty), None, OnHardLimit::Stop, 0),
		(Scope::Tenant, Some(20), OnHardLimit::Stop, 0),
		(node("parent"), Some(10), OnHardLimit::Sleep, 2),
		(duty(parent_duty), Some(10), OnHardLimit::Stop, 4),
	] {
		let definition = Definition {
			scope,
			period: Period::Total,
			soft_limit_nanocredits: Some(5),
			hard_limit_nanocredits: hard,
			on_hard_limit: action,
			recipients: vec!["alice@example.com".into()],
		};
		let budget = insert(tx.as_mut(), tenant, &definition, "alice")
			.await
			.unwrap()
			.id;
		if hard.is_some() {
			covering.push(budget);
		}
		let (result, sql) = recorded(gate_for(tx.as_mut(), &charge, now)).await;
		let (gate, budgets) = result.unwrap();
		assert_eq!(
			sql.iter().filter(|s| s.contains("budget_lineage")).count(),
			reads
		);
		assert_eq!(budgets.iter().map(|b| b.id).collect::<Vec<_>>(), covering);
		let expected = match definition.scope {
			Scope::Node { .. } if hard.is_some() => Gate::Sleep {
				budget,
				until: None,
			},
			Scope::Duty { .. } if hard.is_some() => Gate::Stop { budget },
			_ => Gate::Open,
		};
		assert_eq!(gate, expected);
	}
	tx.rollback().await.unwrap();
}
