use super::{
	OutsideTx, Principal, Store, Uuid, WorkspaceId, app, collections, input, test_root, workspace,
};
use aidash_application::collections::{
	CollectionCreateInput, CollectionRepository, RecordChange, WorkspaceCollection,
};
use aidash_domain::collections::RuleViolation;
use serde_json::{Value, json};

struct Records<'a> {
	store: &'a Store,
	outside: &'a mut OutsideTx,
	ws: WorkspaceId,
	by: Principal,
}

impl Records<'_> {
	async fn create(&mut self, name: &str) -> WorkspaceCollection {
		let item = CollectionCreateInput {
			name: name.into(),
			retention_days: Some(30),
		}
		.prepare(self.ws)
		.unwrap();
		CollectionRepository::create(self.store, self.outside, self.by, &item)
			.await
			.unwrap();
		item
	}

	async fn write(&mut self, key: &str, input: Value) -> app::Result<Vec<RecordChange>> {
		let request = serde_json::from_value(input).unwrap();
		CollectionRepository::write(self.store, self.outside, self.ws, self.by, key, &request).await
	}

	async fn rules(&mut self, input: Value) -> app::Result<Vec<RuleViolation>> {
		let request = serde_json::from_value(input).unwrap();
		self.store
			.rules(self.outside, self.ws, self.by, &request)
			.await
	}

	async fn query(&mut self, input: Value) -> app::Result<Value> {
		let request = serde_json::from_value(input).unwrap();
		CollectionRepository::query(self.store, self.outside, self.ws, self.by, &request).await
	}
}

#[tokio::test]
async fn rule_installation_validates_existing_rows_and_backfills_the_unique_index_atomically() {
	let (_fixture, store, ws, owner) = workspace().await;
	test_root(async |outside| {
        let by = Principal::Person(owner);
        let mut records = Records {store: &store, outside, ws, by};
        let item = records.create("meters").await;
        assert_eq!(CollectionRepository::list(&store, records.outside, ws, by).await.unwrap(), vec![item]);

        let batch = json!({"collection":"meters","op":"batch","operations":[
            {"op":"insert","data":{"serial":1,"n":1}},
            {"op":"insert","data":{"serial":1.0,"n":"two"}}
        ]});
        let added = records.write("initial", batch.clone()).await.unwrap();
        assert_eq!(added.len(), 2);
        let unique = json!({"collection":"meters","action":"add","rule_kind":"unique","field_path":"serial"});
        let kind = json!({"collection":"meters","action":"add","rule_kind":"type","field_path":"n","value_type":"integer"});
        for (request, field) in [(&unique, "serial"), (&kind, "n")] {
            let problems = records.rules(request.clone()).await.unwrap();
            assert_eq!(problems.len(), 1);
            assert_eq!(problems[0].field_path, field);
        }
        let repair = json!({"collection":"meters","op":"update","id":added[1].record.id,
            "expected_version":1,"patch":{"serial":2,"n":2}});
        records.write("repair", repair).await.unwrap();
        let replay = records.write("initial", batch).await.unwrap();
        assert_eq!(replay[1].record.data, json!({"serial":1.0,"n":"two"}));
        assert_eq!(replay[1].record.version, 1);

        let required = json!({"collection":"meters","action":"add","rule_kind":"required","field_path":"serial"});
        for request in [unique.clone(), kind, required] {
            assert!(records.rules(request).await.unwrap().is_empty());
        }
        assert!(matches!(records.rules(unique).await, Err(app::Error::Conflict(_))));
        let duplicate = json!({"collection":"meters","op":"batch","operations":[
            {"op":"insert","data":{"serial":3}},{"op":"insert","data":{"serial":2}}
        ]});
        assert!(matches!(records.write("retry", duplicate.clone()).await, Err(app::Error::Conflict(_))));
        let rows = records.query(json!({"collection":"meters"})).await.unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 2);

        let catalog = collections::route(&store, records.outside, ws, by, None, &["collections"], &input("GET",json!({}))).await.unwrap();
        let rules = catalog[0]["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 3);
        let rule = rules.iter().find(|r| r["kind"] == "unique").unwrap();
        records.rules(json!({"action":"remove","collection":"meters","rule_id":rule["id"]})).await.unwrap();
        let inserted = records.write("retry", duplicate).await.unwrap();
        assert_eq!(inserted.len(), 2);
        assert_eq!(inserted[1].record.data["serial"], 2);
    }).await;
}

#[tokio::test]
async fn references_follow_soft_delete_and_restore_while_version_history_remains_pageable() {
	let (_fixture, store, ws, owner) = workspace().await;
	test_root(async |outside| {
        let mut records = Records {store: &store, outside, ws, by: Principal::Person(owner)};
        records.create("meters").await;
        records.create("readings").await;
        let source = Uuid::now_v7();
        let link = json!({"collection":"readings","op":"insert","data":{"source":source}});
        let reading = records.write("link", link).await.unwrap()[0].record.id;
        let rule = json!({"collection":"readings","action":"add","rule_kind":"reference","field_path":"source","target_collection":"meters"});
        let missing = records.rules(rule.clone()).await.unwrap();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].message, format!("missing reference in record {reading}"));

        let meter = json!({"collection":"meters","op":"insert","id":source,"data":{"serial":17}});
        records.write("meter", meter).await.unwrap();
        assert!(records.rules(rule).await.unwrap().is_empty());
        let expand = json!({"collection":"readings","include_references":["source"]});
        let live = records.query(expand.clone()).await.unwrap();
        assert_eq!(live[0]["references"]["source"]["record"]["data"], json!({"serial":17}));
        assert_eq!(live[0]["references"]["source"]["deleted"], false);

        let delete = json!({"collection":"meters","op":"delete","id":source,"expected_version":1});
        records.write("delete", delete).await.unwrap();
        let hidden = records.query(json!({"collection":"meters","record_id":source})).await.unwrap();
        assert_eq!(hidden, json!([]));
        let deleted = records.query(json!({"collection":"meters","record_id":source,"include_deleted":true})).await.unwrap();
        assert_eq!(deleted[0]["version"], 2);
        assert!(deleted[0]["deleted_at"].is_string());
        let dangling = records.query(expand.clone()).await.unwrap();
        assert_eq!(dangling[0]["references"]["source"], json!({"record":null,"deleted":true}));
        let check = json!({"collection":"readings","action":"list_violations","field_path":"source"});
        let problems = records.rules(check.clone()).await.unwrap();
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].field_path, "source");

        let restore = json!({"collection":"meters","op":"restore","id":source,"expected_version":2});
        records.write("restore", restore).await.unwrap();
        let restored = records.query(expand).await.unwrap();
        assert_eq!(restored[0]["references"]["source"]["record"]["version"], 3);
        assert!(records.rules(check).await.unwrap().is_empty());
        let page = records.query(json!({"collection":"meters","versions_of":source,"offset":1,"limit":1})).await.unwrap();
        assert_eq!(page.as_array().unwrap().len(), 1);
        assert_eq!(page[0]["version"], 2);
    }).await;
}

#[tokio::test]
async fn typed_queries_filter_before_paging_and_distinguish_missing_values_from_zero() {
	let (_fixture, store, ws, owner) = workspace().await;
	test_root(async |outside| {
        let mut records = Records {store: &store, outside, ws, by: Principal::Person(owner)};
        records.create("readings").await;
        let batch = json!({"collection":"readings","op":"batch","operations":[
            {"op":"insert","data":{"area":"east","n":1,"level":0,"active":false,"at":"2025-01-02T06:00:00+09:00"}},
            {"op":"insert","data":{"area":"east","n":3,"level":5.5,"active":true,"at":"2025-01-01T22:00:00Z"}},
            {"op":"insert","data":{"area":"east","n":2,"active":true}},
            {"op":"insert","data":{"area":"west","n":4,"level":"offline","active":true}}
        ]});
        records.write("set", batch).await.unwrap();
        let page = records.query(json!({"collection":"readings",
            "filter":{"condition":{"field":"area","op":"iexact","value_type":"text","value":"EAST"}},
            "sort":[{"field":"active","value_type":"boolean","direction":"desc"},
                {"field":"n","value_type":"integer","direction":"asc"}],
            "offset":1,"limit":1
        })).await.unwrap();
        assert_eq!(page.as_array().unwrap().len(), 1);
        assert_eq!(page[0]["data"]["n"], 3);

        let group = json!([{"field":"area","value_type":"text"}]);
        let aggregates = json!([
            {"name":"rows","op":"count"},
            {"name":"samples","op":"count","field":"level","value_type":"number"},
            {"name":"mean","op":"avg","field":"level","value_type":"number"},
            {"name":"total","op":"sum","field":"level","value_type":"number"},
            {"name":"first","op":"min","field":"at","value_type":"datetime"},
            {"name":"max","op":"max","field":"n","value_type":"integer"}
        ]);
        let result = records.query(json!({"collection":"readings","group_by":group,"aggregates":aggregates})).await.unwrap();
        assert_eq!(result, json!([
            {"area":"east","rows":3,"samples":2,"mean":2.75,"total":5.5,"first":"2025-01-01T21:00:00.000000000Z","max":3},
            {"area":"west","rows":1,"samples":0,"mean":null,"total":null,"first":null,"max":4}
        ]));
        let empty = records.query(json!({"collection":"readings","record_id":Uuid::now_v7(),"aggregates":aggregates})).await.unwrap();
        assert_eq!(empty, json!([{"rows":0,"samples":0,"mean":null,"total":null,"first":null,"max":null}]));
        let collision = records.query(json!({"collection":"readings","group_by":group,
            "aggregates":[{"name":"area","op":"count"}]})).await;
        assert!(matches!(collision, Err(app::Error::Invalid(_))));
    }).await;
}
