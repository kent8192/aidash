use super::*;
use chrono::Utc;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

mod queries;

fn cond(
	field: &str,
	value_type: Option<FieldValueType>,
	op: LookupOp,
	value: Option<serde_json::Value>,
	values: Option<Vec<serde_json::Value>>,
	range: Option<(serde_json::Value, serde_json::Value)>,
) -> FieldCondition {
	FieldCondition {
		field: FieldPath::parse(field).unwrap(),
		value_type,
		op,
		value,
		values,
		range,
	}
}

fn rule(field: &str, kind: CollectionRuleKind) -> CollectionRule {
	CollectionRule {
		id: Uuid::new_v4(),
		collection_id: Uuid::new_v4(),
		field_path: FieldPath::parse(field).unwrap(),
		kind,
		created_by: "alice".into(),
		created_at: Utc::now(),
	}
}

#[rstest]
#[case("orders")]
#[case("a")]
#[case("order_items-2026")]
fn valid_collection_names_parse(#[case] raw: &str) {
	let parsed = CollectionName::parse(raw).unwrap();
	assert_eq!(parsed.as_str(), raw);
	assert_eq!(parsed.to_string(), raw);
	let json = serde_json::to_value(&parsed).unwrap();
	assert_eq!(json, json!(raw));
	assert_eq!(
		serde_json::from_value::<CollectionName>(json).unwrap(),
		parsed
	);
}

#[rstest]
#[case("")]
#[case("Orders")]
#[case("1orders")]
#[case("_orders")]
#[case("-orders")]
#[case("has space")]
#[case("has.dot")]
#[case("bad\0nul")]
#[case("日本語")]
fn invalid_collection_names_are_rejected(#[case] raw: &str) {
	assert!(CollectionName::parse(raw).is_err());
	assert!(serde_json::from_value::<CollectionName>(json!(raw)).is_err());
}

#[test]
fn collection_name_enforces_max_length() {
	let max = "a".repeat(CollectionName::MAX_LEN);
	assert_eq!(CollectionName::parse(&max).unwrap().as_str(), max);
	let too_long = "a".repeat(CollectionName::MAX_LEN + 1);
	assert!(CollectionName::parse(&too_long).is_err());
}

#[test]
fn field_path_validates_segments_control_chars_and_depth() {
	let nested = FieldPath::parse("customer.address.city").unwrap();
	assert_eq!(nested.segments(), &["customer", "address", "city"]);
	assert_eq!(nested.as_str(), "customer.address.city");
	let roundtrip: FieldPath =
		serde_json::from_value(serde_json::to_value(&nested).unwrap()).unwrap();
	assert_eq!(roundtrip, nested);

	let max_depth = vec!["k"; FieldPath::MAX_DEPTH].join(".");
	assert_eq!(
		FieldPath::parse(&max_depth).unwrap().segments().len(),
		FieldPath::MAX_DEPTH
	);
	let too_deep = vec!["k"; FieldPath::MAX_DEPTH + 1].join(".");
	assert!(FieldPath::parse(&too_deep).is_err());

	for bad in [
		"", ".", ".a", "a.", "a..b", "a\0b", "a\nb", "a\tb", "a\x7fb",
	] {
		assert!(FieldPath::parse(bad).is_err(), "{bad:?}");
	}
}

#[test]
fn merge_patch_applies_rfc_7396_and_reports_top_level_changed_fields() {
	let target = json!({
		"title": "Draft",
		"tags": ["a", "b"],
		"meta": {"owner": "alice", "priority": 1, "keep": true},
		"remove_me": "bye"
	});
	let patch = json!({
		"title": "Draft",
		"tags": ["c"],
		"meta": {"priority": 2, "note": "updated", "owner": null, "missing": null},
		"remove_me": null,
		"nonexistent": null,
		"added": {"x": 1, "y": null}
	});
	let (patched, changed) = apply_merge_patch(&target, &patch).unwrap();
	assert_eq!(
		patched,
		json!({
			"title": "Draft",
			"tags": ["c"],
			"meta": {"priority": 2, "keep": true, "note": "updated"},
			"added": {"x": 1}
		})
	);
	assert_eq!(changed, vec!["added", "meta", "remove_me", "tags"]);

	// Replacing a scalar with an object strips nulls inside the new object.
	let (replaced, changed) =
		apply_merge_patch(&json!({"a": 1}), &json!({"a": {"b": null}})).unwrap();
	assert_eq!(replaced, json!({"a": {}}));
	assert_eq!(changed, vec!["a"]);

	// Identical nested patch reports no changed fields.
	let (unchanged, changed) = apply_merge_patch(
		&json!({"nested": {"k": 1}}),
		&json!({"nested": {"k": 1, "z": null}}),
	)
	.unwrap();
	assert_eq!(unchanged, json!({"nested": {"k": 1}}));
	assert!(changed.is_empty());

	// Non-object target or patch is rejected.
	assert!(apply_merge_patch(&json!([]), &json!({})).is_err());
	assert!(apply_merge_patch(&json!({}), &json!("str")).is_err());
}

#[test]
fn validate_record_enforces_required_type_and_reference_rules() {
	let target_collection_id = Uuid::new_v4();
	let rules = vec![
		rule("name", CollectionRuleKind::Required),
		rule("score", CollectionRuleKind::Type(FieldValueType::Number)),
		rule("count", CollectionRuleKind::Type(FieldValueType::Integer)),
		rule("active", CollectionRuleKind::Type(FieldValueType::Boolean)),
		rule(
			"created_at",
			CollectionRuleKind::Type(FieldValueType::Datetime),
		),
		rule(
			"owner_id",
			CollectionRuleKind::Reference {
				target_collection_id,
				target_collection_name: Some("users".into()),
			},
		),
		rule("code", CollectionRuleKind::Unique),
	];

	let valid = json!({
		"name": "Widget",
		"score": 4.5,
		"count": 3,
		"active": true,
		"created_at": "2026-12-01T10:00:00+02:00",
		"owner_id": Uuid::new_v4().to_string()
	});
	assert!(validate_record(&valid, &rules).is_empty());

	// Missing or null optional typed/reference fields are skipped; Required fails on both.
	let nulls = json!({"name": null, "score": null, "owner_id": null});
	let violations = validate_record(&nulls, &rules);
	assert_eq!(violations.len(), 1);
	assert_eq!(violations[0].field_path, "name");
	assert_eq!(violations[0].rule_kind, "required");

	// Type mismatches (including float for integer) and invalid UUID reference fail.
	let invalid = json!({
		"name": "Widget",
		"score": "not-a-number",
		"count": 3.0,
		"active": "true",
		"created_at": "not-rfc3339",
		"owner_id": "not-a-uuid"
	});
	let violations = validate_record(&invalid, &rules);
	assert_eq!(violations.len(), 5);
}

#[test]
fn validate_record_size_checks_max_value_bytes() {
	assert!(validate_record_size(&json!({"ok": true})).is_ok());
	let oversized = json!({"blob": "x".repeat(MAX_VALUE_BYTES)});
	assert!(validate_record_size(&oversized).is_err());
}

#[test]
fn normalize_unique_key_canonicalizes_numbers_objects_and_separates_types() {
	assert_eq!(normalize_unique_key(&json!(null)), None);
	assert_eq!(
		normalize_unique_key(&json!(1)),
		normalize_unique_key(&json!(1.0))
	);
	assert_eq!(
		normalize_unique_key(&json!(0)),
		normalize_unique_key(&json!(-0.0))
	);
	assert_eq!(
		normalize_unique_key(&json!(0.0)),
		normalize_unique_key(&json!(-0.0))
	);
	assert_eq!(
		normalize_unique_key(&json!({"b": [1.0, null], "a": "x"})),
		normalize_unique_key(&json!({"a": "x", "b": [1, null]}))
	);
	// Distinct JSON types must never collide.
	let keys = [
		normalize_unique_key(&json!(1)).unwrap(),
		normalize_unique_key(&json!("1")).unwrap(),
		normalize_unique_key(&json!(true)).unwrap(),
		normalize_unique_key(&json!("true")).unwrap(),
		normalize_unique_key(&json!([1])).unwrap(),
		normalize_unique_key(&json!({"a": null})).unwrap(),
	];
	let unique: std::collections::BTreeSet<_> = keys.iter().collect();
	assert_eq!(unique.len(), keys.len());
}

#[test]
fn lookup_op_serde_round_trips_all_twenty_variants() {
	let cases = [
		(LookupOp::Exact, "exact"),
		(LookupOp::IExact, "iexact"),
		(LookupOp::Ne, "ne"),
		(LookupOp::Contains, "contains"),
		(LookupOp::IContains, "icontains"),
		(LookupOp::StartsWith, "startswith"),
		(LookupOp::IStartsWith, "istartswith"),
		(LookupOp::EndsWith, "endswith"),
		(LookupOp::IEndsWith, "iendswith"),
		(LookupOp::Regex, "regex"),
		(LookupOp::IRegex, "iregex"),
		(LookupOp::Gt, "gt"),
		(LookupOp::Gte, "gte"),
		(LookupOp::Lt, "lt"),
		(LookupOp::Lte, "lte"),
		(LookupOp::Range, "range"),
		(LookupOp::In, "in"),
		(LookupOp::NotIn, "not_in"),
		(LookupOp::IsNull, "isnull"),
		(LookupOp::IsNotNull, "isnotnull"),
	];
	for (op, expected) in cases {
		assert_eq!(op.as_str(), expected);
		assert_eq!(LookupOp::parse(expected).unwrap(), op);
		let encoded = serde_json::to_value(op).unwrap();
		assert_eq!(encoded, json!(expected));
		assert_eq!(serde_json::from_value::<LookupOp>(encoded).unwrap(), op);
	}
}

#[test]
fn matches_filter_covers_all_lookup_ops_combinators_and_cross_offset_datetimes() {
	let doc = json!({
		"name": "Alpha Beta",
		"score": 10,
		"ratio": 2.5,
		"active": true,
		"created_at": "2026-06-01T12:00:00+02:00",
		"empty": null,
		"nested": {"tag": "v1-prod"}
	});

	let matching = [
		cond(
			"name",
			Some(FieldValueType::Text),
			LookupOp::Exact,
			Some(json!("Alpha Beta")),
			None,
			None,
		),
		cond(
			"name",
			Some(FieldValueType::Text),
			LookupOp::IExact,
			Some(json!("alpha beta")),
			None,
			None,
		),
		cond(
			"name",
			Some(FieldValueType::Text),
			LookupOp::Ne,
			Some(json!("Gamma")),
			None,
			None,
		),
		cond(
			"name",
			Some(FieldValueType::Text),
			LookupOp::Contains,
			Some(json!("pha B")),
			None,
			None,
		),
		cond(
			"name",
			Some(FieldValueType::Text),
			LookupOp::IContains,
			Some(json!("PHA b")),
			None,
			None,
		),
		cond(
			"name",
			Some(FieldValueType::Text),
			LookupOp::StartsWith,
			Some(json!("Alpha")),
			None,
			None,
		),
		cond(
			"name",
			Some(FieldValueType::Text),
			LookupOp::IStartsWith,
			Some(json!("alpha")),
			None,
			None,
		),
		cond(
			"name",
			Some(FieldValueType::Text),
			LookupOp::EndsWith,
			Some(json!("Beta")),
			None,
			None,
		),
		cond(
			"name",
			Some(FieldValueType::Text),
			LookupOp::IEndsWith,
			Some(json!("beta")),
			None,
			None,
		),
		cond(
			"nested.tag",
			Some(FieldValueType::Text),
			LookupOp::Regex,
			Some(json!("^v[0-9]+-prod$")),
			None,
			None,
		),
		cond(
			"nested.tag",
			Some(FieldValueType::Text),
			LookupOp::IRegex,
			Some(json!("^V[0-9]+-PROD$")),
			None,
			None,
		),
		cond(
			"score",
			Some(FieldValueType::Integer),
			LookupOp::Gt,
			Some(json!(9)),
			None,
			None,
		),
		cond(
			"score",
			Some(FieldValueType::Integer),
			LookupOp::Gte,
			Some(json!(10)),
			None,
			None,
		),
		cond(
			"score",
			Some(FieldValueType::Integer),
			LookupOp::Lt,
			Some(json!(11)),
			None,
			None,
		),
		cond(
			"score",
			Some(FieldValueType::Integer),
			LookupOp::Lte,
			Some(json!(10)),
			None,
			None,
		),
		cond(
			"ratio",
			Some(FieldValueType::Number),
			LookupOp::Range,
			None,
			None,
			Some((json!(2.0), json!(2.5))),
		),
		cond(
			"score",
			Some(FieldValueType::Integer),
			LookupOp::In,
			None,
			Some(vec![json!(5), json!(10)]),
			None,
		),
		cond(
			"score",
			Some(FieldValueType::Integer),
			LookupOp::NotIn,
			None,
			Some(vec![json!(5), json!(6)]),
			None,
		),
		cond("empty", None, LookupOp::IsNull, None, None, None),
		cond("missing", None, LookupOp::IsNull, None, None, None),
		cond("active", None, LookupOp::IsNotNull, None, None, None),
		// Cross-offset datetime equality and ordering: 12:00+02:00 == 10:00Z.
		cond(
			"created_at",
			Some(FieldValueType::Datetime),
			LookupOp::Exact,
			Some(json!("2026-06-01T10:00:00Z")),
			None,
			None,
		),
		cond(
			"created_at",
			Some(FieldValueType::Datetime),
			LookupOp::Gt,
			Some(json!("2026-06-01T09:59:59Z")),
			None,
			None,
		),
		cond(
			"created_at",
			Some(FieldValueType::Datetime),
			LookupOp::Lt,
			Some(json!("2026-06-01T10:00:01Z")),
			None,
			None,
		),
	];
	for c in matching {
		c.validate().unwrap();
		assert!(
			matches_filter(&doc, &FilterExpr::Condition(c.clone())),
			"{c:?}"
		);
	}

	// Missing, null, and type-mismatched fields do not match typed comparisons.
	for non_match in [
		cond(
			"missing",
			Some(FieldValueType::Integer),
			LookupOp::Ne,
			Some(json!(1)),
			None,
			None,
		),
		cond(
			"empty",
			Some(FieldValueType::Text),
			LookupOp::Ne,
			Some(json!("x")),
			None,
			None,
		),
		cond(
			"score",
			Some(FieldValueType::Text),
			LookupOp::Exact,
			Some(json!("10")),
			None,
			None,
		),
		cond(
			"ratio",
			Some(FieldValueType::Integer),
			LookupOp::Exact,
			Some(json!(2)),
			None,
			None,
		),
		cond("missing", None, LookupOp::IsNotNull, None, None, None),
		cond("empty", None, LookupOp::IsNotNull, None, None, None),
	] {
		non_match.validate().unwrap();
		assert!(
			!matches_filter(&doc, &FilterExpr::Condition(non_match.clone())),
			"{non_match:?}"
		);
	}

	// Boolean combinators.
	let expr = FilterExpr::And(vec![
		FilterExpr::Condition(cond(
			"active",
			Some(FieldValueType::Boolean),
			LookupOp::Exact,
			Some(json!(true)),
			None,
			None,
		)),
		FilterExpr::Or(vec![
			FilterExpr::Condition(cond(
				"score",
				Some(FieldValueType::Integer),
				LookupOp::Gt,
				Some(json!(100)),
				None,
				None,
			)),
			FilterExpr::Not(Box::new(FilterExpr::Condition(cond(
				"name",
				Some(FieldValueType::Text),
				LookupOp::Exact,
				Some(json!("Other")),
				None,
				None,
			)))),
		]),
	]);
	expr.validate().unwrap();
	assert!(matches_filter(&doc, &expr));
}

#[test]
fn condition_and_aggregate_validate_reject_invalid_shapes() {
	// Missing value_type on non-null op.
	assert!(
		cond("a", None, LookupOp::Exact, Some(json!(1)), None, None)
			.validate()
			.is_err()
	);
	// String-only op with non-text value_type.
	assert!(
		cond(
			"a",
			Some(FieldValueType::Integer),
			LookupOp::Contains,
			Some(json!(1)),
			None,
			None
		)
		.validate()
		.is_err()
	);
	// Ordered op with boolean value_type.
	assert!(
		cond(
			"a",
			Some(FieldValueType::Boolean),
			LookupOp::Gt,
			Some(json!(true)),
			None,
			None
		)
		.validate()
		.is_err()
	);
	// Invalid regex syntax.
	assert!(
		cond(
			"a",
			Some(FieldValueType::Text),
			LookupOp::Regex,
			Some(json!("[unclosed")),
			None,
			None
		)
		.validate()
		.is_err()
	);
	// Value supplied to isnull.
	assert!(
		cond("a", None, LookupOp::IsNull, Some(json!(true)), None, None)
			.validate()
			.is_err()
	);
	// Value type mismatch.
	assert!(
		cond(
			"a",
			Some(FieldValueType::Integer),
			LookupOp::Exact,
			Some(json!(1.5)),
			None,
			None
		)
		.validate()
		.is_err()
	);

	// AggregateSpec checks.
	assert!(
		AggregateSpec {
			name: "total".into(),
			op: AggregateOp::Count,
			field: None,
			value_type: None,
		}
		.validate()
		.is_ok()
	);
	assert!(
		AggregateSpec {
			name: "non_null".into(),
			op: AggregateOp::Count,
			field: Some(FieldPath::parse("score").unwrap()),
			value_type: Some(FieldValueType::Integer),
		}
		.validate()
		.is_ok()
	);
	assert!(
		AggregateSpec {
			name: "bad_count".into(),
			op: AggregateOp::Count,
			field: Some(FieldPath::parse("score").unwrap()),
			value_type: None,
		}
		.validate()
		.is_err()
	);
	assert!(
		AggregateSpec {
			name: "sum_score".into(),
			op: AggregateOp::Sum,
			field: Some(FieldPath::parse("score").unwrap()),
			value_type: Some(FieldValueType::Number),
		}
		.validate()
		.is_ok()
	);
	assert!(
		AggregateSpec {
			name: "bad_avg".into(),
			op: AggregateOp::Avg,
			field: Some(FieldPath::parse("name").unwrap()),
			value_type: Some(FieldValueType::Text),
		}
		.validate()
		.is_err()
	);
	assert!(
		AggregateSpec {
			name: "bad_min".into(),
			op: AggregateOp::Min,
			field: Some(FieldPath::parse("score").unwrap()),
			value_type: None,
		}
		.validate()
		.is_err()
	);
}
