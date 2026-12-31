//! Filters, aggregates and patches as a request carries them.
use super::*;
use serde_json::Value;

fn filter(condition: Value) -> FilterExpr {
	serde_json::from_value(json!({ "condition": condition })).unwrap()
}

fn record() -> Value {
	json!({
		"name": "Alpha",
		"ratio": 2.5,
		"score": 10,
		"active": true,
		"at": "2026-06-01T12:00:00+02:00",
	})
}

#[rstest]
#[case::range_with_a_value(
	json!({"field": "score", "value_type": "integer", "op": "range", "value": 1}),
	"lookup 'range' accepts only 'range'"
)]
#[case::range_without_bounds(
	json!({"field": "score", "value_type": "integer", "op": "range"}),
	"lookup 'range' requires a two-element range"
)]
#[case::range_of_mixed_types(
	json!({"field": "score", "value_type": "integer", "op": "range", "range": [1, "9"]}),
	"range bounds for field 'score' must have type 'integer'"
)]
#[case::in_with_a_value(
	json!({"field": "score", "value_type": "integer", "op": "in", "value": 1}),
	"lookup 'in' accepts only 'values'"
)]
#[case::not_in_without_values(
	json!({"field": "score", "value_type": "integer", "op": "not_in"}),
	"lookup 'not_in' requires 'values'"
)]
#[case::in_of_mixed_types(
	json!({"field": "score", "value_type": "integer", "op": "in", "values": [1, "2"]}),
	"all entries in 'values' for field 'score' must have type 'integer'"
)]
#[case::exact_with_values(
	json!({"field": "score", "value_type": "integer", "op": "exact", "values": [1]}),
	"lookup 'exact' accepts only 'value'"
)]
#[case::gt_without_a_value(
	json!({"field": "score", "value_type": "integer", "op": "gt"}),
	"lookup 'gt' requires 'value'"
)]
fn a_condition_with_the_wrong_operand_names_what_is_wrong(
	#[case] condition: Value,
	#[case] message: &str,
) {
	assert_eq!(
		filter(condition).validate(),
		Err(crate::Error::Invalid(message.into()))
	);
}

#[test]
fn a_filter_may_nest_32_levels_and_no_more() {
	let nested = |levels: usize| {
		(0..levels).fold(
			filter(json!({"field": "name", "op": "isnotnull"})),
			|inner, _| FilterExpr::Not(Box::new(inner)),
		)
	};

	assert_eq!(nested(32).validate(), Ok(()));
	assert_eq!(
		nested(33).validate(),
		Err(crate::Error::Invalid(
			"filter nesting depth must be at most 32".into()
		))
	);
}

#[rstest]
#[case(json!({"field": "name", "value_type": "text", "op": "gt", "value": "Aaa"}), true)]
#[case(json!({"field": "name", "value_type": "text", "op": "gte", "value": "Beta"}), false)]
#[case(json!({"field": "name", "value_type": "text", "op": "lt", "value": "Alpha"}), false)]
#[case(json!({"field": "name", "value_type": "text", "op": "lte", "value": "Alpha"}), true)]
#[case(json!({"field": "name", "value_type": "text", "op": "regex", "value": "^alpha$"}), false)]
#[case(json!({"field": "ratio", "value_type": "number", "op": "exact", "value": 2.5}), true)]
#[case(json!({"field": "ratio", "value_type": "number", "op": "ne", "value": 2.5}), false)]
#[case(json!({"field": "ratio", "value_type": "number", "op": "lt", "value": 3}), true)]
#[case(json!({"field": "score", "value_type": "integer", "op": "gt", "value": 10}), false)]
#[case(json!({"field": "score", "value_type": "integer", "op": "range", "range": [11, 20]}), false)]
#[case(json!({"field": "score", "value_type": "integer", "op": "in", "values": [1, 2]}), false)]
#[case(json!({"field": "score", "value_type": "integer", "op": "not_in", "values": [1, 10]}), false)]
#[case(json!({"field": "active", "value_type": "boolean", "op": "ne", "value": false}), true)]
#[case(
	json!({
		"field": "at", "value_type": "datetime", "op": "range",
		"range": ["2026-06-01T10:00:00Z", "2026-06-01T10:00:00Z"],
	}),
	true
)]
fn a_valid_condition_selects_by_the_declared_type(
	#[case] condition: Value,
	#[case] selected: bool,
) {
	let filter = filter(condition);

	assert_eq!(filter.validate(), Ok(()));
	assert_eq!(matches_filter(&record(), &filter), selected);
}

#[rstest]
#[case::no_type(json!({"field": "name", "op": "exact", "value": "Alpha"}))]
#[case::no_operand(json!({"field": "name", "value_type": "text", "op": "contains"}))]
#[case::broken_pattern(json!({"field": "name", "value_type": "text", "op": "regex", "value": "["}))]
#[case::text_operator_on_a_number(
	json!({"field": "score", "value_type": "integer", "op": "contains", "value": 1})
)]
#[case::equal_to_another_type(
	json!({"field": "score", "value_type": "integer", "op": "exact", "value": "10"})
)]
#[case::unequal_to_another_type(
	json!({"field": "score", "value_type": "integer", "op": "ne", "value": "9"})
)]
#[case::ordered_against_another_type(
	json!({"field": "score", "value_type": "integer", "op": "gt", "value": "9"})
)]
#[case::ordered_booleans(
	json!({"field": "active", "value_type": "boolean", "op": "gt", "value": false})
)]
fn a_refused_condition_selects_no_record(#[case] condition: Value) {
	let filter = filter(condition);

	assert!(filter.validate().is_err(), "{filter:?}");
	assert!(!matches_filter(&record(), &filter), "{filter:?}");
}

#[rstest]
#[case(
	json!({"name": " ", "op": "count"}),
	"aggregate name must be non-empty and contain no control characters"
)]
#[case(
	json!({"name": "a\nb", "op": "count"}),
	"aggregate name must be non-empty and contain no control characters"
)]
#[case(
	json!({"name": "total", "op": "sum", "value_type": "number"}),
	"sum aggregate requires a field"
)]
#[case(
	json!({"name": "top", "op": "max", "field": "score"}),
	"max aggregate requires both field and value_type"
)]
#[case(
	json!({"name": "low", "op": "min", "value_type": "integer"}),
	"min aggregate requires both field and value_type"
)]
fn an_incomplete_aggregate_names_what_is_missing(#[case] spec: Value, #[case] message: &str) {
	let spec: AggregateSpec = serde_json::from_value(spec).unwrap();

	assert_eq!(spec.validate(), Err(crate::Error::Invalid(message.into())));
}

#[test]
fn a_merge_patch_reaches_nested_objects_and_stores_no_null() {
	let target = json!({
		"profile": {
			"name": "Ada",
			"address": {"city": "Paris", "zip": "75001"},
			"tags": ["a"],
			"old": 1,
		},
		"same": {"x": {"y": 1}},
	});
	let patch = json!({
		"profile": {
			"old": null,
			"absent": null,
			"address": {"city": "Rome", "zip": null},
			"tags": ["b"],
			"contact": {"mail": "ada", "phone": null, "hours": {"from": 9, "to": null}},
		},
		"same": {"x": {"y": 1}},
		"fresh": {"gone": null, "kept": {"c": 1}},
	});

	let (patched, changed) = apply_merge_patch(&target, &patch).unwrap();

	assert_eq!(
		patched,
		json!({
			"profile": {
				"name": "Ada",
				"address": {"city": "Rome"},
				"tags": ["b"],
				"contact": {"mail": "ada", "hours": {"from": 9}},
			},
			"same": {"x": {"y": 1}},
			"fresh": {"kept": {"c": 1}},
		})
	);
	assert_eq!(changed, ["fresh", "profile"]);
}

#[test]
fn stored_names_of_types_and_changes_read_back_and_unknown_ones_are_refused() {
	for kind in [
		ChangeKind::Inserted,
		ChangeKind::Updated,
		ChangeKind::Deleted,
		ChangeKind::Restored,
	] {
		assert_eq!(ChangeKind::parse(kind.as_str()), Ok(kind));
	}
	for value_type in [
		FieldValueType::Text,
		FieldValueType::Number,
		FieldValueType::Integer,
		FieldValueType::Boolean,
		FieldValueType::Datetime,
	] {
		assert_eq!(FieldValueType::parse(value_type.as_str()), Ok(value_type));
	}

	assert_eq!(
		ChangeKind::parse("merged"),
		Err(crate::Error::Invalid("unknown change kind merged".into()))
	);
	assert_eq!(
		FieldValueType::parse("json"),
		Err(crate::Error::Invalid(
			"unknown field value type json".into()
		))
	);
}
