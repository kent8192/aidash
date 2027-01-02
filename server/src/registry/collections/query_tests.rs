//! Rules, filters, sorting and totals as a person or an Agent asks for them.
use super::*;
use crate::{database::test_root, testing::workspace};

struct Ledger<'a> {
	store: &'a Store,
	ws: WorkspaceId,
	by: Principal,
}

impl Ledger<'_> {
	async fn create(&self, outside: &mut OutsideTx, name: &str) {
		let input: CollectionCreateInput = serde_json::from_value(json!({"name": name})).unwrap();
		let item = input.prepare(self.ws).unwrap();
		CollectionRepository::create(self.store, outside, self.by, &item)
			.await
			.unwrap();
	}

	async fn write(
		&self,
		outside: &mut OutsideTx,
		key: &str,
		request: Value,
	) -> app::Result<Vec<RecordChange>> {
		let request = serde_json::from_value(request).unwrap();
		CollectionRepository::write(self.store, outside, self.ws, self.by, key, &request).await
	}

	async fn insert(&self, outside: &mut OutsideTx, collection: &str, data: Value) -> Uuid {
		let request = json!({"op": "insert", "collection": collection, "data": data});
		let key = data.to_string();
		self.write(outside, &key, request).await.unwrap()[0]
			.record
			.id
	}

	async fn rule(
		&self,
		outside: &mut OutsideTx,
		request: Value,
	) -> app::Result<Vec<RuleViolation>> {
		let request = serde_json::from_value(request).unwrap();
		CollectionRepository::rules(self.store, outside, self.ws, self.by, &request).await
	}

	async fn query(&self, outside: &mut OutsideTx, request: Value) -> app::Result<Value> {
		let request = serde_json::from_value(request).unwrap();
		CollectionRepository::query(self.store, outside, self.ws, self.by, &request).await
	}

	async fn titles(&self, outside: &mut OutsideTx, request: Value) -> Vec<String> {
		let found = self.query(outside, request).await.unwrap();
		let titles = found.as_array().unwrap().iter();
		titles
			.map(|row| row["data"]["title"].as_str().unwrap().to_owned())
			.collect()
	}
}

async fn sales(ledger: &Ledger<'_>, outside: &mut OutsideTx) -> Vec<Uuid> {
	ledger.create(outside, "sales").await;
	let mut ids = vec![];
	for data in [
		json!({"title": "a", "city": "Kyoto", "count": 3, "price": 2.5, "paid": true,
			"on": "2026-01-02T00:00:00+09:00"}),
		json!({"title": "b", "city": "Osaka", "count": 10, "price": 1.5, "paid": false,
			"on": "2026-01-01T20:00:00Z"}),
		json!({"title": "c", "city": "Kyoto", "count": 7, "paid": true}),
	] {
		ids.push(ledger.insert(outside, "sales", data).await);
	}
	ids
}

#[tokio::test]
async fn records_are_sorted_by_value_and_paged_after_the_filter() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let ledger = Ledger {
			store: &store,
			ws,
			by: Principal::Person(person),
		};
		let ids = sales(&ledger, outside).await;
		let sorted = |field: &str, ty: &str, direction: &str| {
			json!({"collection": "sales",
				"sort": [{"field": field, "value_type": ty, "direction": direction}]})
		};
		for (request, expected) in [
			// 10 follows 7: these are numbers and no text.
			(sorted("count", "integer", "asc"), vec!["a", "c", "b"]),
			(sorted("count", "integer", "desc"), vec!["b", "c", "a"]),
			// A record without a value comes last.
			(sorted("price", "number", "asc"), vec!["b", "a", "c"]),
			// Midnight in Tokyo is 15:00 UTC of the day before, so it comes ahead of 20:00 UTC.
			(sorted("on", "datetime", "asc"), vec!["a", "b", "c"]),
			(sorted("paid", "boolean", "asc"), vec!["b", "a", "c"]),
			(
				json!({"collection": "sales", "offset": 1, "limit": 1}),
				vec!["b"],
			),
			(
				json!({"collection": "sales", "record_id": ids[2]}),
				vec!["c"],
			),
			(
				json!({"collection": "sales", "limit": 1, "offset": 1,
					"filter": {"condition":
						{"field": "city", "value_type": "text", "op": "exact", "value": "Kyoto"}}}),
				vec!["c"],
			),
		] {
			assert_eq!(
				ledger.titles(outside, request.clone()).await,
				expected,
				"{request}"
			);
		}
	})
	.await;
}

#[tokio::test]
async fn totals_count_each_group_and_leave_missing_values_out() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let ledger = Ledger { store: &store, ws, by: Principal::Person(person) };
		sales(&ledger, outside).await;
		let of = |name: &str, op: &str, field: &str, ty: &str| {
			json!({"name": name, "op": op, "field": field, "value_type": ty})
		};
		let totals = json!([
			{"name": "rows", "op": "count"},
			of("priced", "count", "price", "number"),
			of("total", "sum", "count", "integer"),
			of("mean", "avg", "count", "integer"),
			of("first", "min", "title", "text"),
			of("most", "max", "count", "integer"),
			of("none", "max", "missing", "number"),
		]);
		let grouped = ledger
			.query(
				outside,
				json!({"collection": "sales", "aggregates": totals,
					"group_by": [{"field": "city", "value_type": "text"}]}),
			)
			.await
			.unwrap();
		assert_eq!(
			grouped,
			json!([
				{"city": "Kyoto", "rows": 2, "priced": 1, "total": 10.0, "mean": 5.0,
					"first": "a", "most": 7, "none": null},
				{"city": "Osaka", "rows": 1, "priced": 1, "total": 10.0, "mean": 10.0,
					"first": "b", "most": 10, "none": null},
			])
		);
		let whole = ledger
			.query(
				outside,
				json!({"collection": "sales", "aggregates": [{"name": "rows", "op": "count"}]}),
			)
			.await
			.unwrap();
		assert_eq!(whole, json!([{"rows": 3}]));
		let taken = json!({"collection": "sales",
			"group_by": [{"field": "city", "value_type": "text"}],
			"aggregates": [{"name": "city", "op": "count"}]});
		assert!(ledger.query(outside, taken).await.is_err());
	})
	.await;
}

#[tokio::test]
async fn a_rule_is_kept_only_when_every_record_follows_it() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let ledger = Ledger { store: &store, ws, by: Principal::Person(person) };
		sales(&ledger, outside).await;
		let add = |field: &str, kind: &str| {
			json!({"collection": "sales", "action": "add", "field_path": field, "rule_kind": kind})
		};
		let broken = ledger.rule(outside, add("city", "unique")).await.unwrap();
		assert_eq!(broken.len(), 1);
		assert!(broken[0].message.contains("duplicate value"), "{broken:?}");
		let broken = ledger.rule(outside, add("price", "required")).await.unwrap();
		assert_eq!(broken.len(), 1);
		// Neither rule was stored, so the same data still goes in.
		ledger
			.insert(outside, "sales", json!({"title": "d", "city": "Kyoto"}))
			.await;

		assert!(ledger.rule(outside, add("title", "unique")).await.unwrap().is_empty());
		assert!(ledger.rule(outside, add("title", "unique")).await.is_err());
		let twice = json!({"op": "insert", "collection": "sales", "data": {"title": "a"}});
		assert!(ledger.write(outside, "twice", twice.clone()).await.is_err());
		let mut typed = add("count", "type");
		assert!(ledger.rule(outside, typed.clone()).await.is_err());
		typed["value_type"] = json!("integer");
		assert!(ledger.rule(outside, typed).await.unwrap().is_empty());
		let list = json!({"collection": "sales", "action": "list_violations", "field_path": "count"});
		assert!(ledger.rule(outside, list).await.unwrap().is_empty());

		let id = test_rule(&ledger, outside, "title").await;
		let remove = |id: Uuid| json!({"collection": "sales", "action": "remove", "rule_id": id});
		ledger.rule(outside, remove(id)).await.unwrap();
		assert!(ledger.rule(outside, remove(id)).await.is_err());
		// Without the rule the same title is free again.
		ledger.write(outside, "twice", twice).await.unwrap();
	})
	.await;
}

/// The id of the rule on this field, as the list of Collections shows it.
async fn test_rule(ledger: &Ledger<'_>, outside: &mut OutsideTx, field: &str) -> Uuid {
	let ws = ledger.ws;
	let scope = ledger.store.scope(outside, ws).await.unwrap();
	let rules = ledger
		.store
		.pool
		.atomic_with(outside, &scope, async |tx| Rule::rows(tx, ws.get()).await)
		.await
		.unwrap();
	rules
		.iter()
		.find(|rule| rule.field_path == field)
		.unwrap()
		.id
}

#[tokio::test]
async fn a_reference_shows_its_record_and_says_when_that_is_gone() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let ledger = Ledger {
			store: &store,
			ws,
			by: Principal::Person(person),
		};
		let sold = sales(&ledger, outside).await;
		ledger.create(outside, "refunds").await;
		let refund = ledger
			.insert(outside, "refunds", json!({"title": "r", "sale": sold[0]}))
			.await;
		let rule = json!({"collection": "refunds", "action": "add", "field_path": "sale",
			"rule_kind": "reference", "target_collection": "sales"});
		assert!(ledger.rule(outside, rule).await.unwrap().is_empty());

		let query = json!({"collection": "refunds", "include_references": ["sale"]});
		let found = ledger.query(outside, query.clone()).await.unwrap();
		let shown = &found[0]["references"]["sale"];
		assert_eq!(shown["deleted"], false);
		assert_eq!(shown["record"]["data"]["title"], "a");
		let unknown = json!({"collection": "refunds", "include_references": ["title"]});
		assert!(ledger.query(outside, unknown).await.is_err());

		let delete = json!({"op": "delete", "collection": "refunds", "id": refund,
			"expected_version": 1});
		ledger.write(outside, "delete", delete).await.unwrap();
		assert_eq!(
			ledger.query(outside, query.clone()).await.unwrap(),
			json!([])
		);
		let mut all = query;
		all["include_deleted"] = json!(true);
		assert_eq!(ledger.titles(outside, all).await, ["r"]);
		let restore = json!({"op": "restore", "collection": "refunds", "id": refund,
			"expected_version": 2});
		ledger.write(outside, "restore", restore).await.unwrap();
		let history = json!({"collection": "refunds", "versions_of": refund});
		let history = ledger.query(outside, history).await.unwrap();
		let kinds: Vec<_> = history
			.as_array()
			.unwrap()
			.iter()
			.map(|version| version["change_kind"].as_str().unwrap())
			.collect();
		assert_eq!(kinds, ["inserted", "deleted", "restored"]);
	})
	.await;
}
